//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content, by the translator (the
//! BLAKE3 of its core sources, this file and its dependencies) and its
//! settings, and by the rules that apply to the one program
//! (`victory_shader::emit::rules_for`), so a changed translator never serves
//! an old translation, while a change only some programs reach invalidates
//! only those. Entries go through `victory-pipeline`'s content-addressed
//! cache, which writes them atomically; an entry that does not read back is
//! translated again.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too (entries of older builds
//! are ignored anyway).

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use victory_pipeline::{Cache, CacheKey, Converter};
use victory_shader::emit::{HostShader, StaticSampler, Strips, UserData};
use victory_shader::resource::RootIndexedView;
use victory_shader::{HwStage, RootType};

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

/// The translator's fingerprint: the BLAKE3 of its core sources
/// (`victory_shader::sources`: the per-program rules and the scoped
/// subsystems are not among them, each program's key takes its own,
/// [`cached`]), of this file (the entries' encoding) and of what it is built
/// from (`build.rs`'s `VICTORY_TRANSLATOR_DEPS`: the lock file's slice, the
/// toolchain, the manifests). Computed at run time, so a test or data edit
/// that `sources` does not hold leaves it as it was. Line endings are
/// normalised, as they are in every checkout.
fn translator_fingerprint() -> &'static str {
    static FINGERPRINT: OnceLock<String> = OnceLock::new();
    FINGERPRINT.get_or_init(|| {
        let mut hash = blake3::Hasher::new();
        for source in victory_shader::sources()
            .iter()
            .copied()
            .chain([include_str!("shader_cache.rs")])
        {
            let bytes: Vec<u8> = source.bytes().filter(|&b| b != 13).collect();
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(&bytes);
        }
        hash.update(env!("VICTORY_TRANSLATOR_DEPS").as_bytes());
        hash.finalize().to_hex().to_string()
    })
}

/// The folder of this translator's entries in the shader cache: `t-` and the
/// first 16 hex digits of its fingerprint ([`translator_fingerprint`]). Each
/// translator keeps its own so entries of older builds can be identified and
/// cleared cleanly.
pub fn translator_stamp() -> String {
    format!("t-{}", &translator_fingerprint()[..16])
}

