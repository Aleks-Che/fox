//! Host pipelines are made by workers, not by the title thread that first
//! records a draw with them. Translating a shader and the host driver's
//! compile take from milliseconds to seconds each (structurisation of the
//! biggest compute programs ~0.4 s, some driver compiles 3.4 s), and
//! the title's first world frame wants over 1,200 new pipelines: made
//! on its recording threads, that frame took more than 30 s and the
//! title's GPU watchdog ended the run (decision 0007, "Pipelines made off
//! the title's threads").
//!
//! A first use queues the pipeline and waits for it within a budget per
//! frame, so the cheap ones (menus, one-off passes such as a colour-grading
//! bake) are there at once as before; past the budget a draw or dispatch
//! whose pipeline is not ready is dropped, as an untranslated one is.
//!
//! Passes over the screen (no vertex input, no depth) — and, with
//! `VICTORY_PIPELINE_WAIT_ALL` (on unless `0`), every graphics draw — have
//! workers and a longer budget of their own ([`screen_budget`], 10 s), capped
//! by [`held_limit`] (`VICTORY_HELD_FRAME_MS`, 20 s) so a held frame never
//! trips the title's 30 s watchdog.
//! Persistent initialization producers are started at creation and finished
//! before their first dispatch, outside that frame budget: a missed head
//! blendshape mapping leaves subsequent head skinning without its inputs.

use std::collections::{HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queue_state: AtomicU8,
    /// Taken by a worker from [`Queue::slow`].
    was_slow: AtomicBool,
    made: OnceLock<Option<HostPipeline>>,
    /// Per-pipeline completion notifier (avoids waking unrelated waiters).
    completion: Completion,
    /// Serialises build attempts on this pipeline so duplicate worker/draw
    /// callers observe a deferral and never burn a second retry slot.
    building: Mutex<()>,
    /// Until when (`crate::host::now_ms`) a compile put off for low memory is
    /// not tried again.
    retry_at: AtomicU64,
    /// This key exhausted memory inside D3D; its rebuilds share a rate limit.
    driver_oom: AtomicBool,
    /// What identifies it across runs (shader containers and state), and
    /// whether a draw or dispatch has requested it yet.
    key: String,
    used: AtomicBool,
    /// Report the first request that outlived its frame's compile budget.
    reported_pending: AtomicBool,
    /// Distinguishes work created during loading from first-use creation.
    created_at: Instant,
    /// A pass over the screen ([`GraphicsState::screen_pass`]) or a confirmed
    /// opening-scene / bake producer that must never sit behind cold RT shaders.
    screen: bool,
    /// Confirmed first-scene / bake producer prepared early even on a cold cache.
    scene_input: bool,
    /// One-time data initialization must finish before its first dispatch.
    required_initialization: bool,
    /// GPU culling / HiZ / visibility chain (`VICTORY_CULL_FIRST`): waited for
    /// synchronously before its first dispatch so draws are never dropped with
    /// stale cull counts.
    cull_chain: bool,
    /// Why this pipeline is intentionally skipped (e.g. RT resolve without BVH).
    left_out: Option<&'static str>,
    /// Whether this is a quad-mask variant of another pipeline (the title's
    /// dithered fade-in). A draw does not wait for such a variant by default
    /// ([`quad_variant_waits`]); it is drawn with the base pipeline meanwhile.
    /// NOTE: the variant *producer* (a mask pixel stage, `quad_mask_ps`) lives
    /// in the shader translator and `pipeline/host.rs`/`draw.rs`, outside this
    /// change's scope, so no pipeline is marked a variant yet; the wait policy
    /// and prewarm below are wired for when it lands. Prewarm today warms the
    /// eligible base pipelines that can take a variant ([`takes_quad_mask`]).
    quad_variant: bool,
}

/// Per-pipeline wait/notify gate so finishing one pipeline wakes only threads
/// waiting for that pipeline.
#[derive(Default)]
struct Completion {
    lock: Mutex<()>,
    done: Condvar,
}

impl Completion {
    fn notify(&self) {
        let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.done.notify_all();
    }

    fn wait_while(&self, started: Instant, budget: Duration, mut keep_waiting: impl FnMut() -> bool) -> bool {
        let mut held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while keep_waiting() {
            let rest = budget.saturating_sub(started.elapsed());
            if rest.is_zero() {
                return true;
            }
            held = self.done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
        }
        false
    }
}

fn named(shaders: &[Arc<Shader>], name: &[u8]) -> bool {
    shaders
        .iter()
        .any(|s| s.stage == "compute" && s.container.windows(name.len()).any(|w| w == name))
}

/// This producer writes head mappings retained for the run. Losing its first
/// dispatch leaves later skinning reading uninitialized data even after the
/// compiler queue has drained.
fn required_initialization(shaders: &[Arc<Shader>]) -> bool {
    named(shaders, b"CS_ComputeBlendshapeMappings")
}

/// Compute shader classes that only feed or walk ray-tracing structures and
/// produce unused work when the structure builder is off and every ray misses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeadRtKind {
    Skin,
    Hair,
    ProbeTraceBvh,
    RaytraceVBuffer,
    RaytraceShadows,
    ProbeHitShade,
    ConstAmbientPrimaryProbes,
    ConstAmbientScreenProbes,
}

fn dead_rt_kind(container: &[u8]) -> Option<DeadRtKind> {
    let has = |needle: &[u8]| container.windows(needle.len()).any(|w| w == needle);
    if has(b"CSComputeSkinning")
        || has(b"CSComputeCable")
        || has(b"CSComputeRope")
        || has(b"CSComputeCrossCardTree")
        || has(b"CSComputeTreeAnim")
        || has(b"CSComputeVSplitTree")
        || has(b"CSUnpackIB")
        || has(b"CSUnpackVB")
    {
        Some(DeadRtKind::Skin)
    } else if has(b"CSGenerateHairVB") || has(b"CSGenerateHairIB") {
        Some(DeadRtKind::Hair)
    } else if (has(b"CS_ScreenProbes_TraceRays") && has(b"_BVH") && !has(b"Voxels") && !has(b"Fallback"))
        || has(b"CS_DeferredFallback_BVH")
    {
        Some(DeadRtKind::ProbeTraceBvh)
    } else if has(b"CS_RaytraceVBuffer") && !has(b"Voxels") && !has(b"Fallback") {
        Some(DeadRtKind::RaytraceVBuffer)
    } else if has(b"CS_RaytraceShadows_") {
        Some(DeadRtKind::RaytraceShadows)
    } else if has(b"CS_Primary_GenerateShaderBins")
        || has(b"CS_Primary_GenerateShadeArgs")
        || has(b"CS_Primary_Shade_")
        || has(b"CS_Primary_ShadeVerify")
        || has(b"CS_Primary_GatherCopy")
        || has(b"CS_IrradianceCache_GenerateShaderBins")
        || has(b"CS_IrradianceCache_GenerateShadeArgs")
        || has(b"CS_IrradianceCache_Shade_")
        || has(b"CS_IrradianceCache_ShadeSecondary")
        || has(b"CS_IrradianceCache_ShadeVerify")
        || has(b"CS_IrradianceCache_ShadowTrace")
        || has(b"CS_IrradianceCache_RegisterShadowTraceRequests")
        || has(b"CS_IrradianceCache_GenerateShadowTraceArgs")
        || has(b"CS_IrradianceCache_GatherCopy")
        || has(b"CS_Alpha_GenerateShaderBins")
        || has(b"CS_ShadeAlpha_")
        || has(b"CS_ScreenProbes_GenerateShaderBins")
        || (has(b"CS_ResolveVBuffer_") && !has(b"Voxels") && !has(b"Fallback"))
    {
        Some(DeadRtKind::ProbeHitShade)
    } else if has(b"CS_Primary_ShadeCopy")
        || has(b"CS_IrradianceCache_ShadeCopy")
        || has(b"CS_Primary_GatherVBuffer")
        || has(b"CS_Primary_Gather_Fallback")
        || has(b"CS_Primary_Gather_Voxels")
        || has(b"CS_Primary_Schedule")
        || has(b"CS_Primary_GenerateArgs")
        || has(b"CS_Primary_GenerateSchedulerDispatchArgs")
        || has(b"CS_Primary_GenerateAllocatorDispatchArgs")
        || has(b"CS_Primary_GenerateShadeSignalArgs")
        || has(b"CS_Primary_InsideGeometryCheck")
        || has(b"CS_Primary_IntegrateDepth")
        || has(b"CS_Primary_IntegrateIrradianceOcta")
        || has(b"CS_Primary_PrefilterAndIntegrateIrradianceSH")
        || has(b"CS_Primary_SpatialFilter")
        || has(b"CS_Primary_Compress")
        || has(b"CS_Primary_ConsumeProbeShadingSignal")
        || has(b"CS_Primary_EstimateProbeShadingChange")
        || has(b"CS_Primary_PropagateProbeShadingSignal")
        || has(b"CS_Primary_RegisterAllocationRequests")
        || has(b"CS_Primary_UpdateVirtualTable")
        || has(b"CS_Primary_Activation_Voxels")
        || has(b"CS_Primary_GenerateShadeArgs")
        || has(b"CS_Primary_GenerateShaderBins")
        || has(b"CS_Primary_ClearShadingChangeSignals")
        || has(b"CS_IrradianceCache_GatherVBuffer")
        || has(b"CS_IrradianceCache_Gather_Voxels")
        || has(b"CS_IrradianceCache_Schedule")
        || has(b"CS_IrradianceCache_GenerateArgs")
        || has(b"CS_IrradianceCache_GenerateSchedulerDispatchArgs")
        || has(b"CS_IrradianceCache_GenerateAllocatorDispatchArgs")
        || has(b"CS_IrradianceCache_GenerateShadeArgs")
        || has(b"CS_IrradianceCache_GenerateShadeSignalArgs")
        || has(b"CS_IrradianceCache_GenerateShaderBins")
        || has(b"CS_IrradianceCache_ClearShadingChangeSignals")
        || has(b"CS_IrradianceCache_ClearActivation")
        || has(b"CS_IrradianceCache_InsideGeometryCheck")
        || has(b"CS_IrradianceCache_ConsumeProbeShadingSignal")
        || has(b"CS_IrradianceCache_PropagateProbeShadingSignal")
        || has(b"CS_IrradianceCache_RegisterAllocationRequests")
        || has(b"CS_IrradianceCache_UpdateVirtualTable")
        || has(b"CS_IrradianceCache_UpdateActivation")
        || has(b"CS_IrradianceCache_RadianceCopy")
        || has(b"CS_IrradianceCache_SpatialFilter")
        || has(b"CS_Alpha_GenerateArgs")
        || has(b"CS_Alpha_GenerateShaderBins")
        || has(b"CS_Alpha_Schedule")
        || has(b"CS_VirtualTable_SortJobs")
        || has(b"CS_GatherAlphaVBuffer")
        || has(b"CS_SpatialFilterAlpha")
        || has(b"CS_VarianceFilterAlpha")
    {
        Some(DeadRtKind::ConstAmbientPrimaryProbes)
    } else if has(b"CS_ScreenProbes_ActivateProbes")
        || has(b"CS_ScreenProbes_ActivateRays")
        || has(b"CS_ScreenProbes_EvaluateRayRequests")
        || has(b"CS_ScreenProbes_GenerateRayBins")
        || has(b"CS_ScreenProbes_GenerateShaderBins")
        || has(b"CS_ScreenProbes_TraceRays_Fallback")
        || has(b"CS_ScreenProbes_TraceRays_Voxels")
        || has(b"CS_ScreenProbe_RayMiss")
        || has(b"CS_ScreenProbes_Inject")
        || has(b"CS_ScreenProbes_RadianceSpatialFilter")
        || has(b"CS_ScreenProbes_PrefilterRadianceMips")
        || has(b"CS_ScreenProbes_ResponsivenessSpatialFilter")
        || has(b"CS_ScreenProbes_ResolveGBuffer")
        || has(b"CS_ScreenProbes_ResolveRays_Voxels")
        || has(b"CS_ScreenProbes_Upscale")
        || has(b"CS_FinalGather_")
    {
        Some(DeadRtKind::ConstAmbientScreenProbes)
    } else {
        None
    }
}

/// Whether `VICTORY_AMBIENT` is configured to `constant:<positive>`.
fn ambient_is_constant(ambient_env: Option<&std::ffi::OsStr>) -> bool {
    ambient_env
        .and_then(|v| v.to_str())
        .and_then(|s| s.trim().strip_prefix("constant:"))
        .and_then(|n| n.trim().parse::<f32>().ok())
        .is_some_and(|v| v.is_finite() && v > 0.0)
}

/// Configuration for opt-in skipping of ray-tracing compute passes while the
/// structure builder is off; always off when `VICTORY_BVH_BUILDER=1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeadRtPolicy {
    skip_dead: bool,
    skip_gather_copy: bool,
    skip_const_gi: bool,
    skip_screen_probes: bool,
}