/// Keeps translated shaders in `dir` (under [`translator_stamp`]) from now on.
/// `VICTORY_SHADER_CACHE_DAYS=n`: entries not used for `n` days are removed
/// on a background thread.
pub fn use_shader_cache(dir: PathBuf) {
    #[cfg(windows)]
    crate::pipeline::samplers::use_folder(dir.with_file_name("pipelines"));
    match Cache::open(dir.join(translator_stamp())) {
        Ok(cache) => {
            let days = std::env::var("VICTORY_SHADER_CACHE_DAYS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok());
            if let Some(days) = days.filter(|&d| d > 0) {
                let cache = cache.clone();
                let max_age = std::time::Duration::from_secs(days * 24 * 60 * 60);
                let _ = std::thread::Builder::new()
                    .name("shader cache prune".into())
                    .spawn(move || {
                        cache.prune(max_age);
                    });
            }
            let _ = CACHE.set(cache);
        }
        Err(e) => tracing::warn!(error = %e, "no shader cache"),
    }
}

/// Whether translations are kept on disk ([`use_shader_cache`]): what is let
/// go of in memory (`VICTORY_DROP_DXIL=1`) can be read back from the cache.
#[allow(dead_code)]
pub(crate) fn open() -> bool {
    CACHE.get().is_some()
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// The switches that pick the form of a translation, by name and value in its
/// key. Without them there, a run with `VICTORY_WAVE_WIDE=0` was served the
/// translations an earlier run of the same executable had cached with the
/// switch unset. The other switches the translator reads are in the key another
/// way or change no translation: the tests check each of them.
const KEYED: [&str; 55] = [
    "VICTORY_WAVE_WIDE",
    "VICTORY_WATER_VOLUME_PORTALS",
    "VICTORY_WAVE_DEEP_SKIPS",
    "VICTORY_WAVE_OWN_BITS",
    "VICTORY_WAVE_LOCAL",
    "VICTORY_WAVE_RETIRE",
    "VICTORY_LDS_WRITE_ONLY_OK",
    "VICTORY_LDS_LAST_RESORT",
    "VICTORY_LDS_LOCKSTEP",
    "VICTORY_WAVE_WIDE_FALLBACK",
    "VICTORY_WAVE_WIDE_FALLBACK_SKIP",
    "VICTORY_F16_NEAREST",
    "VICTORY_FILTER_3D",
    "VICTORY_HELPER_OWN",
    "VICTORY_FIRSTLANE_OWN",
    "VICTORY_FIRST_HALF",
    "VICTORY_STRICT_JOINS",
    "VICTORY_UNIFORM_LOADS",
    "VICTORY_MESH_OUTPUT_STRICT",
    "VICTORY_BVH_FENCES",
    "VICTORY_BVH_BOUNDS",
    "VICTORY_BVH_MISS",
    "VICTORY_SHADOW_RAYS_LIT",
    "VICTORY_USER_NODE",
    "VICTORY_FAULT_NOTES_WAVE",
    "VICTORY_NAN_SCRUB",
    "VICTORY_MEMORY_NEAR",
    "VICTORY_MESH_LINK",
    "VICTORY_QUAD_DIVERGENT",
    "VICTORY_THREAD_TICKET",
    "VICTORY_LDS_LOOP_ATOMICS",
    "VICTORY_LDS_BOUNDS",
    "VICTORY_LDS_BOUNDS_EXEMPT",
    "VICTORY_LDS_MESH_FREE",
    "VICTORY_RAW_HIGH",
    "VICTORY_LOOPS_WAVE",
    "VICTORY_LDS_FIRST_INIT",
    "VICTORY_LDS_INIT_HOIST",
    "VICTORY_HDR_CLAMP",
    "VICTORY_SAMPLED_MARKS",
    "VICTORY_DEFRAG",
    "VICTORY_SAFE_SINGLE_WAVE",
    "VICTORY_CODE_TABLE_AFTER",
    "VICTORY_CODE_TABLE_PRIVATE",
    "VICTORY_INT_NATIVE",
    "VICTORY_NULL_VIEW",
    "VICTORY_VMEM_ALIGN4",
    "VICTORY_WAVE_FOLDED",
    "VICTORY_WAVE_FOLDED_ONLY",
    "VICTORY_WAVE_FOLDED_SKIP",
    "VICTORY_WAVE_PAIR",
    "VICTORY_WAVE_PAIR_NOT",
    "VICTORY_MINMAX_NONZERO",
    "VICTORY_MED3_CLAMP",
    "VICTORY_LOOP_REPORT",
];

/// Unset can select a built-in policy while an explicitly empty value opts out.
/// Encode presence separately. Environment values cannot contain a NUL.
fn append_setting_value(bytes: &mut Vec<u8>, value: Option<&std::ffi::OsStr>) {
    bytes.push(b'=');
    bytes.push(u8::from(value.is_some()));
    if let Some(value) = value {
        bytes.extend_from_slice(value.as_encoded_bytes());
    }
    bytes.push(0);
}

/// What identifies a translation beside its container and its own rules
/// ([`cached`]): the translator (the BLAKE3 of its core sources, this file and
/// its dependencies, [`translator_fingerprint`]), the settings it runs with,
/// and what it was told of the host. Not our executable: a rebuild of anything
/// else used to translate every shader again.
fn build() -> [u8; 32] {
    // The view heap's null slot differs by host GPU: a translation cached
    // without the clamp must not be served (`host_settings` below).
    crate::descriptor::host::probe_view_limit();
    static FIXED: OnceLock<Vec<u8>> = OnceLock::new();
    let fixed = FIXED.get_or_init(|| {
        let limit = victory_shader::emit::loop_limit();
        if limit != victory_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::warn!(
                limit,
                "VICTORY_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut bytes = translator_fingerprint().as_bytes().to_vec();
        bytes.extend_from_slice(&limit.to_le_bytes());
        // Which group barriers wait is part of the translation too.
        bytes.push(victory_shader::emit::group_sync());
        // So are the switches that pick the form of a translation ([`KEYED`]).
        for name in KEYED {
            bytes.extend_from_slice(name.as_bytes());
            append_setting_value(&mut bytes, std::env::var_os(name).as_deref());
        }
        if std::env::var_os("VICTORY_BVH_MISS").is_some_and(|v| v == "1") {
            bytes.extend_from_slice(if victory_shader::emit::bvh_miss() {
                b"rays miss every node\0".as_slice()
            } else {
                b"rays walk: the builder runs\0"
            });
        }
        // Whether pixel programs keep the console's early depth test
        // (`VICTORY_EARLY_DEPTH=1`): keyed only while on so translations
        // cached without it remain usable when off.
        if victory_shader::emit::early_depth() {
            tracing::info!(
                "VICTORY_EARLY_DEPTH=1: pixel programs whose console code tests depth before them get the host's early depth-stencil test"
            );
            bytes.extend_from_slice(b"VICTORY_EARLY_DEPTH=1");
            bytes.push(0);
        }
        if std::env::var_os("VICTORY_NAN_SCRUB").is_some_and(|v| v == "1") {
            bytes.extend_from_slice(b"VICTORY_NAN_SCRUB=1");
            bytes.push(0);
        }
        if victory_shader::emit::sampled_marks_on() {
            bytes.extend_from_slice(b"VICTORY_SAMPLED_MARKS=1");
            bytes.push(0);
        }
        // And which clean-up passes ran over the translated code.
        bytes.extend_from_slice(&victory_shader::emit::shader_opt().to_le_bytes());
        if victory_shader::emit::bvh_no_hit() {
            bytes.extend_from_slice(b"VICTORY_BVH_NO_HIT=1\0");
        }
        // Renderer port 5 (`VICTORY_PORT_CBV=1`): constant buffers read as raw
        // bytes. Only when on, so the translations cached without it keep
        // their key.
        if victory_shader::emit::constants_raw() {
            bytes.extend_from_slice(b"VICTORY_PORT_CBV=1");
        }
        bytes
    });
    let mut hash = blake3::Hasher::new();
    hash.update(fixed);
    if let Some(knee) = victory_shader::emit::particle_knee() {
        hash.update(b"VICTORY_PARTICLE_KNEE");
        hash.update(&knee.to_bits().to_le_bytes());
    }
    for value in victory_shader::emit::host_settings() {
        hash.update(&value.to_le_bytes());
    }
    *hash.finalize().as_bytes()
}

/// What tells one set of translations from another ([`build`]).
pub(crate) fn translation() -> [u8; 32] {
    build()
}

/// Puts the translation of `container` into the cache before any title asks
/// for it (`victory shaders`): whether it was there already, or why it does
/// not translate. The host is opened first, as a run does: what the card
/// can do decides the form of some programs.
pub fn precompile(container: &[u8]) -> Result<bool, String> {
    let _ = crate::host::host();
    let misses = MISSES.load(Ordering::Relaxed);
    host_shader(container)?;
    // (Counts other threads' misses too: the caller only adds them up.)
    Ok(MISSES.load(Ordering::Relaxed) == misses)
}

/// Whether each post-processing screen effect is kept (default ON unless
/// turned off via `VICTORY_DEPTH_OF_FIELD=0`, `VICTORY_VIGNETTE=0`,
/// `VICTORY_DARK_EDGES=0`, `VICTORY_HEAT_HAZE=0`, or the `ask_*` setters).
/// Ported from VODKA (`crates/larp-gpu/src/shader_cache.rs`, GPL-3.0-or-later)
/// and Darner (`darner-gpu/src/shader_cache.rs`, GPL-3.0-or-later).
static KEEP_DEPTH_OF_FIELD: AtomicBool = AtomicBool::new(true);
static KEEP_VIGNETTE: AtomicBool = AtomicBool::new(true);
static VIGNETTE_HOOKED: AtomicBool = AtomicBool::new(false);
static KEEP_DARK_EDGES: AtomicBool = AtomicBool::new(true);
static KEEP_HEAT_HAZE: AtomicBool = AtomicBool::new(true);
static POSTFX_ASKED: OnceLock<Strips> = OnceLock::new();

/// Tells the shader cache that `victory_hle::screenfx` is handling
/// `VICTORY_VIGNETTE` live at runtime (build 1.0.2.1), so shader translation
/// leaves vignette intact (0% shader cache invalidation and true live ON/OFF
/// toggling) unless `VICTORY_VIGNETTE_SHADER=0` explicitly requests stripping.
pub fn set_vignette_hooked(hooked: bool) {
    VIGNETTE_HOOKED.store(hooked, Ordering::Relaxed);
}

/// Keeps depth of field (`kept`) or strips circle-of-confusion shaders
/// (`VICTORY_DEPTH_OF_FIELD=0`). Read once at the first translation.
pub fn ask_depth_of_field(kept: bool) {
    ask_postfx(&KEEP_DEPTH_OF_FIELD, kept, "depth_of_field", |s| s.dof);
}

/// Keeps the final composite vignette (`kept`) or strips it
/// (`VICTORY_VIGNETTE=0`). Read once at the first translation.
pub fn ask_vignette(kept: bool) {
    ask_postfx(&KEEP_VIGNETTE, kept, "vignette", |s| s.vignette);
}

/// Keeps the dark screen-edge gradient (`kept`) or strips it from both the
/// composite and the bilateral exposure grid (`VICTORY_DARK_EDGES=0`). Read
/// once at the first translation.
pub fn ask_dark_edges(kept: bool) {
    ask_postfx(&KEEP_DARK_EDGES, kept, "dark_edges", |s| s.gradient);
}

/// Keeps heat-haze distortion (`kept`) or takes the zero-haze skip path
/// (`VICTORY_HEAT_HAZE=0`). Read once at the first translation.
pub fn ask_heat_haze(kept: bool) {
    ask_postfx(&KEEP_HEAT_HAZE, kept, "heat_haze", |s| s.heat_haze);
}

fn ask_postfx(keep: &AtomicBool, kept: bool, row: &str, left_out: fn(Strips) -> bool) {
    keep.store(kept, Ordering::Relaxed);
    if let Some(&asked) = POSTFX_ASKED.get()
        && left_out(asked) == kept
    {
        tracing::warn!(
            row,
            kept,
            "postfx: changed after the first translation; takes effect at the next start"
        );
    }
}

/// Parses an opt-out post-processing environment toggle (`0`/`off`/`false`/`no`
/// disables; `1`/`on`/`true`/`yes` keeps; unset or unrecognized leaves default).
fn parse_postfx_env(value: Option<&str>) -> Option<bool> {
    let trimmed = value?.trim();
    if trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
    {
        Some(false)
    } else if trimmed.eq_ignore_ascii_case("1")
        || trimmed.eq_ignore_ascii_case("on")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("yes")
    {
        Some(true)
    } else {
        None
    }
}

fn strips_of(depth_of_field: bool, vignette: bool, dark_edges: bool, heat_haze: bool) -> Strips {
    Strips {
        vignette: !vignette,
        gradient: !dark_edges,
        dof: !depth_of_field,
        heat_haze: !heat_haze,
    }
}

/// The post-processing strips requested for this run, latched once at the first
/// translation. When all 4 remain ON (the default), returns `Strips::default()`
/// so zero shader containers are scanned and zero cache entries are invalidated.
pub(crate) fn postfx_asked() -> Strips {
    *POSTFX_ASKED.get_or_init(|| {
        let keep = |env_name: &str, atomic: &AtomicBool| {
            parse_postfx_env(std::env::var(env_name).ok().as_deref())
                .unwrap_or_else(|| atomic.load(Ordering::Relaxed))
        };
        let vignette_kept = if VIGNETTE_HOOKED.load(Ordering::Relaxed) {
            parse_postfx_env(std::env::var("VICTORY_VIGNETTE_SHADER").ok().as_deref())
                .unwrap_or(true)
        } else {
            keep("VICTORY_VIGNETTE", &KEEP_VIGNETTE)
        };
        let asked = strips_of(
            keep("VICTORY_DEPTH_OF_FIELD", &KEEP_DEPTH_OF_FIELD),
            vignette_kept,
            keep("VICTORY_DARK_EDGES", &KEEP_DARK_EDGES),
            keep("VICTORY_HEAT_HAZE", &KEEP_HEAT_HAZE),
        );
        if asked.any() {
            tracing::info!(
                depth_of_field = !asked.dof,
                vignette = !asked.vignette,
                dark_edges = !asked.gradient,
                heat_haze = !asked.heat_haze,
                "postfx strips active (VICTORY_DEPTH_OF_FIELD / VICTORY_VIGNETTE / VICTORY_DARK_EDGES / VICTORY_HEAT_HAZE = 0): matched programs are translated without those effects"
            );
        }
        asked
    })
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    let asked = postfx_asked();
    let strips = if asked.any() {
        victory_shader::emit::postfx_strips_for(container, asked)
    } else {
        Strips::default()
    };
    let translate = |c: &[u8]| {
        let hash = blake3::hash(c).to_hex();
        victory_shader::emit::with_postfx_strips(strips, || {
            victory_shader::emit::with_program(&hash[..16], || victory_shader::emit::translate(c))
        })
        .map_err(|e| e.to_string())
    };
    let result = match CACHE.get() {
        Some(cache) => {
            let rules = victory_shader::emit::postfx_key(
                victory_shader::emit::rules_for(container),
                strips,
            );
            cached(cache, &build(), &rules, container, translate)
        }
        None => translate(container),
    };
    if strips.any() {
        let hash = blake3::hash(container).to_hex();
        let hash = &hash[..16];
        match &result {
            Err(e) => tracing::warn!(
                hash,
                ?strips,
                error = %e,
                "postfx strip: program failed to translate without the stripped effects"
            ),
            Ok(_) => tracing::debug!(hash, ?strips, "postfx strip applied to program"),
        }
    }
    let shader = result?;
    // Record static samplers in the deterministic cross-process list.
    #[cfg(windows)]
    crate::pipeline::samplers::know(&shader.static_samplers);
    Ok(shader)
}

/// The cache entry's converter: the build, the program's rules and the
/// container in ([`KEYED_BYTES`] bytes before the container), the encoded
/// translation out, retaining the shader for the caller.
struct Translate<F> {
    translate: F,
    produced: Mutex<Option<HostShader>>,
}

impl<F: Fn(&[u8]) -> Result<HostShader, String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        "shader.dxil"
    }
    fn version(&self) -> u32 {
        // The build fingerprint in the input does the versioning.
        1
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        let shader = (self.translate)(&input[KEYED_BYTES..]).map_err(anyhow::Error::msg)?;
        let encoded = encode(&shader);
        *self.produced.lock().unwrap_or_else(|e| e.into_inner()) = Some(shader);
        Ok(encoded)
    }
}

/// The key's bytes before the container: the build (32) and the rules that
/// apply to the one program (32, `victory_shader::emit::rules_for`).
const KEYED_BYTES: usize = 32 + 32;

fn cached(
    cache: &Cache,
    build: &[u8; 32],
    rules: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    let input = [&build[..], &rules[..], container].concat();
    debug_assert_eq!(input.len(), KEYED_BYTES + container.len());
    let mut converter = Translate {
        translate,
        produced: Mutex::new(None),
    };
    let key = CacheKey::new(&converter, &input);
    let path = cache.path_for(&key);
    if let Ok(bytes) = std::fs::read(&path) {
        if let Some(shader) = decode(&bytes) {
            if !victory_shader::emit::sampled_marks_on()
                && shader.root_uavs.contains(&victory_shader::emit::SLOT_SAMPLED)
            {
                tracing::debug!(
                    entry = %entry_name(&path),
                    "shader cache entry carries SLOT_SAMPLED while VICTORY_SAMPLED_MARKS=0; translating again"
                );
                let _ = std::fs::remove_file(&path);
            } else {
                HITS.fetch_add(1, Ordering::Relaxed);
                Cache::mark_used(&path);
                tracing::debug!(entry = %entry_name(&path), "shader from the cache");
                return Ok(shader);
            }
        } else {
            tracing::debug!(entry = %entry_name(&path), "unreadable shader cache entry; translating again");
            let _ = std::fs::remove_file(&path);
        }
    }

    let published = cache.convert_and_store(&key, &converter, &input);
    if let Some(shader) = converter
        .produced
        .get_mut()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        MISSES.fetch_add(1, Ordering::Relaxed);
        match published {
            Ok(()) => tracing::debug!(entry = %entry_name(&path), "shader translated and cached"),
            Err(error) => {
                tracing::debug!(entry = %entry_name(&path), %error, "shader translated, cache write failed");
            }
        }
        return Ok(shader);
    }
    Err(format!(
        "{:#}",
        published.expect_err("successful conversion retains its shader")
    ))
}