impl DeadRtPolicy {
    fn from_env(
        builder_env: Option<&std::ffi::OsStr>,
        skip_dead_env: Option<&std::ffi::OsStr>,
        skip_gather_copy_env: Option<&std::ffi::OsStr>,
        ambient_env: Option<&std::ffi::OsStr>,
        skip_const_gi_env: Option<&std::ffi::OsStr>,
        skip_screen_probes_env: Option<&std::ffi::OsStr>,
    ) -> Self {
        let builder_on = builder_env.is_some_and(|v| v == "1");
        let skip_dead = !builder_on && skip_dead_env.is_some_and(|v| v == "1");
        let skip_gather_copy = !builder_on && skip_gather_copy_env.is_some_and(|v| v == "1");
        let const_amb = skip_dead && ambient_is_constant(ambient_env);
        let skip_const_gi = const_amb && skip_const_gi_env.is_some_and(|v| v == "1");
        let skip_screen_probes = skip_const_gi || (const_amb && skip_screen_probes_env.is_some_and(|v| v == "1"));
        Self { skip_dead, skip_gather_copy, skip_const_gi, skip_screen_probes }
    }

    fn current() -> Self {
        static POLICY: OnceLock<DeadRtPolicy> = OnceLock::new();
        *POLICY.get_or_init(|| {
            let policy = Self::from_env(
                std::env::var_os("VICTORY_BVH_BUILDER").as_deref(),
                std::env::var_os("VICTORY_RT_SKIP_DEAD").as_deref(),
                std::env::var_os("VICTORY_RT_SKIP_GATHER_COPY").as_deref(),
                std::env::var_os("VICTORY_AMBIENT").as_deref(),
                std::env::var_os("VICTORY_RT_SKIP_CONST_GI").as_deref(),
                std::env::var_os("VICTORY_RT_SKIP_SCREEN_PROBES").as_deref(),
            );
            if policy.skip_dead || policy.skip_gather_copy {
                tracing::info!(
                    skip_dead = policy.skip_dead,
                    skip_gather_copy = policy.skip_gather_copy,
                    skip_const_gi = policy.skip_const_gi,
                    skip_screen_probes = policy.skip_screen_probes,
                    "opt-in ray-tracing compute pass skipping enabled while BVH builder is off"
                );
            }
            policy
        })
    }
}

fn dead_rt_left_out(shaders: &[Arc<Shader>], policy: DeadRtPolicy) -> Option<&'static str> {
    if !policy.skip_dead && !policy.skip_gather_copy {
        return None;
    }
    for shader in shaders {
        if shader.stage != "compute" {
            continue;
        }
        match dead_rt_kind(&shader.container) {
            Some(DeadRtKind::Skin) if policy.skip_dead => return Some("ray-tracing skinning pass without BVH, left out"),
            Some(DeadRtKind::Hair) if policy.skip_dead => return Some("ray-tracing hair geometry pass without BVH, left out"),
            Some(DeadRtKind::ProbeTraceBvh) if policy.skip_dead => {
                return Some("screen-probe BVH trace pass without BVH, left out");
            }
            Some(DeadRtKind::RaytraceVBuffer) if policy.skip_dead => {
                return Some("ray-tracing vbuffer pass without BVH, left out");
            }
            Some(DeadRtKind::RaytraceShadows) if policy.skip_dead => {
                return Some("ray-traced reflection shadow pass without BVH, left out");
            }
            Some(DeadRtKind::ProbeHitShade) if policy.skip_dead || policy.skip_gather_copy => {
                return Some("probe hit-shading/gather-copy pass without BVH, left out");
            }
            Some(DeadRtKind::ConstAmbientPrimaryProbes) if policy.skip_const_gi => {
                return Some("primary diffuse probe pass under constant ambient without BVH, left out");
            }
            Some(DeadRtKind::ConstAmbientScreenProbes) if policy.skip_screen_probes => {
                return Some("screen-probe diffuse GI pass under constant ambient without BVH, left out");
            }
            _ => {}
        }
    }
    None
}

/// Parses `VICTORY_LEAVE_OUT` hashes (with an optional `0x`/`0X` prefix) into
/// the valid 16-hex-digit shader hashes and the invalid non-empty entries.
/// Invalid entries are returned so the caller can log and ignore them rather
/// than fail: a typo in one hash must not disable the whole list.
fn parse_leave_out(value: Option<&str>) -> (Vec<String>, Vec<String>) {
    let mut hashes = Vec::new();
    let mut invalid = Vec::new();
    for raw in value.unwrap_or_default().split(',') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        let hash = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
            .unwrap_or(token)
            .to_ascii_lowercase();
        if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            if !hashes.contains(&hash) {
                hashes.push(hash);
            }
        } else {
            invalid.push(token.to_owned());
        }
    }
    (hashes, invalid)
}

/// Shader hashes whose pipelines are skipped via `VICTORY_LEAVE_OUT=<hash>[,...]`.
/// Invalid non-empty entries are logged once and ignored (never fatal).
fn leave_out_hashes() -> &'static [String] {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    HASHES.get_or_init(|| {
        let value = std::env::var("VICTORY_LEAVE_OUT").ok();
        let (hashes, invalid) = parse_leave_out(value.as_deref());
        if !invalid.is_empty() {
            tracing::warn!(
                invalid = ?invalid,
                valid = hashes.len(),
                "VICTORY_LEAVE_OUT ignored invalid shader hash entries"
            );
        }
        if !hashes.is_empty() {
            tracing::info!(hashes = ?hashes, "VICTORY_LEAVE_OUT: pipelines of these shader hashes are left out");
        }
        hashes
    })
}

/// Whether any of `shaders` carries a hash named in `hashes` ([`leave_out_hashes`]).
fn named_in_leave_out(shaders: &[Arc<Shader>], hashes: &[String]) -> bool {
    !hashes.is_empty() && shaders.iter().any(|s| hashes.contains(&s.hash))
}

fn left_out(shaders: &[Arc<Shader>]) -> Option<&'static str> {
    if named_in_leave_out(shaders, leave_out_hashes()) {
        tracing::info!(shaders = ?shaders, "pipeline left out: named in VICTORY_LEAVE_OUT");
        return Some("named in VICTORY_LEAVE_OUT");
    }
    let hw_rt = victory_shader::emit::hw_rt();
    static SKIP_RT_RESOLVE: OnceLock<bool> = OnceLock::new();
    let skip_rt = !hw_rt
        && *SKIP_RT_RESOLVE.get_or_init(|| {
            let builder = std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1");
            if builder {
                return false;
            }
            std::env::var_os("VICTORY_RT_RESOLVE").is_none_or(|v| v == "0")
        });
    if skip_rt && named(shaders, b"CS_RaytracingResolve") {
        return Some("shades ray-tracing hits without BVH, left out");
    }
    static SKIP_ACTIVATE_RAYS: OnceLock<bool> = OnceLock::new();
    let skip_activate = if hw_rt {
        std::env::var_os("VICTORY_ACTIVATE_RAYS").is_some_and(|v| v == "0")
    } else {
        *SKIP_ACTIVATE_RAYS.get_or_init(|| {
            let builder = std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1");
            if builder {
                return std::env::var_os("VICTORY_ACTIVATE_RAYS").is_some_and(|v| v == "0");
            }
            std::env::var_os("VICTORY_ACTIVATE_RAYS").is_none_or(|v| v == "0")
        })
    };
    if skip_activate && named(shaders, b"CS_ScreenProbes_ActivateRays") {
        return Some("ray activation shader without BVH, left out");
    }
    if !hw_rt
        && let Some(reason) = dead_rt_left_out(shaders, DeadRtPolicy::current())
    {
        return Some(reason);
    }
    None
}

/// Confirmed first-scene producers. Prepare these at creation even on a cold
/// launch so cutscene lighting, tiling, and bakes never miss their first frame.
fn scene_input(shaders: &[Arc<Shader>]) -> bool {
    shaders.iter().any(|s| {
        matches!(
            s.hash.as_str(),
            "970c4fbb3b017c0e"
                | "068c90badc86f1fd"
                | "e4a7e088c7780ce8"
                | "ebe4e53f031f5249"
                | "2cc4c197ee29e291"
                | "369cbe906ea72764"
        ) || crate::draw::BAKE_PIXEL_SHADERS.contains(&s.hash.as_str())
    })
}

/// How long a pipeline whose compile was put off for memory waits before it
/// is tried again.
const RETRY_AFTER_MS: u64 = 1000;

/// Across the process, at most four new attempts per second on keys previously
/// refused by D3D for memory. New keys and cache hits do not need a retry slot.
const DRIVER_RETRY_INTERVAL_MS: u64 = 250;
static NEXT_DRIVER_RETRY: AtomicU64 = AtomicU64::new(0);

fn reserve_driver_retry(next: &AtomicU64, now: u64) -> bool {
    let at = next.load(Ordering::Relaxed);
    now >= at
        && next
            .compare_exchange(at, now.saturating_add(DRIVER_RETRY_INTERVAL_MS), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}

/// Records what a build gave in `slot`, once: true if it was recorded. A build
/// that gave nothing because low memory deferred its compile (`deferred`) is
/// not recorded: the pipeline is not refused, only not made yet, and a later
/// ask makes it. (Other refusals are recorded for the run.)
fn settle<T>(slot: &OnceLock<Option<T>>, built: Option<T>, deferred: bool) -> bool {
    if deferred && built.is_none() {
        return false;
    }
    slot.set(built).is_ok()
}

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
        let mut key = blake3::Hasher::new();
        for s in &shaders {
            key.update(s.stage.as_bytes());
            key.update(s.hash.as_bytes());
        }
        key.update(graphics.as_ref().map(|g| g.describe()).unwrap_or_default().as_bytes());
        let required_initialization = required_initialization(&shaders);
        let cull_chain = super::cullfirst::on() && super::cullfirst::in_shaders(&shaders);
        let scene_input = required_initialization || cull_chain || scene_input(&shaders);
        let screen = (graphics.as_ref().is_some_and(|g| g.screen_pass())
            && shaders.iter().all(|s| s.stage != "mesh"))
            || scene_input;
        let key = key.finalize().to_hex()[..32].to_owned();
        let left_out = if cull_chain {
            super::library::bad(&key).then_some("named in warm-bad.txt, left out")
        } else {
            left_out(&shaders).or_else(|| super::library::bad(&key).then_some("named in warm-bad.txt, left out"))
        };
        Pending {
            screen,
            scene_input,
            required_initialization,
            cull_chain,
            left_out,
            shaders,
            graphics,
            queue_state: AtomicU8::new(NOT_QUEUED),
            was_slow: AtomicBool::new(false),
            made: OnceLock::new(),
            completion: Completion::default(),
            building: Mutex::new(()),
            retry_at: AtomicU64::new(0),
            driver_oom: AtomicBool::new(false),
            key,
            used: AtomicBool::new(false),
            reported_pending: AtomicBool::new(false),
            created_at: Instant::now(),
            quad_variant: false,
        }
    }

    pub(super) fn key(&self) -> &str {
        &self.key
    }

    /// Whether this pipeline goes to the screen queue and waits up to [`screen_budget`].
    fn waits_as_screen(&self) -> bool {
        (self.screen || (self.graphics.is_some() && wait_all())) && screens_first()
    }

    /// Whether a deferred compile waits for its retry window.
    fn retry_waits(&self) -> bool {
        let at = self.retry_at.load(Ordering::Relaxed);
        if at == 0 {
            return false;
        }
        let now = crate::host::now_ms();
        now < at || (self.driver_oom.load(Ordering::Relaxed) && now < NEXT_DRIVER_RETRY.load(Ordering::Relaxed))
    }

    /// Called under [`Self::building`], so duplicate worker/draw asks cannot
    /// bypass its pause or spend a second global retry token.
    fn retry_blocked(&self) -> bool {
        let at = self.retry_at.load(Ordering::Relaxed);
        if at == 0 {
            return false;
        }
        let now = crate::host::now_ms();
        now < at || (self.driver_oom.load(Ordering::Relaxed) && !reserve_driver_retry(&NEXT_DRIVER_RETRY, now))
    }

    /// The build was put off for low memory: queued again by the next ask after
    /// [`RETRY_AFTER_MS`], not recorded as refused.
    fn defer(&self, driver_oom: bool) {
        static GUARD: AtomicU64 = AtomicU64::new(0);
        static DRIVER: AtomicU64 = AtomicU64::new(0);
        let (counter, reason) = if driver_oom {
            (&DRIVER, "D3D12 returned E_OUTOFMEMORY")
        } else {
            (&GUARD, "low memory")
        };
        let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 || n.is_power_of_two() {
            tracing::warn!(
                shaders = ?self.shaders,
                so_far = n,
                reason,
                "host pipeline not made: {reason}; it is tried again {RETRY_AFTER_MS} ms later, its draws are dropped until then"
            );
        }
        self.retry_at.store(crate::host::now_ms() + RETRY_AFTER_MS, Ordering::Relaxed);
        self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
    }

    fn make(&self) {
        self.make_with(|driver_oom| {
            let _ = driver_oom; // Phase 2 wires HostPipeline::build(&self.shaders, self.graphics.as_deref(), Some(driver_oom))
            let began = Instant::now();
            let made = HostPipeline::new(&self.shaders, self.graphics.as_deref());
            super::library::note_time(&self.key, began.elapsed().as_millis() as u64);
            made
        });
    }

    fn make_with(&self, build: impl FnOnce(&mut bool) -> Option<HostPipeline>) {
        let mut finished = false;
        {
            let _one = self.building.lock().unwrap_or_else(|e| e.into_inner());
            if self.made.get().is_none() && self.retry_blocked() {
                // A queued worker or synchronous caller may arrive after another
                // has deferred this same object. Release the queue entry as well.
                let _ = self.queue_state.compare_exchange(MAKING, NOT_QUEUED, Ordering::Relaxed, Ordering::Relaxed);
            } else if self.made.get().is_none() {
                struct MakingGuard;
                impl Drop for MakingGuard {
                    fn drop(&mut self) {
                        MAKING_NOW.fetch_sub(1, Ordering::Relaxed);
                    }
                }
                MAKING_NOW.fetch_add(1, Ordering::Relaxed);
                let _making_guard = MakingGuard;
                let _stall = crate::stall::doing(crate::stall::Doing::PipelineMake, 0);
                let mut driver_oom = false;
                // A failed translation must complete this queue entry and wake its waiters.
                let (built, deferred) = match catch_unwind(AssertUnwindSafe(|| build(&mut driver_oom))) {
                    Ok(pipeline) => {
                        if driver_oom && pipeline.is_none() {
                            self.driver_oom.store(true, Ordering::Relaxed);
                        }
                        (pipeline, driver_oom)
                    }
                    Err(_) => {
                        tracing::warn!(shaders = ?self.shaders, "host pipeline build panicked");
                        (None, false)
                    }
                };
                if settle(&self.made, built, deferred) {
                    finished = true;
                } else if self.made.get().is_none() {
                    self.defer(driver_oom);
                }
            }
        }
        if finished {
            // The warm manifest keeps this pipeline's library name against its
            // key; `verify` checks the name it was described under against the
            // entry an earlier run of this build left.
            let name = super::library::take_last_name();
            if super::manifest::mode() == super::manifest::Mode::Verify
                && let Some(expected) = super::manifest::expected(&self.key)
            {
                super::manifest::verified(&self.key, &expected, name.as_deref());
            }
            super::manifest::note(&self.key, name);
            for s in &self.shaders {
                s.let_dxil_go();
            }
        }
        self.completion.notify();
    }
}

/// Why a pipeline has no host pipeline (diagnostics): left out on purpose,
/// its shaders that do not translate, else "refused" or "being made"; `None`
/// if it has one.
#[cfg(feature = "diagnostics")]
pub(crate) fn missing(p: &Pending) -> Option<String> {
    if let Some(why) = p.left_out {
        return Some(format!("left out on purpose: {why}"));
    }
    match p.made.get() {
        Some(Some(_)) => None,
        None => Some("being made".into()),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            Some(if failed.is_empty() {
                format!("refused {:?}", p.shaders)
            } else {
                failed.join(" + ")
            })
        }
    }
}

/// The hashes of the shaders `p` is made of.
pub(crate) fn hashes(p: &Pending) -> String {
    let hashes: Vec<&str> = p.shaders.iter().map(|s| s.hash.as_str()).collect();
    hashes.join("+")
}

/// Waiting allowed per title frame, over all threads.
fn wait_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let millis = std::env::var("VICTORY_PIPELINE_WAIT_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(500);
        tracing::info!(millis, "host pipeline wait budget per frame");
        Duration::from_millis(millis)
    })
}

/// As [`wait_budget`], for passes over the screen (`VICTORY_SCREEN_WAIT_MS`,
/// 10 s; 0: like the others). Below the title's 30 s watchdog.
fn screen_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let millis = std::env::var("VICTORY_SCREEN_WAIT_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(10_000);
        Duration::from_millis(millis)
    })
}

/// `VICTORY_PIPELINE_WAIT_ALL` (on unless `0`): every graphics draw waits for
/// its pipeline as passes over the screen do ([`screen_budget`], 10 s a frame),
/// instead of being dropped once the frame's half second of budget is spent.
/// While it is on, waits stop once a frame is held 20 s ([`held_limit`]), under
/// the title's 30 s watchdog.
fn wait_all() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_WAIT_ALL").is_none_or(|v| v != "0"))
}

/// When a frame last reached our window, in microseconds from [`EPOCH`]
/// plus one (0: none yet), for [`held_room`].
static PRESENTED_US: AtomicU64 = AtomicU64::new(0);
static EPOCH: OnceLock<Instant> = OnceLock::new();
/// The present whose held frame was told of (one line per held frame).
static HELD_TOLD: AtomicU64 = AtomicU64::new(0);

fn since_epoch_us() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// A frame reached our window.
#[allow(dead_code)] // Phase 2 wires host.rs present
pub(crate) fn presented() {
    if held_limit().is_some() {
        PRESENTED_US.store(since_epoch_us() + 1, Ordering::Relaxed);
    }
}

/// How long the title may go without a present before pipeline waits stop
/// (`VICTORY_HELD_FRAME_MS`, 20 s by default when [`wait_all`] is on).
fn held_limit() -> Option<Duration> {
    static LIMIT: OnceLock<Option<Duration>> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let millis = match std::env::var("VICTORY_HELD_FRAME_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
            Some(ms) => ms,
            None if wait_all() => 20_000,
            None => return None,
        };
        tracing::info!(millis, "pipeline waits stop once a frame is held this long");
        (millis > 0).then(|| Duration::from_millis(millis))
    })
}

/// What is left of [`held_limit`] since the last present (`None`: no limit,
/// or nothing presented yet). Past it, says so once for that present.
fn held_room() -> Option<Duration> {
    let limit = held_limit()?;
    let at = PRESENTED_US.load(Ordering::Relaxed);
    if at == 0 {
        return None;
    }
    let held = Duration::from_micros(since_epoch_us().saturating_sub(at - 1));
    let room = limit.saturating_sub(held);
    if room.is_zero() && HELD_TOLD.swap(at, Ordering::Relaxed) != at {
        tracing::warn!(
            held_ms = held.as_millis() as u64,
            still_being_made = waiting(),
            "a frame held past VICTORY_HELD_FRAME_MS: its draws do not wait for pipelines until the next present"
        );
    }
    Some(room)
}

/// Per-frame wait cap for compute pipelines when [`compute_waits`] is on
/// (`VICTORY_COMPUTE_WAIT_MS`, default 12 s; `unlimited`: no cap).
fn compute_budget() -> Option<Duration> {
    static BUDGET: OnceLock<Option<Duration>> = OnceLock::new();
    *BUDGET.get_or_init(|| parse_compute_budget(std::env::var("VICTORY_COMPUTE_WAIT_MS").ok().as_deref()))
}

fn parse_compute_budget(value: Option<&str>) -> Option<Duration> {
    match value.map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("unlimited") => None,
        Some(v) => v.parse::<u64>().ok().map(Duration::from_millis).or(Some(Duration::from_millis(12_000))),
        None => Some(Duration::from_millis(12_000)),
    }
}

/// Non-blocking compilation state of a [`Pending`] pipeline.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum State {
    Pending,
    Ready,
    Failed,
}

/// Inspects `p` without blocking.
pub(crate) fn probe(p: &Pending) -> State {
    if p.left_out.is_some() {
        return State::Failed;
    }
    match p.made.get() {
        None => State::Pending,
        Some(Some(_)) => State::Ready,
        Some(None) => State::Failed,
    }
}

/// Queues `p` for high-priority background compilation and notes it for the
/// next launch's early list, without waiting.
pub(crate) fn request(p: &Arc<Pending>) {
    if p.left_out.is_some() || p.made.get().is_some() || p.retry_waits() {
        return;
    }
    if !p.used.load(Ordering::Relaxed) && !p.used.swap(true, Ordering::Relaxed) {
        super::library::note_used(&p.key);
    }
    start(p, REQUESTED);
}

/// Whether passes over the screen go before the others.
fn screens_first() -> bool {
    !screen_budget().is_zero()
}

/// Pipelines queued and not made yet.
/// Pipelines queued and not made yet.
static WAITING: AtomicU64 = AtomicU64::new(0);
/// Pipelines actively being translated or compiled right now (workers + inline).
static MAKING_NOW: AtomicU64 = AtomicU64::new(0);

/// Pipelines actively compiling right now (for [`super::host_counts`]).
#[allow(dead_code)] // Consumed by Wave B1 F9 overlay & pipeline banner.
pub(crate) fn making_now() -> u64 {
    MAKING_NOW.load(Ordering::Relaxed)
}

/// Draws and dispatches asked of a pipeline left out on purpose ([`left_out`]),
/// since the last [`take_left_out`].
static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

/// See [`LEFT_OUT`] (for the frame line).
#[allow(dead_code)] // Phase 2 wires frame line logging
pub(crate) fn take_left_out() -> u64 {
    LEFT_OUT.swap(0, Ordering::Relaxed)
}

/// Pipelines queued and not made yet (for the frame line).
pub(crate) fn waiting() -> u64 {
    WAITING.load(Ordering::Relaxed)
}

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    if p.left_out.is_some() {
        LEFT_OUT.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    // A still-pending pipeline was requested by the title too. Prewarm it
    // on the next launch, even if this run never got to use it.
    let first_use = !p.used.load(Ordering::Relaxed) && !p.used.swap(true, Ordering::Relaxed);
    if first_use {
        super::library::note_used(&p.key);
        // Only graphics pipelines a draw asked for go into the drawn hot subset.
        if p.graphics.is_some() {
            super::library::note_drawn(&p.key);
        }
    }
    if p.made.get().is_none() && p.retry_waits() {
        return None;
    }
    let age_at_request = p.made.get().is_none().then(|| p.created_at.elapsed().as_millis() as u64);
    if age_at_request.is_some() {
        let pso_t0 = Instant::now();
        let _stall = crate::stall::doing(crate::stall::Doing::PipelineWait, 0);
        start(p, REQUESTED);
        if p.required_initialization || p.cull_chain {
            // Wait for a worker already compiling this pipeline, or compile it here.
            p.make();
        } else if p.graphics.is_none() && compute_waits() {
            if p.shaders.is_empty() {
                p.make();
            } else if let Some(budget) = compute_budget() {
                wait_with(p, crate::frame::current(), WaitKind::Compute(budget));
            } else {
                p.make();
            }
        } else {
            wait(p, crate::frame::current());
        }
        crate::host::note_hitch_us(
            crate::host::HITCH_PSO_WAIT,
            pso_t0.elapsed().as_micros() as u64,
        );
    }
    if p.made.get().is_none() && !p.retry_waits() && !p.reported_pending.swap(true, Ordering::Relaxed) {
        tracing::info!(
            frame = crate::frame::current(),
            pipeline = %p.key,
            shaders = ?p.shaders,
            screen = p.screen,
            scene_input = p.scene_input,
            age_at_request_ms = age_at_request.unwrap_or(0),
            queued = WAITING.load(Ordering::Relaxed),
            "requested pipeline still compiling after its wait budget; its draw or dispatch cannot run"
        );
    }
    if first_use && p.required_initialization {
        tracing::info!(
            frame = crate::frame::current(),
            shaders = ?p.shaders,
            ready = p.made.get().is_some_and(|made| made.is_some()),
            "persistent initialization pipeline resolved before its first dispatch"
        );
    }
    p.made.get()?.as_ref()
}

/// Whether a dispatch waits for its compute pipeline until it is made,
/// whatever the frame's budget ([`wait_budget`]). On by default;
/// `VICTORY_PIPELINE_COMPUTE_WAIT=0`: within the budget.
fn compute_waits() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_COMPUTE_WAIT").is_none_or(|v| v != "0"))
}

/// Stop retaining previously-drawn graphics pipelines once Windows commit
/// or physical memory headroom drops below `VICTORY_KEEP_MIN_FREE_MB`
/// (default 4096 MiB, clamped `>= 2048 MiB`) so 16-32 GiB PCs cannot OOM.
/// The same guard pauses quad-mask variant prewarm retention (`RetentionChecks`
/// adds 512 MiB recovery hysteresis so retention resumes cleanly once pressure
/// eases).
const DRAWN_LOW_COMMIT_HEADROOM_BYTES: u64 = 4 << 30;
const MIN_RETENTION_FLOOR_BYTES: u64 = 2 << 30;
const RETENTION_HYSTERESIS_BYTES: u64 = 512 << 20;
/// How often the commit guard is re-sampled as pipelines are started early.
const DRAWN_COMMIT_CHECK_STRIDE: u64 = 64;
static DRAWN_COMMIT_LOW: AtomicBool = AtomicBool::new(false);
static DRAWN_COMMIT_WARNED: AtomicBool = AtomicBool::new(false);
static DRAWN_CHECKS: AtomicU64 = AtomicU64::new(0);

/// Parses `VICTORY_KEEP_MIN_FREE_MB` (default 4096 MiB, clamped `>= 2048 MiB`).
fn retention_floor(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .and_then(|mb| mb.checked_mul(1 << 20))
        .map(|bytes| bytes.max(MIN_RETENTION_FLOOR_BYTES))
        .unwrap_or(DRAWN_LOW_COMMIT_HEADROOM_BYTES)
}