/// An entry's name without the folders above it (they are the user's).
fn entry_name(path: &std::path::Path) -> String {
    let parent = path.parent().and_then(|p| p.file_name()).unwrap_or_default();
    format!(
        "<path>/{}/{}",
        parent.to_string_lossy(),
        path.file_name().unwrap_or_default().to_string_lossy()
    )
}

const MAGIC: &[u8; 4] = b"VSH1";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Exact VSH1 serialized size: ten fixed words, byte payloads, records, and optional code table.
fn encoded_len(s: &HostShader) -> usize {
    40 + s.dxil.len()
        + 16 * s.user_data.len()
        + 16 * s.samplers.len()
        + 40 * s.static_samplers.len()
        + s.root_cbvs.len()
        + s.root_srvs.len()
        + s.root_uavs.len()
        + 20 * s.root_indexed_views.len()
        + if s.code_table.is_empty() {
            0
        } else {
            4 + 4 * s.code_table.len()
        }
}

/// Little-endian words and length-prefixed lists.
fn encode(s: &HostShader) -> Vec<u8> {
    let mut out = Vec::with_capacity(encoded_len(s));
    out.extend_from_slice(MAGIC);
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    // Last, and only when there is one: entries written before it existed still read.
    if !s.code_table.is_empty() {
        word(&mut out, s.code_table.len() as u32);
        for &v in &s.code_table {
            word(&mut out, v);
        }
    }
    out
}

fn decode(bytes: &[u8]) -> Option<HostShader> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        // Reject impossible record counts before allocation or iteration.
        // Division avoids overflow even when a corrupt count is u32::MAX.
        fn count(&mut self, stride: usize) -> Option<usize> {
            let n = self.word()? as usize;
            (n <= self.0.len() / stride).then_some(n)
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.count(16)?;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.count(16)?;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.count(40)?;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.count(20)?;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let mut code_table = Vec::new();
    if !r.0.is_empty() {
        let n = r.count(4)?;
        code_table.reserve(n.min(1 << 16));
        for _ in 0..n {
            code_table.push(r.word()?);
        }
    }
    r.0.is_empty().then_some(HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        code_table,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shader() -> HostShader {
        HostShader {
            stage: HwStage::Ps,
            dxil: b"DXBC and the rest".to_vec(),
            user_data: vec![UserData {
                index: 8,
                slot: 1,
                root: RootType::Table,
                dword: 0,
            }],
            samplers: vec![[0x400, 0xc0_0000, 0x18f0_0000, 0]],
            static_samplers: vec![StaticSampler::from_words([
                0x400,
                0xc0_0000,
                0x18f0_0000,
                0,
            ])],
            root_cbvs: vec![2],
            root_srvs: vec![0, 3],
            root_uavs: vec![1],
            root_indexed_views: vec![RootIndexedView {
                table_slot: 1,
                constant_slot: 2,
                constant_dword: 3,
                byte_offset: 32,
                shift: 5,
            }],
            code_table: vec![7, 0xdead_beef],
        }
    }

    #[test]
    fn translations_come_back_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let rules = [0u8; 32];
        let container = b"a console container".as_slice();
        let runs = AtomicU64::new(0);
        let translate = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        assert_eq!(cached(&cache, &build, &rules, container, translate), Ok(shader()));
        assert_eq!(cached(&cache, &build, &rules, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 1, "the second came from disk");

        // Another build translates again.
        assert_eq!(cached(&cache, &[8; 32], &rules, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 2);

        // Other rules for the same container translate again too.
        assert_eq!(cached(&cache, &build, &[9; 32], container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 3);

        // A damaged entry is a miss, translated and stored again.
        for e in walk(dir.path())
            .into_iter()
            .filter(|p| p.parent() != Some(dir.path()))
        {
            std::fs::write(e, b"VSH1 broken").unwrap();
        }
        assert_eq!(cached(&cache, &build, &rules, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 4);
        assert_eq!(cached(&cache, &build, &rules, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 4);

        // Failures are not stored.
        let fail = |_: &[u8]| Err::<HostShader, _>("unsupported".to_owned());
        assert!(cached(&cache, &build, &rules, b"other", fail).is_err());
    }

    /// A change only one program's rules reach invalidates only that program's
    /// entry: the scoped subsystems and per-program tables are keyed per
    /// program (`victory_shader::emit::rules_for`), not in the global build.
    #[test]
    fn scoped_rules_invalidation_preserves_unaffected_cache_entries() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [0xAAu8; 32];
        // Four buckets: three programs a scoped subsystem reaches, one plain.
        let containers: [&[u8]; 4] = [
            b"bucket-own-bits",
            b"bucket-intersect",
            b"bucket-pair",
            b"bucket-plain",
        ];
        let base_rules: [[u8; 32]; 4] = [[1u8; 32], [2u8; 32], [3u8; 32], [0u8; 32]];
        let stub = |tag: u8| HostShader {
            dxil: vec![0x44, 0x58, 0x42, 0x43, tag],
            ..shader()
        };
        let runs = AtomicU64::new(0);
        let run_pass = |rules: &[[u8; 32]; 4]| -> u64 {
            let before = runs.load(Ordering::Relaxed);
            for (i, &c) in containers.iter().enumerate() {
                let tag = i as u8;
                let translate = |_: &[u8]| {
                    runs.fetch_add(1, Ordering::Relaxed);
                    Ok(stub(tag))
                };
                let got = cached(&cache, &build, &rules[i], c, translate).unwrap();
                assert_eq!(got.dxil, vec![0x44, 0x58, 0x42, 0x43, tag]);
            }
            runs.load(Ordering::Relaxed) - before
        };
        // Cold pass: all 4 entries miss. Warm pass: all 4 hit on disk.
        assert_eq!(run_pass(&base_rules), 4);
        assert_eq!(run_pass(&base_rules), 0);
        // Flipping one scoped bucket's rules misses exactly that 1 entry;
        // the other 3 stay warm, and the mutated rules are warm on replay.
        for bucket in 0..3 {
            let mut mutated = base_rules;
            mutated[bucket][0] ^= 0xFF;
            assert_eq!(run_pass(&mutated), 1, "bucket {bucket} flip must miss exactly 1 entry");
            assert_eq!(run_pass(&mutated), 0);
        }
        // An aux-only edit changes neither the build nor any rules: 0 misses.
        assert_eq!(run_pass(&base_rules), 0);
    }

    /// B12: the NVIDIA shadow policy's host facts (Blackwell, driver
    /// version) never enter the global build: only the one matched
    /// program's `rules_for` digest takes them, so a driver update
    /// invalidates that single entry (PARTIAL), never every kept
    /// translation (FULL).
    #[test]
    fn nvidia_shadow_facts_stay_out_of_the_global_build() {
        let before = build();
        for (blackwell, driver) in [(true, Some(61742)), (false, Some(58180)), (true, None), (false, None)] {
            victory_shader::emit::set_host_nvidia_shadow(blackwell, driver);
            assert_eq!(build(), before, "the shadow policy's host facts must not change the global key");
        }
        // An unmatched container's rules are unchanged by the facts too.
        let container = b"not a container";
        let rules = victory_shader::emit::rules_for(container);
        victory_shader::emit::set_host_nvidia_shadow(true, Some(61742));
        assert_eq!(victory_shader::emit::rules_for(container), rules);
        victory_shader::emit::set_host_nvidia_shadow(false, None);
    }

    /// C2 HWRT: toggling host ray-tracing tier support via `set_host_hw_rt`
    /// never alters the global shader cache build key or any non-RT program's
    /// `rules_for` digest (`VICTORY_HW_RT` is keyed per program inside
    /// `victory_shader::emit::rules_for`).
    #[test]
    fn hw_rt_host_flag_stays_out_of_the_global_build() {
        let before = build();
        let container = b"not a container";
        let rules = victory_shader::emit::rules_for(container);
        for supported in [false, true] {
            victory_shader::emit::set_host_hw_rt(supported);
            assert_eq!(build(), before, "set_host_hw_rt must not change the global key");
            assert_eq!(victory_shader::emit::rules_for(container), rules);
        }
    }

    fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                files.extend(walk(&e.path()));
            } else {
                files.push(e.path());
            }
        }
        files
    }

    #[test]
    fn entries_round_trip_and_reject_damage() {
        let s = shader();
        let bytes = encode(&s);
        assert_eq!(bytes.len(), encoded_len(&s));
        assert_eq!(decode(&bytes), Some(s));
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
        assert_eq!(decode(&[bytes.as_slice(), &[0]].concat()), None);
        assert_eq!(decode(b"VSH0"), None);
        // Empty code table omits trailing length word for backwards compatibility.
        let mut plain = shader();
        plain.code_table.clear();
        let plain_bytes = encode(&plain);
        assert_eq!(plain_bytes.len(), encoded_len(&plain));
        assert_eq!(decode(&plain_bytes), Some(plain));
    }

    #[test]
    fn translator_stamp_names_this_translator() {
        let stamp = translator_stamp();
        assert!(stamp.starts_with("t-"));
        assert_eq!(stamp.len(), 18);
        assert!(stamp[2..].bytes().all(|b| b.is_ascii_hexdigit()));
        // B1's one-time stamp change: the old folder stays on disk for
        // rollback, but this translator no longer reads it.
        assert_ne!(stamp, "t-a42ba4728dacddc4");
        println!("translator stamp: {stamp}");
    }

    #[test]
    fn every_switch_of_the_translator_is_in_the_key() {
        const ELSEWHERE: &[&str] = &[
            "VICTORY_SHADER_LOOP_LIMIT",
            "VICTORY_GROUP_SYNC",
            "VICTORY_EARLY_DEPTH",
            "VICTORY_SHADER_OPT",
            "VICTORY_BVH_NO_HIT",
            "VICTORY_BVH_BUILDER",
            "VICTORY_RDNA_FLOAT",
            "VICTORY_HOST_FLOAT",
            "VICTORY_ATOMIC_SUB_LOOP",
            "VICTORY_PARTICLE_KNEE",
            "VICTORY_PORT_CBV",
            // B12: keyed per program, not here in the global build: only the
            // one matched shadow program's `rules_for` digest takes the
            // override (with the Blackwell/driver facts), so changing it
            // invalidates that entry alone (PARTIAL), never every entry.
            "VICTORY_NVIDIA_SHADOW_REPLACE",
            // C2 HWRT: keyed per program inside `rules_for` (along with the
            // diagnostics `counted() && has_body` discriminator in `sites::feed`),
            // so toggling `VICTORY_HW_RT=1` preserves every non-RT cache entry.
            "VICTORY_HW_RT",
            // Mesh-exact wave-size matching: keyed per mesh program inside
            // `rules_for`, so toggling `VICTORY_MESH_EXACT` preserves all other
            // cache entries.
            "VICTORY_MESH_EXACT",
        ];
        const NOT_TRANSLATION: &[&str] = &[
            "VICTORY_WAVE_WHY",
            "VICTORY_FOLD_DUMP",
            "VICTORY_DESC_WHY",
            "VICTORY_EMIT_DUMP",
            "VICTORY_SHADER_CENSUS",
            "VICTORY_ADAPTER",
            "VICTORY_WARP",
            "VICTORY_D3D12_DEBUG",
            "VICTORY_DXIL",
            "VICTORY_PC_DXC",
            "VICTORY_CONSOLE_DXC",
            "VICTORY_DIFF_ONLY",
            "VICTORY_PROBE",
            "VICTORY_REF_VS",
            "VICTORY_REF_PS",
            "VICTORY_SHADER_SWITCHES",
            "VICTORY_REQUIRE_HW_GPU",
        ];
        let read: Vec<&str> = victory_shader::emit::SWITCHES
            .split(',')
            .filter(|s| !s.is_empty())
            .collect();
        assert!(
            read.contains(&"VICTORY_WAVE_WIDE"),
            "the translator's switches are listed: {read:?}"
        );
        let unkeyed: Vec<&str> = read
            .iter()
            .copied()
            .filter(|s| !KEYED.contains(s) && !ELSEWHERE.contains(s) && !NOT_TRANSLATION.contains(s))
            .collect();
        assert!(
            unkeyed.is_empty(),
            "switches the translator reads that the shader cache's key leaves out: {unkeyed:?}"
        );
        for name in KEYED.iter().chain(ELSEWHERE).chain(NOT_TRANSLATION) {
            assert!(
                read.contains(name),
                "{name} is not read by the translator any more"
            );
        }
    }

    #[test]
    fn postfx_toggles_default_on_and_key_only_when_stripped() {
        assert_eq!(parse_postfx_env(None), None);
        assert_eq!(parse_postfx_env(Some("")), None);
        for off in ["0", " 0 ", "off", "OFF", "false", "no"] {
            assert_eq!(parse_postfx_env(Some(off)), Some(false), "{off:?}");
        }
        for on in ["1", " 1 ", "on", "ON", "true", "yes"] {
            assert_eq!(parse_postfx_env(Some(on)), Some(true), "{on:?}");
        }
        let none = strips_of(true, true, true, true);
        assert!(!none.any());
        let base_rules = [0x42u8; 32];
        assert_eq!(
            victory_shader::emit::postfx_key(base_rules, none),
            base_rules,
            "all postfx ON must leave cache rules unchanged (0% invalidation)"
        );
        let no_dof = strips_of(false, true, true, true);
        let no_vig = strips_of(true, false, true, true);
        assert!(no_dof.any() && no_vig.any());
        let k_dof = victory_shader::emit::postfx_key(base_rules, no_dof);
        let k_vig = victory_shader::emit::postfx_key(base_rules, no_vig);
        assert_ne!(k_dof, base_rules);
        assert_ne!(k_vig, base_rules);
        assert_ne!(k_dof, k_vig);
    }
}