/// Samples Windows `(avail_commit, avail_physical)` headroom in bytes.
fn avail_memory_headroom() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain zeroed POD filled by `GlobalMemoryStatusEx`.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: sized structure passed to Win32 memory status query.
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some((m.ullAvailPageFile, m.ullAvailPhys))
}

/// Adaptive headroom check with 512 MiB recovery hysteresis, adapted from
/// VODKA (`larp-gpu/src/pipeline/make.rs`, GPL-3.0-or-later).
#[derive(Default)]
struct RetentionChecks {
    paused: bool,
    remaining: u8,
}

impl RetentionChecks {
    fn allows(&mut self, floor: u64, sample: impl FnOnce() -> Option<(u64, u64)>) -> bool {
        if self.remaining != 0 {
            self.remaining -= 1;
            return !self.paused;
        }
        let resume = floor.saturating_add(RETENTION_HYSTERESIS_BYTES);
        let needed = if self.paused { resume } else { floor };
        let free = sample().map(|(commit, physical)| commit.min(physical));
        let paused = free.is_none_or(|bytes| bytes < needed);
        if self.paused != paused {
            tracing::info!(
                paused,
                floor_mb = floor >> 20,
                free_mb = ?free.map(|n| n >> 20),
                "pipelines: graphics pipeline retention headroom state changed"
            );
            self.paused = paused;
        }
        // When close to the floor, check every admission. A paused group
        // polls infrequently for recovery and cannot admit on a missed sample.
        self.remaining = if paused {
            63
        } else if free.is_some_and(|n| n >= resume) {
            31
        } else {
            0
        };
        !paused
    }
}

/// `VICTORY_KEEP_DRAWN_PIPELINES`: off for `0|off|false|no` (trimmed, so `=0 `
/// from a `.cmd` reads correctly); on otherwise.
fn parse_keep_drawn_pipelines(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// Whether `VICTORY_PRELOAD`'s value asks for a preload run: only `1` (or `on`,
/// `true`, `yes`), case and surrounding whitespace ignored. Anything else,
/// empty and `0 ` among them, is a normal run.
fn preload_asked(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"))
}

/// Whether the drawn-pipeline hot subset is kept resident: on unless
/// `VICTORY_KEEP_DRAWN_PIPELINES=0`, and never for a preload run
/// (`VICTORY_PRELOAD=1`), which leaves before any input.
pub(crate) fn keep_drawn_pipelines_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let preload = preload_asked(std::env::var("VICTORY_PRELOAD").ok().as_deref());
        !preload && parse_keep_drawn_pipelines(std::env::var("VICTORY_KEEP_DRAWN_PIPELINES").ok().as_deref())
    })
}

/// Whether the commit headroom is below the drawn-retention floor.
#[cfg(test)]
fn drawn_commit_headroom_low(headroom_bytes: u64) -> bool {
    headroom_bytes < DRAWN_LOW_COMMIT_HEADROOM_BYTES
}

/// Re-samples the memory headroom guard with `VICTORY_KEEP_MIN_FREE_MB` and
/// 512 MiB recovery hysteresis (`RetentionChecks`), pausing drawn-pipeline and
/// quad-mask variant retention under pressure and resuming once headroom clears
/// `floor + 512 MiB`.
fn refresh_drawn_commit_guard() {
    static FLOOR: OnceLock<u64> = OnceLock::new();
    let floor = *FLOOR.get_or_init(|| {
        retention_floor(std::env::var("VICTORY_KEEP_MIN_FREE_MB").ok().as_deref())
    });
    static CHECKS: Mutex<RetentionChecks> = Mutex::new(RetentionChecks { paused: false, remaining: 0 });
    let allowed = CHECKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allows(floor, avail_memory_headroom)
        && !crate::residency::commit_close();
    DRAWN_COMMIT_LOW.store(!allowed, Ordering::Relaxed);
    if !allowed && commit_warn_once(&DRAWN_COMMIT_WARNED) {
        tracing::warn!(
            floor_mib = floor >> 20,
            "pipelines: memory headroom fell below retention floor; pausing drawn-pipeline and quad mask variant retention until +512 MiB recovers"
        );
    }
}

/// Whether this is the first low-commit notice: the warning is logged once.
fn commit_warn_once(warned: &AtomicBool) -> bool {
    !warned.swap(true, Ordering::Relaxed)
}

/// Whether the drawn hot subset stays resident: the feature is on, the commit
/// guard has not tripped, and an earlier run drew with this pipeline.
fn keeps_drawn_resident(enabled: bool, commit_low: bool, drawn_before: bool) -> bool {
    enabled && !commit_low && drawn_before
}

/// Whether an earlier run's draw asked for the graphics pipeline with `key`
/// (`drawn-pipelines.txt`). Read once; the commit guard is sampled here and on
/// a stride as pipelines are started early ([`early`]).
fn drawn_before(key: &str) -> bool {
    static DRAWN: OnceLock<HashSet<String>> = OnceLock::new();
    DRAWN
        .get_or_init(|| {
            refresh_drawn_commit_guard();
            let drawn = super::library::drawn_keys();
            if keep_drawn_pipelines_enabled() {
                tracing::info!(
                    count = drawn.len(),
                    "pipelines: graphics pipelines draws asked for in earlier runs are kept resident (VICTORY_KEEP_DRAWN_PIPELINES=0 to disable)"
                );
            }
            drawn
        })
        .contains(key)
}

/// Whether a draw waits for its quad-mask variant being made
/// (`VICTORY_QUAD_VARIANT_WAIT=1`, the earlier behaviour). By default it does
/// not: a variant not made yet is made by the workers, and the draw covers the
/// pixels the mask would leave out with the base pipeline for the frames until
/// then. Waiting on the title thread cost 0.3-1.8 s per variant in one run.
fn quad_variant_waits() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_QUAD_VARIANT_WAIT").as_deref() == Ok("1");
        if on {
            tracing::info!("pipelines: draws wait for their quad mask variant being made (VICTORY_QUAD_VARIANT_WAIT)");
        }
        on
    })
}

/// Whether to prewarm the quad-mask participants (`VICTORY_QUAD_PREWARM=1`,
/// opt-in: guessing variants caused real creations on warm starts). Prewarmed
/// pipelines are kept resident, paused below the 4 GiB commit floor (the same
/// guard as drawn retention, [`DRAWN_LOW_COMMIT_HEADROOM_BYTES`]).
fn quad_prewarm() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_QUAD_PREWARM").as_deref() == Ok("1");
        if on {
            tracing::info!("pipelines: quad mask participants are prewarmed at creation (VICTORY_QUAD_PREWARM)");
        }
        on
    })
}

/// Whether a draw can set the quad sample mask with this pipeline (the title's
/// dithered fade-in): depth-tested, a 32-bit depth format, triangles, one
/// sample. Most pipelines of that kind never get a variant asked for, so this
/// only gates the opt-in prewarm, never correctness.
fn takes_quad_mask(g: &GraphicsState) -> bool {
    g.depth.DepthEnable.as_bool()
        && g.depth_format == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_D32_FLOAT
        && g.topology == windows::Win32::Graphics::Direct3D12::D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
        && g.samples.Count == 1
}

/// Whether a draw skips waiting for its quad-mask variant: it is a variant and
/// the wait is off (the default). The draw is drawn with the base pipeline
/// meanwhile (the dithered fade-in frames are drawn "whole" until the workers
/// have made the variant — a deliberate visual compromise, checked on the rig).
fn quad_wait_skips(is_quad_variant: bool, waits: bool) -> bool {
    is_quad_variant && !waits
}

/// Whether the opt-in prewarm starts this pipeline: prewarm is on, the commit
/// guard has not tripped, and the pipeline can take a quad mask.
fn quad_prewarm_admits(prewarm: bool, commit_low: bool, eligible: bool) -> bool {
    prewarm && !commit_low && eligible
}

/// Makes `p` on this thread if it is not made yet (waiting for a worker
/// that is making it); whether it has a host pipeline.
pub(crate) fn now(p: &Arc<Pending>) -> bool {
    if p.left_out.is_some() {
        return false;
    }
    p.make();
    p.made.get().is_some_and(|made| made.is_some())
}

/// Whether the pipelines earlier runs drew with are started when the title
/// creates them (`VICTORY_EARLY_LIST=1`, or `VICTORY_EARLY_ALL=1`), not at
/// their first draw or dispatch. Off by default: confirmed first-scene and
/// initialization producers (`scene_input`) always start at creation.
fn early_list() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = ["VICTORY_EARLY_LIST", "VICTORY_EARLY_ALL"]
            .iter()
            .any(|v| std::env::var_os(v).is_some_and(|v| v == "1"));
        if !on {
            tracing::info!("pipelines of earlier runs are made at their first use (VICTORY_EARLY_LIST=1: when the title creates them)");
        }
        on
    })
}

/// At the title's creation of a pipeline: starts it at once if it is a
/// confirmed opening-scene / bake producer, or if `VICTORY_EARLY_LIST=1`
/// (or `VICTORY_EARLY_ALL=1`) is set and an earlier run drew with it.
pub(crate) fn early(p: &Arc<Pending>) {
    if p.left_out.is_some() {
        return;
    }
    // Re-sample the commit guard on a stride so a later headroom drop pauses
    // drawn retention even after the drawn set was first read.
    if DRAWN_CHECKS.fetch_add(1, Ordering::Relaxed).is_multiple_of(DRAWN_COMMIT_CHECK_STRIDE) {
        refresh_drawn_commit_guard();
    }
    let drawn_resident = p.graphics.is_some()
        && keeps_drawn_resident(keep_drawn_pipelines_enabled(), DRAWN_COMMIT_LOW.load(Ordering::Relaxed), drawn_before(&p.key));
    // Opt-in prewarm of the quad-mask participants: the eligible base pipelines
    // are started at creation so their first fade-in draw does not wait, paused
    // below the commit floor (the same guard as drawn retention).
    let quad_prewarm_eligible = quad_prewarm_admits(
        quad_prewarm(),
        DRAWN_COMMIT_LOW.load(Ordering::Relaxed),
        p.graphics.as_deref().is_some_and(takes_quad_mask),
    );
    // The warm manifest passes over an early-list pipeline whose blob is already
    // on disk: its shaders are not translated at startup, the first draw loads
    // it by name. The confirmed producers, the drawn hot subset and the prewarm
    // participants stay resident regardless.
    let early_warm = early_list() && super::library::wanted_early(&p.key);
    if early_warm
        && !p.scene_input
        && !drawn_resident
        && !quad_prewarm_eligible
        && super::manifest::passes_over(&p.key)
    {
        super::manifest::SKIPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if !p.shaders.is_empty() && (p.scene_input || drawn_resident || quad_prewarm_eligible || early_warm) {
        super::library::EARLY.fetch_add(1, Ordering::Relaxed);
        start(p, if p.scene_input { REQUESTED } else { EARLY });
    }
}

/// Whether the frame's budget is one for all threads together.
/// On by default; `VICTORY_PIPELINE_WAIT_SHARED=0` counts per thread.
fn shared_budget() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_WAIT_SHARED").is_none_or(|v| v != "0"))
}

#[derive(Clone, Copy)]
enum WaitKind {
    Draw,
    Screen,
    Compute(Duration),
}

/// Waits on `p` until it finishes, is deferred, or `budget` elapses; returns
/// `true` if the wait timed out.
fn wait_for_pipeline(p: &Pending, started: Instant, budget: Duration) -> bool {
    p.completion.wait_while(started, budget, || {
        p.made.get().is_none()
            && !p.retry_waits()
            && !(p.driver_oom.load(Ordering::Relaxed) && p.queue_state.load(Ordering::Relaxed) == NOT_QUEUED)
    })
}

/// Waits for `p` while frame `frame` has budget left.
fn wait(p: &Pending, frame: u64) {
    let kind = if p.waits_as_screen() { WaitKind::Screen } else { WaitKind::Draw };
    wait_with(p, frame, kind);
}

fn wait_with(p: &Pending, frame: u64, kind: WaitKind) {
    #[cfg(feature = "tracy")]
    let _zone = victory_tracy::zone!("pipeline: wait in the frame's budget");
    // A quad-mask variant is not waited for by default: the draw uses the base
    // pipeline meanwhile, so the title thread is not blocked on its compile.
    if quad_wait_skips(p.quad_variant, quad_variant_waits()) {
        return;
    }
    let (slot, budget, screen) = match kind {
        WaitKind::Draw => (0, wait_budget(), false),
        WaitKind::Screen => (1, screen_budget(), true),
        WaitKind::Compute(budget) => (2, budget, false),
    };
    let room = held_room();
    if budget.is_zero() || room.is_some_and(|r| r.is_zero()) {
        return;
    }
    // The frame the budget belongs to, and what was waited of it (or is
    // taken by a thread waiting now): draws, passes over the screen, compute.
    static SPENT: [Mutex<(u64, Duration)>; 3] = [const { Mutex::new((u64::MAX, Duration::ZERO)) }; 3];
    let spent_of = &SPENT[slot];
    let shared = shared_budget();
    let left = {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        if spent.0 != frame {
            *spent = (frame, Duration::ZERO);
        }
        let mut left = budget.saturating_sub(spent.1);
        if let Some(room) = room {
            left = left.min(room);
        }
        if shared {
            spent.1 += left;
        }
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    let _ = wait_for_pipeline(p, started, left);
    let waited = started.elapsed().min(left);
    if screen && waited > Duration::from_millis(500) {
        tracing::info!(
            ms = waited.as_millis() as u64,
            made = p.made.get().is_some(),
            shaders = ?p.shaders,
            "a pass over the screen was waited for (VICTORY_SCREEN_WAIT_MS=0: dropped past half a second a frame)"
        );
    }
    {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        // A frame that began meanwhile has its own budget.
        if spent.0 == frame {
            if shared {
                spent.1 = spent.1.saturating_sub(left - waited);
            } else {
                spent.1 += waited;
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::PipelineWaitUs, started.elapsed().as_micros() as u64);
}

const NOT_QUEUED: u8 = 0;
const EARLY: u8 = 1;
const REQUESTED: u8 = 2;
const MAKING: u8 = 3;

/// How many workers may make pipelines at once that are known to take long
/// and that no draw has asked for: a quarter of them.
/// `VICTORY_PIPELINE_SLOW=0`: in the order the title creates them, as before.
fn slow_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        if std::env::var_os("VICTORY_PIPELINE_SLOW").is_some_and(|v| v == "0") {
            usize::MAX
        } else {
            (worker_count(None, std::thread::available_parallelism().map_or(2, |n| n.get())) / 4).max(1)
        }
    })
}

struct Queue {
    /// Requested passes over the screen: before all others, and the only ones
    /// [`SCREEN_WORKERS`] take.
    screen: VecDeque<Arc<Pending>>,
    early: VecDeque<Arc<Pending>>,
    /// Those of the early ones known to take long, and how many of them are
    /// being made ([`slow_limit`]).
    slow: VecDeque<Arc<Pending>>,
    slow_now: usize,
    requested: VecDeque<Arc<Pending>>,
}

impl Queue {
    const fn new() -> Self {
        Self {
            screen: VecDeque::new(),
            early: VecDeque::new(),
            slow: VecDeque::new(),
            slow_now: 0,
            requested: VecDeque::new(),
        }
    }

    /// Queues an unrequested pipeline or promotes one queued at creation.
    /// Returns whether it is new to the queue, or `None` if nothing changed.
    fn push(&mut self, p: &Arc<Pending>, priority: u8) -> Option<bool> {
        self.push_as(p, priority, slow_limit() != usize::MAX && super::library::slow(&p.key))
    }

    fn push_as(&mut self, p: &Arc<Pending>, priority: u8, slow: bool) -> Option<bool> {
        let prev = p.queue_state.load(Ordering::Relaxed);
        if prev >= priority {
            return None;
        }
        p.queue_state.store(priority, Ordering::Relaxed);
        if priority == REQUESTED && p.waits_as_screen() {
            self.screen.push_back(p.clone());
        } else if priority == REQUESTED {
            self.requested.push_back(p.clone());
        } else if slow {
            self.slow.push_back(p.clone());
        } else {
            self.early.push_back(p.clone());
        }
        Some(prev == NOT_QUEUED)
    }

    fn pop(&mut self, screens_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
        // An early entry can have been promoted and claimed already.
        let unclaimed = |list: &mut VecDeque<Arc<Pending>>| {
            std::iter::from_fn(|| list.pop_front()).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY)
        };
        let mut p = self.screen.pop_front();
        if p.is_none() && !screens_only {
            p = self.requested.pop_front().or_else(|| unclaimed(&mut self.early));
            if p.is_none() && self.slow_now < slow_limit {
                p = unclaimed(&mut self.slow);
                if let Some(p) = &p {
                    p.was_slow.store(true, Ordering::Relaxed);
                    self.slow_now += 1;
                }
            }
        }
        let p = p?;
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());

/// Three targeted wakeup classes so pushing a pipeline wakes an eligible
/// worker without thundering-herd `notify_all()` across all compiler threads
/// (adapted from VODKA `larp-gpu/src/pipeline/make.rs`, GPL-3.0-or-later).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Work {
    /// Steady general compiler workers (`!screens_only && !hold_worker`).
    General = 0,
    /// Dedicated screen-pass workers (`screens_only`).
    Screen = 1,
    /// Temporary menu-hold boost workers (`hold_worker`).
    Hold = 2,
}

impl Work {
    const fn for_worker(screens_only: bool, hold_worker: bool) -> Self {
        if screens_only {
            Self::Screen
        } else if hold_worker {
            Self::Hold
        } else {
            Self::General
        }
    }

    const fn wake_targets(is_screen: bool) -> &'static [Self] {
        if is_screen {
            &[Self::Screen, Self::General, Self::Hold]
        } else {
            &[Self::General, Self::Hold]
        }
    }

    fn signal(self) -> &'static Condvar {
        static AVAILABLE: [Condvar; 3] = [const { Condvar::new() }; 3];
        &AVAILABLE[self as usize]
    }
}

/// Start or promote work for a draw without waiting behind the entire early
/// list. Queue changes and worker claims happen under the same lock.
fn start(p: &Arc<Pending>, priority: u8) {
    if p.queue_state.load(Ordering::Relaxed) >= priority {
        return;
    }
    if !workers() {
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == NOT_QUEUED {
            p.make();
        }
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(new) = queue.push(p, priority) {
        if new {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        }
        let is_screen = priority == REQUESTED && p.waits_as_screen();
        for &target in Work::wake_targets(is_screen) {
            target.signal().notify_one();
        }
    }
}

/// Workers that make passes over the screen alone, besides the others.
const SCREEN_WORKERS: usize = 2;

/// Takes the next pipeline, or `None` for a hold worker whose timed wait
/// elapsed (so it can re-check whether the menu hold has ended).
fn next(screens_only: bool, hold_worker: bool) -> Option<Arc<Pending>> {
    let signal = Work::for_worker(screens_only, hold_worker).signal();
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(p) = queue.pop(screens_only, slow_limit()) {
            return Some(p);
        }
        if hold_worker {
            let (held, timeout) = signal
                .wait_timeout(queue, Duration::from_secs(1))
                .unwrap_or_else(|e| e.into_inner());
            queue = held;
            if timeout.timed_out() {
                return None;
            }
        } else {
            queue = signal.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// The most workers a PC's memory lets compile at once (each driver compile
/// takes ~0.5 GB of working set). A PC sold with n GiB reports a little under
/// it (31 for 32), so the boundaries are inclusive.
fn memory_cap(ram_gib: Option<u64>) -> usize {
    match ram_gib {
        Some(gb) if gb <= 16 => 4,
        Some(gb) if gb <= 24 => 6,
        Some(gb) if gb <= 32 => 12,
        Some(gb) if gb <= 64 => 16,
        Some(_) => 24,
        None => 8,
    }
}

/// Default pipeline compiler worker count: three quarters of the logical
/// processors, 2 to 24, capped by physical RAM ([`memory_cap`]) so concurrent
/// driver compiles do not exhaust memory or thrash the pagefile on 16-32 GiB PCs.
fn default_workers_for(logical: usize, ram_gib: Option<u64>) -> usize {
    let cpu_target = (logical * 3 / 4).clamp(2, 24);
    cpu_target.min(memory_cap(ram_gib)).max(2)
}

/// How many workers make pipelines while the title is held at its menu (the
/// first compilation, [`holding`]): one per logical processor, up to 24 and to
/// what the memory lets, never fewer than the default ([`default_workers_for`]).
fn hold_workers_for(logical: usize, ram_gib: Option<u64>) -> usize {
    logical.clamp(2, 24).min(memory_cap(ram_gib)).max(default_workers_for(logical, ram_gib))
}

/// `VICTORY_PRELOAD_THREADS`: `low` (a quarter, min 1), `medium` (a half, min 2),
/// `high` (three quarters, clamp 2-24), `max` (all, clamp 2-32), or a number
/// (clamp 1-32). An explicit value is not capped by RAM. `None` when unset or
/// not understood (the RAM-aware default applies).
fn parse_preload_threads(value: Option<&str>, logical: usize) -> Option<usize> {
    match value.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("low") => Some((logical / 4).max(1)),
        Some("medium" | "med") => Some((logical / 2).max(2)),
        Some("high") => Some((logical * 3 / 4).clamp(2, 24)),
        Some("max" | "full") => Some(logical.clamp(2, 32)),
        Some(n) => n.parse::<usize>().ok().map(|v| v.clamp(1, 32)),
        None => None,
    }
}

/// How many workers make pipelines: `asked` (`VICTORY_PIPELINE_WORKERS`, 1 to
/// 64, not RAM-capped), else the RAM-aware default ([`default_workers_for`]).
fn worker_count(asked: Option<usize>, processors: usize) -> usize {
    worker_count_for(asked, processors, crate::cores::total_ram_gib())
}

fn worker_count_for(asked: Option<usize>, processors: usize, ram_gib: Option<u64>) -> usize {
    match asked {
        Some(n) => n.clamp(1, 64),
        None => default_workers_for(processors, ram_gib),
    }
}

/// Whether the menu-hold workers run at normal priority instead of below normal
/// (`VICTORY_PIPELINE_HOLD_PRIORITY=normal`; `below` or unset: below normal).
fn hold_priority_normal() -> bool {
    static NORMAL: OnceLock<bool> = OnceLock::new();
    *NORMAL.get_or_init(|| {
        std::env::var("VICTORY_PIPELINE_HOLD_PRIORITY").is_ok_and(|v| v.trim().eq_ignore_ascii_case("normal"))
    })
}

/// Whether the title is held at its menu for the first compilation: our
/// first-start compile hold (`VICTORY_FIRST_HOLD`, [`super::hold_present`]).
fn holding() -> bool {
    super::hold_present()
}

/// Starts the workers on first use: the steady count plus the menu-hold workers
/// ([`hold_workers_for`]), which leave once the hold ends. The hold workers run
/// below normal priority ([`hold_priority_normal`]); the steady ones keep
/// `VICTORY_PIPELINE_LOWEST`.
fn workers() -> bool {
    static RUNNING: OnceLock<bool> = OnceLock::new();
    *RUNNING.get_or_init(|| {
        let mut running = false;
        let logical = std::thread::available_parallelism().map_or(2, |n| n.get());
        let ram_gib = crate::cores::total_ram_gib();
        let asked = parse_preload_threads(std::env::var("VICTORY_PRELOAD_THREADS").ok().as_deref(), logical).or_else(|| {
            std::env::var("VICTORY_PIPELINE_WORKERS").ok().and_then(|v| v.trim().parse().ok())
        });
        let (steady, while_held) = match asked {
            Some(n) => (n, n),
            None => (default_workers_for(logical, ram_gib), hold_workers_for(logical, ram_gib)),
        };
        tracing::info!(workers = steady, while_held, logical, ram_gib = ?ram_gib, "pipeline workers");
        let screens = if screens_first() { SCREEN_WORKERS } else { 0 };
        for i in 0..while_held + screens {
            let screens_only = i >= while_held;
            let hold_worker = !screens_only && i >= steady;
            const PIPELINE_STACK: usize = 256 << 20;
            let spawned = std::thread::Builder::new()
                .name(format!("victory-pipelines-{i}"))
                .stack_size(PIPELINE_STACK)
                .spawn(move || {
                    let lowest = !screens_only && !hold_worker && std::env::var_os("VICTORY_PIPELINE_LOWEST").is_none_or(|v| v != "0");
                    // SAFETY: a plain call on our own thread.
                    unsafe {
                        use windows::Win32::System::Threading::*;
                        let priority = if hold_worker {
                            if hold_priority_normal() { THREAD_PRIORITY_NORMAL } else { THREAD_PRIORITY_BELOW_NORMAL }
                        } else if lowest {
                            THREAD_PRIORITY_LOWEST
                        } else {
                            THREAD_PRIORITY_BELOW_NORMAL
                        };
                        let _ = SetThreadPriority(GetCurrentThread(), priority);
                    }
                    let mut saw_hold = false;
                    loop {
                        if hold_worker {
                            if holding() {
                                saw_hold = true;
                            } else if saw_hold {
                                return; // the menu hold ended: this spare worker leaves
                            }
                        }
                        let Some(p) = next(screens_only, hold_worker) else { continue };
                        p.make();
                        if p.was_slow.load(Ordering::Relaxed) {
                            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                            queue.slow_now -= 1;
                            for &target in Work::wake_targets(false) {
                                target.signal().notify_one();
                            }
                        }
                        FINISHED.fetch_add(1, Ordering::Relaxed);
                        if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
                            drained();
                        } else {
                            super::library::save_while_busy();
                        }
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "no pipeline worker");
            } else {
                running = true;
            }
        }
        if running {
            progress();
        }
        running
    })
}

/// Pipelines finished by the worker pool since process start (used by the
/// top-of-screen compilation banner to track batch progress).
static FINISHED: AtomicU64 = AtomicU64::new(0);

/// When the top-of-screen pipeline compilation banner is shown
/// (`VICTORY_PIPELINE_BANNER=on|startup|off` and `VICTORY_HIDE_PIPELINE_BANNER=1`).
///
/// Ported from VODKA (`crates/larp-gpu/src/pipeline/make.rs`, GPL-3.0-or-later).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BannerMode {
    On,
    Startup,
    Off,
}

impl BannerMode {
    fn parse(banner: Option<&str>, hide: Option<&str>) -> Self {
        let hidden = hide.is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "on" | "true" | "yes"
            )
        });
        if hidden {
            return Self::Off;
        }
        match banner
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "off" | "0" | "false" | "no" => Self::Off,
            "startup" => Self::Startup,
            _ => Self::On,
        }
    }

    fn from_env() -> Self {
        Self::parse(
            std::env::var("VICTORY_PIPELINE_BANNER").ok().as_deref(),
            std::env::var("VICTORY_HIDE_PIPELINE_BANNER").ok().as_deref(),
        )
    }
}

/// Starts the background thread that publishes the 40-column top-of-screen
/// "Compiling pipelines" progress banner (`Place::Top`) during startup hold
/// or any batch of `SHOWN_FROM` (10) or more pipelines.
fn progress() {
    /// A batch smaller than this after the hold is not shown: a handful
    /// made in play would flash the bar.
    const SHOWN_FROM: u64 = 10;
    let mode = BannerMode::from_env();
    if mode == BannerMode::Off {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("victory-pipelines-progress".into())
        .spawn(move || {
            let mut batch_from = FINISHED.load(Ordering::Relaxed);
            let mut shown: Option<(u64, u64)> = None;
            loop {
                std::thread::sleep(Duration::from_millis(250));
                let waiting = WAITING.load(Ordering::Relaxed);
                let made = FINISHED.load(Ordering::Relaxed).saturating_sub(batch_from);
                let of = made + waiting;
                let hold = holding();
                if waiting == 0 && !hold {
                    batch_from = FINISHED.load(Ordering::Relaxed);
                    if shown.take().is_some() {
                        crate::overlay::hide_top();
                    }
                    continue;
                }
                let visible = hold || (mode == BannerMode::On && of >= SHOWN_FROM);
                if visible && shown != Some((made, of)) {
                    shown = Some((made, of));
                    crate::overlay::show_at_top(progress_panel(made, of));
                } else if !visible && shown.take().is_some() {
                    crate::overlay::hide_top();
                }
            }
        });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "pipelines: no thread for compilation banner");
    }
}

/// The 40-column top compilation progress panel: count + accent progress bar.
fn progress_panel(made: u64, of: u64) -> crate::overlay::Panel {
    use crate::overlay::{Band, Panel, Row, Span, Tone};
    const COLUMNS: u16 = 40;
    let count = format!("{made} / {of}");
    let filled = if of == 0 {
        u16::MAX
    } else {
        ((u128::from(made) * u128::from(u16::MAX) / u128::from(of)).min(u128::from(u16::MAX))) as u16
    };
    Panel {
        columns: COLUMNS,
        rows: vec![
            Row {
                band: Band::Plain,
                spans: vec![
                    Span {
                        column: 0,
                        text: "Compiling pipelines".into(),
                        tone: Tone::Text,
                    },
                    Span {
                        column: COLUMNS.saturating_sub(count.len() as u16),
                        text: count,
                        tone: Tone::Value,
                    },
                ],
            },
            Row {
                band: Band::Meter {
                    parts: vec![(filled, crate::overlay::accent_rgb())],
                    mark: None,
                    thick: 4,
                },
                spans: Vec::new(),
            },
        ],
    }
}

/// The most pipelines waiting at once since the workers last ran out.
static PEAK: AtomicU64 = AtomicU64::new(0);

/// The workers ran out of work: logged after a batch of 10 or more, and
/// the cache saved (at most every 20 s).
fn drained() {
    use super::library::{EARLY, LOADED, MADE};
    if PEAK.swap(0, Ordering::Relaxed) >= 10 {
        tracing::info!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            started_early = EARLY.load(Ordering::Relaxed),
            "host pipelines all made"
        );
    }
    super::library::save(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialization_producers_are_started_early_without_classifying_recurring_skinning() {
        let pending = |stage: &'static str, text: &[u8]| {
            let data = [stage.as_bytes(), b":", text].concat();
            Pending::new(vec![super::super::shader(stage, &data)], None)
        };
        let name = b"CS_ComputeBlendshapeMappings";
        let p = pending("compute", name);
        assert!(p.required_initialization && p.scene_input && p.screen);
        assert!(!pending("pixel", name).required_initialization);
        assert!(!pending("compute", b"CS_PedStandardSkinning_0").required_initialization);

        let cull = pending("compute", b"CS_Tree_BatchCull_0123abcd_Wrapped");
        assert!(cull.cull_chain && cull.scene_input && cull.screen);
        assert!(!pending("vertex", b"CS_Tree_BatchCull_0123abcd_Wrapped").cull_chain);
    }

    #[test]
    fn first_initialization_dispatch_waits_for_the_compiler_past_the_frame_budget() {
        let mut p = Pending::new(Vec::new(), None);
        p.required_initialization = true;
        p.queue_state.store(MAKING, Ordering::Relaxed);
        let p = Arc::new(p);
        let entered = std::sync::Barrier::new(2);
        let (release, gate) = std::sync::mpsc::channel();
        let (returned, result) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let worker = p.clone();
            let worker_entered = &entered;
            scope.spawn(move || {
                let _lock = worker.building.lock().unwrap();
                worker_entered.wait();
                gate.recv().unwrap();
                let _ = worker.made.set(None);
            });
            entered.wait();
            scope.spawn(|| returned.send(ready(&p).is_some()).unwrap());
            let early = result.recv_timeout(Duration::from_millis(650));
            release.send(()).unwrap();
            assert!(matches!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
            assert!(!result.recv_timeout(Duration::from_secs(10)).unwrap());
        });
        assert!(p.made.get().is_some());
        assert!(!p.reported_pending.load(Ordering::Relaxed));
    }

    #[test]
    fn worker_count_follows_the_processors_and_the_switch() {
        // An explicit count is kept (1 to 64), never RAM-capped.
        assert_eq!(worker_count_for(Some(0), 24, Some(8)), 1);
        assert_eq!(worker_count_for(Some(20), 24, Some(8)), 20);
        assert_eq!(worker_count_for(Some(12), 8, Some(4)), 12);
        // The default is three quarters of the logical processors, 2 to 24,
        // capped by RAM (well-provisioned machines here).
        assert_eq!(worker_count_for(None, 1, Some(64)), 2);
        assert_eq!(worker_count_for(None, 24, Some(128)), 18);
        assert_eq!(worker_count_for(None, 64, Some(128)), 24);
        assert_eq!(worker_count_for(None, 8, Some(16)), 4);
        assert_eq!(worker_count_for(None, 16, Some(24)), 6);
    }

    #[test]
    fn default_and_hold_workers_scale_with_cpu_and_ram() {
        // memory_cap boundaries (a PC reports a little under its sold size).
        assert_eq!(memory_cap(Some(8)), 4);
        assert_eq!(memory_cap(Some(16)), 4);
        assert_eq!(memory_cap(Some(24)), 6);
        assert_eq!(memory_cap(Some(32)), 12);
        assert_eq!(memory_cap(Some(64)), 16);
        assert_eq!(memory_cap(Some(128)), 24);
        assert_eq!(memory_cap(None), 8);
        // default = 3/4 logical clamp 2..24, then RAM cap, floor 2.
        assert_eq!(default_workers_for(1, None), 2);
        assert_eq!(default_workers_for(8, Some(64)), 6);
        assert_eq!(default_workers_for(32, Some(64)), 16);
        assert_eq!(default_workers_for(32, Some(128)), 24);
        assert_eq!(default_workers_for(32, None), 8);
        assert_eq!(default_workers_for(4, Some(16)), 3);
        // hold = 1 per logical clamp 2..24, RAM cap, never below the default.
        assert_eq!(hold_workers_for(32, Some(64)), 16);
        assert_eq!(hold_workers_for(32, Some(128)), 24);
        assert_eq!(hold_workers_for(8, Some(16)), 4);
        assert_eq!(hold_workers_for(2, Some(128)), 2);
        assert_eq!(hold_workers_for(64, Some(128)), 24);
        // The hold count is never below the default count.
        for logical in [1, 2, 4, 8, 16, 24, 32, 64] {
            for ram in [None, Some(8), Some(16), Some(24), Some(32), Some(64), Some(128)] {
                assert!(hold_workers_for(logical, ram) >= default_workers_for(logical, ram));
            }
        }
    }

    #[test]
    fn preload_threads_named_modes_and_clamps() {
        // low = quarter (min 1), medium = half (min 2), high = 3/4 clamp 2..24,
        // max = all clamp 2..32, a number clamp 1..32; an explicit value is not
        // RAM-capped (parse takes no RAM).
        assert_eq!(parse_preload_threads(Some("low"), 32), Some(8));
        assert_eq!(parse_preload_threads(Some("low"), 2), Some(1));
        assert_eq!(parse_preload_threads(Some("medium"), 32), Some(16));
        assert_eq!(parse_preload_threads(Some("med"), 3), Some(2));
        assert_eq!(parse_preload_threads(Some("high"), 32), Some(24));
        assert_eq!(parse_preload_threads(Some("high"), 1), Some(2));
        assert_eq!(parse_preload_threads(Some("max"), 32), Some(32));
        assert_eq!(parse_preload_threads(Some("full"), 64), Some(32));
        assert_eq!(parse_preload_threads(Some("max"), 1), Some(2));
        assert_eq!(parse_preload_threads(Some("12"), 32), Some(12));
        assert_eq!(parse_preload_threads(Some("0"), 32), Some(1));
        assert_eq!(parse_preload_threads(Some("99"), 32), Some(32));
        assert_eq!(parse_preload_threads(Some(" HIGH "), 16), Some(12));
        assert_eq!(parse_preload_threads(None, 32), None);
        assert_eq!(parse_preload_threads(Some("bogus"), 32), None);
        assert_eq!(parse_preload_threads(Some(""), 32), None);
    }

    #[test]
    fn a_panicking_pipeline_is_refused_and_the_worker_continues() {
        let bad = Arc::new(Pending::new(Vec::new(), None));
        let good = Arc::new(Pending::new(Vec::new(), None));
        let failed = bad.clone();
        let next = good.clone();
        let worker = std::thread::spawn(move || {
            failed.make_with(|_| panic!("synthetic pipeline build panic"));
            next.make_with(|_| None);
        });

        worker.join().expect("the pipeline worker should survive");
        assert!(matches!(bad.made.get(), Some(None)));
        assert!(matches!(good.made.get(), Some(None)));

        bad.make_with(|_| panic!("the refused pipeline should stay complete"));
    }

    #[test]
    fn first_use_is_made_by_a_worker() {
        let p = Arc::new(Pending::new(Vec::new(), None));
        assert!(ready(&p).is_none());
        assert_ne!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        let started = Instant::now();
        while p.made.get().is_none() && started.elapsed() < Duration::from_secs(10) {
            std::thread::yield_now();
        }
        assert!(matches!(p.made.get(), Some(None)));
    }

    #[test]
    fn pending_pipeline_is_recorded_for_the_next_launch() {
        let mut p = Pending::new(Vec::new(), None);
        p.key = "pending-pipeline-test".to_owned();
        p.queue_state.store(MAKING, Ordering::Relaxed);
        let p = Arc::new(p);

        assert!(!super::super::library::wanted_early(&p.key));
        assert!(ready(&p).is_none());
        assert!(super::super::library::wanted_early(&p.key));
    }

    #[test]
    fn pipelines_left_out_are_counted_and_never_queued() {
        let mut p = Pending::new(Vec::new(), None);
        p.left_out = Some("shades ray-tracing hits without BVH, left out");
        let p = Arc::new(p);
        let before = LEFT_OUT.load(Ordering::Relaxed);
        assert!(ready(&p).is_none());
        assert!(ready(&p).is_none());
        assert!(!now(&p));
        assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        assert!(p.made.get().is_none());
        assert!(LEFT_OUT.load(Ordering::Relaxed) >= before + 2);
        #[cfg(feature = "diagnostics")]
        assert_eq!(
            missing(&p).as_deref(),
            Some("left out on purpose: shades ray-tracing hits without BVH, left out")
        );
    }

    #[test]
    fn a_compile_put_off_for_memory_is_tried_again_not_recorded() {
        let slot: OnceLock<Option<u32>> = OnceLock::new();
        assert!(!settle(&slot, None, true));
        assert!(slot.get().is_none());
        assert!(settle(&slot, Some(7), false));
        assert_eq!(slot.get(), Some(&Some(7)));
        assert!(!settle(&slot, Some(8), false), "recorded once");
        let other: OnceLock<Option<u32>> = OnceLock::new();
        assert!(settle(&other, Some(1), true));
        let own: OnceLock<Option<u32>> = OnceLock::new();
        assert!(settle(&own, None, false));
        assert_eq!(own.get(), Some(&None));
    }

    #[test]
    fn a_deferred_compile_exits_the_wait_without_a_timeout() {
        let p = Pending::new(Vec::new(), None);
        assert!(wait_for_pipeline(&p, Instant::now(), Duration::ZERO));
        std::thread::scope(|threads| {
            let (starting, started) = std::sync::mpsc::channel();
            let (result, finished) = std::sync::mpsc::channel();
            let pipeline = &p;
            threads.spawn(move || {
                starting.send(()).unwrap();
                let timed_out = wait_for_pipeline(pipeline, Instant::now(), Duration::from_secs(5));
                result.send(timed_out).unwrap();
            });
            started.recv().unwrap();
            p.retry_at.store(u64::MAX, Ordering::Relaxed);
            p.completion.notify();
            assert!(!finished.recv_timeout(Duration::from_secs(2)).expect("waiter left on deferral"));
            assert!(p.made.get().is_none());
        });
    }

    #[test]
    fn a_waiter_wakes_when_the_driver_defers_a_live_pipeline() {
        let p = Pending::new(Vec::new(), None);
        p.queue_state.store(MAKING, Ordering::Relaxed);
        std::thread::scope(|threads| {
            let (starting, started) = std::sync::mpsc::channel();
            let pending = &p;
            let waiter = threads.spawn(move || {
                starting.send(()).unwrap();
                wait_for_pipeline(pending, Instant::now(), Duration::from_secs(2))
            });
            started.recv().unwrap();
            p.make_with(|driver_oom| {
                *driver_oom = true;
                None
            });
            assert!(!waiter.join().unwrap(), "driver deferral should finish the wait before timeout");
        });
    }

    #[test]
    fn driver_retry_slot_is_shared_across_contending_workers() {
        let next = AtomicU64::new(0);
        let until = DRIVER_RETRY_INTERVAL_MS;
        let granted = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(|| {
                    if reserve_driver_retry(&next, 1000) {
                        granted.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(granted.load(Ordering::Relaxed), 1);
        assert!(!reserve_driver_retry(&next, 1000 + until - 1));
        assert!(reserve_driver_retry(&next, 1000 + until));
    }

    #[test]
    fn a_pipeline_whose_compile_was_put_off_for_memory_is_made_later() {
        let p = Arc::new(Pending::new(Vec::new(), None));
        p.queue_state.store(MAKING, Ordering::Relaxed);
        p.make_with(|driver_oom| {
            *driver_oom = true;
            None
        });
        assert!(p.made.get().is_none());
        assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        assert!(p.retry_waits());
        let began = Instant::now();
        assert!(ready(&p).is_none());
        assert!(began.elapsed() < Duration::from_millis(400), "no budget spent waiting for a paused pipeline");
        // The pause is over and the memory is back: the build runs again.
        p.retry_at.store(0, Ordering::Relaxed);
        assert!(!p.retry_waits());
        let mut ran = false;
        p.make_with(|_| {
            ran = true;
            None
        });
        assert!(ran);
        assert!(matches!(p.made.get(), Some(None)));
    }

    #[test]
    fn draws_promote_early_pipelines_without_claiming_them_twice() {
        let earlier = Arc::new(Pending::new(Vec::new(), None));
        let promoted = Arc::new(Pending::new(Vec::new(), None));
        let requested = Arc::new(Pending::new(Vec::new(), None));
        let mut queue = Queue::new();

        assert_eq!(queue.push(&earlier, EARLY), Some(true));
        assert_eq!(queue.push(&promoted, EARLY), Some(true));
        assert_eq!(queue.push(&requested, REQUESTED), Some(true));
        assert_eq!(queue.push(&promoted, REQUESTED), Some(false));
        assert_eq!(queue.push(&promoted, REQUESTED), None);

        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &requested));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &promoted));
        assert_eq!(queue.push(&promoted, REQUESTED), None);
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &earlier));
        assert!(queue.pop(false, 1).is_none());
    }

    #[test]
    fn pipelines_known_to_take_long_leave_workers_for_the_others() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (long, longer, asked, quick) = (new(), new(), new(), new());
        let mut queue = Queue::new();
        for p in [&long, &longer, &asked] {
            assert_eq!(queue.push_as(p, EARLY, true), Some(true));
        }
        assert_eq!(queue.push_as(&quick, EARLY, false), Some(true));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &quick));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &long));
        assert!(queue.pop(false, 1).is_none());
        assert_eq!(queue.push_as(&asked, REQUESTED, true), Some(false));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &asked));
        assert!(!asked.was_slow.load(Ordering::Relaxed));
        assert!(queue.pop(false, 1).is_none());
        queue.slow_now -= 1;
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &longer));
        assert!(queue.pop(false, 1).is_none());
    }

    #[test]
    fn passes_over_the_screen_go_first() {
        let of = |screen| {
            let mut p = Pending::new(Vec::new(), None);
            p.screen = screen;
            Arc::new(p)
        };
        let (world, screen) = (of(false), of(true));
        let mut queue = Queue::new();
        assert_eq!(queue.push(&world, REQUESTED), Some(true));
        assert_eq!(queue.push(&screen, REQUESTED), Some(true));
        assert!(Arc::ptr_eq(&queue.pop(true, 1).unwrap(), &screen));
        assert!(queue.pop(true, 1).is_none());
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &world));
    }

    #[test]
    fn compute_budget_parses_defaults_limits_and_unlimited() {
        assert_eq!(parse_compute_budget(None), Some(Duration::from_millis(12_000)));
        assert_eq!(parse_compute_budget(Some("0")), Some(Duration::ZERO));
        assert_eq!(parse_compute_budget(Some("5000")), Some(Duration::from_millis(5000)));
        assert_eq!(parse_compute_budget(Some("unlimited")), None);
        assert_eq!(parse_compute_budget(Some("UNLIMITED")), None);
        assert_eq!(parse_compute_budget(Some("bogus")), Some(Duration::from_millis(12_000)));
    }

    #[test]
    fn probe_reports_pending_and_failed_without_blocking() {
        let p = Pending::new(Vec::new(), None);
        assert_eq!(probe(&p), State::Pending);
        p.make();
        assert_eq!(probe(&p), State::Failed);
    }

    #[test]
    fn dead_rt_kind_classifies_only_bvh_compute_shaders() {
        assert_eq!(
            dead_rt_kind(b"..\0CSComputeSkinningRigidVelocity_1c34db0a_Wrapped\0.."),
            Some(DeadRtKind::Skin)
        );
        assert_eq!(
            dead_rt_kind(b"..\0bvh_skinning:CSComputeTreeAnim_a94c1bf5_Wrapped\0.."),
            Some(DeadRtKind::Skin)
        );
        assert_eq!(
            dead_rt_kind(b"..\0bvh_skinning:CSComputeCable_7ee38556_Wrapped\0.."),
            Some(DeadRtKind::Skin)
        );
        assert_eq!(
            dead_rt_kind(b"..\0bvh_skinning:CSUnpackVB_a833fd7f_Wrapped\0.."),
            Some(DeadRtKind::Skin)
        );
        assert_eq!(
            dead_rt_kind(b"..\0CSGenerateHairVB_c88a8f19_Wrapped\0.."),
            Some(DeadRtKind::Hair)
        );
        assert_eq!(
            dead_rt_kind(b"..\0bvh_skinning_smh:CSGenerateHairIB_6b167b2c_Wrapped\0.."),
            Some(DeadRtKind::Hair)
        );
        assert_eq!(
            dead_rt_kind(b"..\0CS_ScreenProbes_TraceRays_BVH_1234\0.."),
            Some(DeadRtKind::ProbeTraceBvh)
        );
        assert_eq!(dead_rt_kind(b"..\0CS_ScreenProbes_TraceRays_BVH_Voxels_1234\0.."), None);
        assert_eq!(dead_rt_kind(b"..\0CS_ScreenProbes_TraceRays_BVH_Fallback_1234\0.."), None);
        assert_eq!(
            dead_rt_kind(b"..\0CS_RaytraceVBuffer_5678\0.."),
            Some(DeadRtKind::RaytraceVBuffer)
        );
        assert_eq!(dead_rt_kind(b"..\0CS_RaytraceVBuffer_Voxels_5678\0.."), None);
        assert_eq!(
            dead_rt_kind(b"..\0sr_tracing:CS_RaytraceShadows_Mixed_22f3acbc_Wrapped\0.."),
            Some(DeadRtKind::RaytraceShadows)
        );
        assert_eq!(dead_rt_kind(b"..\0CS_Primary_GatherCopy_abcd\0.."), Some(DeadRtKind::ProbeHitShade));
        assert_eq!(
            dead_rt_kind(b"..\0indirect_light_probes:CS_Primary_GenerateShaderBins_700a079e_Wrapped\0.."),
            Some(DeadRtKind::ProbeHitShade)
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_light_probes:CS_IrradianceCache_ShadowTrace_WithFar_ad5ad774_Wrapped\0.."),
            Some(DeadRtKind::ProbeHitShade)
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_light_probes:CS_ShadeAlpha_68a7b5b7_Wrapped\0.."),
            Some(DeadRtKind::ProbeHitShade)
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_diffuse_lighting:CS_ScreenProbes_GenerateShaderBins_f54cc70b_Wrapped\0.."),
            Some(DeadRtKind::ProbeHitShade)
        );
        assert_eq!(
            dead_rt_kind(b"..\0sr_tracing:CS_ResolveVBuffer_ddc66de0_Wrapped\0.."),
            Some(DeadRtKind::ProbeHitShade)
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_diffuse_lighting:CS_ResolveVBuffer_ce96dfbc_Wrapped\0.."),
            Some(DeadRtKind::ProbeHitShade)
        );
        assert_eq!(dead_rt_kind(b"..\0sr_tracing:CS_ResolveVBuffer_Voxels_8e44c65a_Wrapped\0.."), None);
        assert_eq!(dead_rt_kind(b"..\0indirect_diffuse_lighting:CS_ResolveVBuffer_Voxels_07b1ef79_Wrapped\0.."), None);
        assert_eq!(
            dead_rt_kind(b"..\0indirect_light_probes:CS_Primary_ShadeCopy_a40799d4_Wrapped\0.."),
            Some(DeadRtKind::ConstAmbientPrimaryProbes)
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_light_probes:CS_Primary_GatherVBuffer_WithFar_cc76bb5a_Wrapped\0.."),
            Some(DeadRtKind::ConstAmbientPrimaryProbes)
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_diffuse_lighting:CS_ScreenProbes_Inject_19876d57_Wrapped\0.."),
            Some(DeadRtKind::ConstAmbientScreenProbes)
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_diffuse_lighting:CS_FinalGather_0_1_1_0_a1d0fa7d_Wrapped\0.."),
            Some(DeadRtKind::ConstAmbientScreenProbes)
        );
        assert_eq!(dead_rt_kind(b"..\0CS_PedStandardSkinning_1234\0.."), None);
        assert_eq!(dead_rt_kind(b"..\0CS_PosOnlyLodSkinning_1234\0.."), None);
        assert_eq!(dead_rt_kind(b"..\0computeclothSkinning_1234\0.."), None);
        assert_eq!(dead_rt_kind(b"..\0indirect_diffuse_lighting:CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped\0.."), None);
        assert_eq!(
            dead_rt_kind(b"..\0indirect_diffuse_lighting:CS_ScreenSpaceBentConesCheckerboard_d66945e6_Wrapped\0.."),
            None
        );
        assert_eq!(dead_rt_kind(b"..\0indirect_light_probes:CS_Primary_FirstFrameClear_8a9a5099_Wrapped\0.."), None);
        assert_eq!(dead_rt_kind(b"..\0indirect_light_probes:CS_GatherAndShadeAlpha_Fallback_2ac320bb_Wrapped\0.."), None);
        assert_eq!(
            dead_rt_kind(b"..\0indirect_light_probes:CS_SpatialFilterAlpha_08e7839f_Wrapped\0.."),
            Some(DeadRtKind::ConstAmbientPrimaryProbes)
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_light_probes:CS_IrradianceCache_IntegrateIrradianceSH_cb05754f_Wrapped\0.."),
            None
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_light_probes:CS_LightMixer_SampleIrradianceCache_72e643bc_Wrapped\0.."),
            None
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_diffuse_lighting:CS_DeferredFallback_BVH_12345678_Wrapped\0.."),
            Some(DeadRtKind::ProbeTraceBvh)
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_light_probes:CS_IrradianceCache_GatherVBuffer_WithFar_12345678_Wrapped\0.."),
            Some(DeadRtKind::ConstAmbientPrimaryProbes)
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_light_probes:CS_Alpha_GenerateArgs_5b659025_Wrapped\0.."),
            Some(DeadRtKind::ConstAmbientPrimaryProbes)
        );
        assert_eq!(
            dead_rt_kind(b"..\0indirect_diffuse_lighting:CS_ScreenProbes_ActivateRays_39f0e9ae_Wrapped\0.."),
            Some(DeadRtKind::ConstAmbientScreenProbes)
        );
        assert_eq!(dead_rt_kind(b"..\0rtdirectionalshadows:CS_RTDistantShadowTrace32_Tiled_d6296256_Wrapped\0.."), None);
        assert_eq!(dead_rt_kind(b"..\0shadowmask:CS_TraceShadowRays_Checkerboard_c568be8a_Wrapped\0.."), None);
        assert_eq!(dead_rt_kind(b"..\0sr_tracing:CS_ResolveScreenSpace_ed816b5d_Wrapped\0.."), None);
    }

    #[test]
    fn dead_rt_policy_respects_bvh_builder_and_opt_in_flags() {
        use std::ffi::OsStr;
        let off = DeadRtPolicy::from_env(None, None, None, None, None, None);
        assert!(!off.skip_dead && !off.skip_gather_copy && !off.skip_const_gi && !off.skip_screen_probes);
        let dead_dynamic = DeadRtPolicy::from_env(
            Some(OsStr::new("0")),
            Some(OsStr::new("1")),
            None,
            Some(OsStr::new("0.8")),
            None,
            Some(OsStr::new("1")),
        );
        assert!(dead_dynamic.skip_dead && !dead_dynamic.skip_gather_copy && !dead_dynamic.skip_const_gi && !dead_dynamic.skip_screen_probes);
        let dead_const_default = DeadRtPolicy::from_env(
            Some(OsStr::new("0")),
            Some(OsStr::new("1")),
            None,
            Some(OsStr::new("constant:0.55")),
            None,
            None,
        );
        assert!(
            dead_const_default.skip_dead
                && !dead_const_default.skip_gather_copy
                && !dead_const_default.skip_const_gi
                && !dead_const_default.skip_screen_probes
        );
        let dead_screen_probes_only = DeadRtPolicy::from_env(
            Some(OsStr::new("0")),
            Some(OsStr::new("1")),
            None,
            Some(OsStr::new("constant:0.55")),
            None,
            Some(OsStr::new("1")),
        );
        assert!(dead_screen_probes_only.skip_dead && !dead_screen_probes_only.skip_const_gi && dead_screen_probes_only.skip_screen_probes);
        let dead_const_opt_in = DeadRtPolicy::from_env(
            Some(OsStr::new("0")),
            Some(OsStr::new("1")),
            None,
            Some(OsStr::new("constant:0.55")),
            Some(OsStr::new("1")),
            None,
        );
        assert!(
            dead_const_opt_in.skip_dead
                && !dead_const_opt_in.skip_gather_copy
                && dead_const_opt_in.skip_const_gi
                && dead_const_opt_in.skip_screen_probes
        );
        let const_disabled = DeadRtPolicy::from_env(
            Some(OsStr::new("0")),
            Some(OsStr::new("1")),
            Some(OsStr::new("1")),
            Some(OsStr::new("constant:0.55")),
            Some(OsStr::new("0")),
            Some(OsStr::new("0")),
        );
        assert!(
            const_disabled.skip_dead
                && const_disabled.skip_gather_copy
                && !const_disabled.skip_const_gi
                && !const_disabled.skip_screen_probes
        );
        let with_bvh = DeadRtPolicy::from_env(
            Some(OsStr::new("1")),
            Some(OsStr::new("1")),
            Some(OsStr::new("1")),
            Some(OsStr::new("constant:0.55")),
            Some(OsStr::new("1")),
            Some(OsStr::new("1")),
        );
        assert!(!with_bvh.skip_dead && !with_bvh.skip_gather_copy && !with_bvh.skip_const_gi && !with_bvh.skip_screen_probes);
    }

    #[test]
    fn leave_out_parses_hashes_prefixes_junk_and_spaces() {
        // Empty / unset: nothing valid, nothing invalid.
        assert_eq!(parse_leave_out(None), (Vec::new(), Vec::new()));
        assert_eq!(parse_leave_out(Some("")), (Vec::new(), Vec::new()));
        assert_eq!(parse_leave_out(Some(" , ,")), (Vec::new(), Vec::new()));
        // One and several, with surrounding spaces.
        let one = "0123456789abcdef".to_owned();
        assert_eq!(parse_leave_out(Some(" 0123456789abcdef ")), (vec![one.clone()], Vec::new()));
        let two = "fedcba9876543210".to_owned();
        assert_eq!(
            parse_leave_out(Some("0123456789abcdef, fedcba9876543210")),
            (vec![one.clone(), two.clone()], Vec::new())
        );
        // Optional 0x / 0X prefix, upper-case normalised, duplicates collapsed.
        assert_eq!(
            parse_leave_out(Some("0x0123456789ABCDEF,0X0123456789abcdef")),
            (vec![one.clone()], Vec::new())
        );
        // Junk entries are returned as invalid (logged and ignored), valid ones kept.
        let (valid, invalid) = parse_leave_out(Some("0123456789abcdef,zzz,0123456789abcde,0123456789abcdef00,gggggggggggggggg"));
        assert_eq!(valid, vec![one]);
        assert_eq!(invalid, ["zzz", "0123456789abcde", "0123456789abcdef00", "gggggggggggggggg"]);
    }

    #[test]
    fn a_pipeline_named_in_leave_out_is_skipped_and_the_others_are_not() {
        let named = super::super::shader("pixel", b"leave-out named shader");
        let other = super::super::shader("pixel", b"leave-out other shader");
        let hashes = vec![named.hash.clone()];
        assert!(named_in_leave_out(std::slice::from_ref(&named), &hashes));
        assert!(!named_in_leave_out(std::slice::from_ref(&other), &hashes));
        assert!(!named_in_leave_out(&[named.clone(), other.clone()], &[]), "an empty list leaves every pipeline alone");

        // The named pipeline is left out: no host pipeline is made, its draws are
        // counted, and it is never queued; the other pipeline is unaffected.
        let mut skipped = Pending::new(vec![named.clone()], None);
        skipped.left_out = named_in_leave_out(&skipped.shaders, &hashes).then_some("named in VICTORY_LEAVE_OUT");
        assert_eq!(skipped.left_out, Some("named in VICTORY_LEAVE_OUT"));
        let skipped = Arc::new(skipped);
        let before = LEFT_OUT.load(Ordering::Relaxed);
        assert!(ready(&skipped).is_none());
        assert!(!now(&skipped));
        assert_eq!(skipped.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        assert!(skipped.made.get().is_none(), "a skipped pipeline never makes a PSO");
        assert!(LEFT_OUT.load(Ordering::Relaxed) > before);

        let untouched = Arc::new(Pending::new(vec![other], None));
        assert!(untouched.left_out.is_none(), "a pipeline not named is left out by nothing here");
    }

    #[test]
    fn keep_drawn_parses_off_words_with_trim_and_preload_disables_it() {
        for off in ["0", "off", "OFF", " false ", "no", "No", "0 ", "0\r"] {
            assert!(!parse_keep_drawn_pipelines(Some(off)), "{off:?}");
        }
        for on in [None, Some("1"), Some(""), Some("on"), Some("true"), Some("yes"), Some("2")] {
            assert!(parse_keep_drawn_pipelines(on), "{on:?}");
        }
        // A preload run leaves before any input: the feature is off for it.
        for preload in ["1", "on", "TRUE", " yes ", "1 "] {
            assert!(preload_asked(Some(preload)), "{preload:?}");
        }
        for normal in [None, Some("0"), Some("0 "), Some(""), Some("off"), Some("2")] {
            assert!(!preload_asked(normal), "{normal:?}");
        }
    }

    #[test]
    fn drawn_retention_pauses_below_the_commit_floor_and_warns_once() {
        let gib = 1u64 << 30;
        assert!(drawn_commit_headroom_low(0));
        assert!(drawn_commit_headroom_low(4 * gib - 1));
        assert!(!drawn_commit_headroom_low(4 * gib));
        assert!(!drawn_commit_headroom_low(64 * gib));
        // Retention needs the feature on, the guard not tripped, and an earlier draw.
        assert!(keeps_drawn_resident(true, false, true));
        assert!(!keeps_drawn_resident(true, true, true), "low commit pauses retention");
        assert!(!keeps_drawn_resident(false, false, true), "the feature is off");
        assert!(!keeps_drawn_resident(true, false, false), "no earlier draw");
        // The warning is logged once.
        let warned = AtomicBool::new(false);
        assert!(commit_warn_once(&warned));
        assert!(!commit_warn_once(&warned));
        assert!(!commit_warn_once(&warned));
    }

    #[test]
    fn quad_mask_eligibility_is_depth_tested_single_sample_triangles() {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE, D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        };
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT};
        let eligible = || {
            let mut g = GraphicsState::default();
            g.depth.DepthEnable = true.into();
            g.depth_format = DXGI_FORMAT_D32_FLOAT;
            g.topology = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
            g.samples.Count = 1;
            g
        };
        assert!(takes_quad_mask(&eligible()));
        let mut g = eligible();
        g.depth.DepthEnable = false.into();
        assert!(!takes_quad_mask(&g), "depth test off");
        let mut g = eligible();
        g.depth_format = DXGI_FORMAT_D24_UNORM_S8_UINT;
        assert!(!takes_quad_mask(&g), "another depth format");
        let mut g = eligible();
        g.topology = D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE;
        assert!(!takes_quad_mask(&g), "not triangles");
        let mut g = eligible();
        g.samples.Count = 2;
        assert!(!takes_quad_mask(&g), "more than one sample");
        assert!(!takes_quad_mask(&GraphicsState::default()), "the default state takes no quad mask");
    }

    #[test]
    fn a_quad_variant_is_not_waited_for_by_default_and_prewarm_pauses_low_commit() {
        // Default (waits off): a variant does not block the draw; with the wait
        // on it does; a non-variant is never skipped by this rule.
        assert!(quad_wait_skips(true, false));
        assert!(!quad_wait_skips(true, true));
        assert!(!quad_wait_skips(false, false));
        assert!(!quad_wait_skips(false, true));
        // Prewarm needs the flag on, the guard not tripped, and an eligible pipeline.
        assert!(quad_prewarm_admits(true, false, true));
        assert!(!quad_prewarm_admits(true, true, true), "low commit pauses prewarm retention");
        assert!(!quad_prewarm_admits(false, false, true), "prewarm is opt-in");
        assert!(!quad_prewarm_admits(true, false, false), "not a quad mask participant");
    }

    #[test]
    fn retention_floor_clamps_and_hysteresis_recovers_after_512_mib() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        assert_eq!(retention_floor(None), 4 * GIB);
        assert_eq!(retention_floor(Some("bogus")), 4 * GIB);
        assert_eq!(retention_floor(Some("512")), 2 * GIB);
        assert_eq!(retention_floor(Some("2048")), 2 * GIB);
        assert_eq!(retention_floor(Some(" 6144 ")), 6 * GIB);

        let floor = 4 * GIB;
        let resume = floor + 512 * MIB;
        let mut checks = RetentionChecks::default();
        for low in [None, Some((floor - 1, resume)), Some((resume, floor - 1))] {
            assert!(checks.allows(floor, || Some((floor, floor))));
            assert!(!checks.allows(floor, || low));
            for sample in [(resume - 1, resume), (resume, resume - 1), (resume, resume)] {
                for _ in 1..64 {
                    assert!(!checks.allows(floor, || panic!("early recovery check")));
                }
                assert_eq!(checks.allows(floor, || Some(sample)), sample == (resume, resume));
            }
            for _ in 1..32 {
                assert!(checks.allows(floor, || panic!("early headroom check")));
            }
        }
    }

    #[test]
    fn wake_targets_match_worker_eligibility() {
        let notified = |is_screen, screens_only, hold_worker| {
            let waiting = Work::for_worker(screens_only, hold_worker).signal();
            Work::wake_targets(is_screen)
                .iter()
                .any(|w| std::ptr::eq(w.signal(), waiting))
        };
        assert!(notified(true, true, false));
        assert!(notified(true, false, false));
        assert!(notified(true, false, true));
        assert!(!notified(false, true, false), "non-screen push must not wake screens_only workers");
        assert!(notified(false, false, false));
        assert!(notified(false, false, true));
    }

    #[test]
    fn pipeline_banner_modes_and_progress_panel() {
        assert_eq!(BannerMode::parse(None, None), BannerMode::On);
        assert_eq!(BannerMode::parse(Some("on"), None), BannerMode::On);
        assert_eq!(BannerMode::parse(Some("startup"), None), BannerMode::Startup);
        assert_eq!(BannerMode::parse(Some("off"), None), BannerMode::Off);
        assert_eq!(BannerMode::parse(Some("0"), None), BannerMode::Off);
        assert_eq!(BannerMode::parse(Some("on"), Some("1")), BannerMode::Off);
        assert_eq!(BannerMode::parse(Some("startup"), Some("true")), BannerMode::Off);

        let panel = progress_panel(25, 100);
        assert_eq!(panel.columns, 40);
        assert_eq!(panel.rows.len(), 2);
        assert_eq!(panel.rows[0].spans[0].text, "Compiling pipelines");
        assert_eq!(panel.rows[0].spans[1].text, "25 / 100");
        assert_eq!(panel.rows[0].spans[1].column, 32);
        match &panel.rows[1].band {
            crate::overlay::Band::Meter { parts, mark, thick } => {
                assert_eq!(parts.len(), 1);
                assert_eq!(parts[0].0, (u32::from(u16::MAX) / 4) as u16);
                assert_eq!(*mark, None);
                assert_eq!(*thick, 4);
            }
            other => panic!("expected Band::Meter, got {other:?}"),
        }
    }
}
