//! Live crowd and traffic population scaling for build 1.0.2.1.
//!
//! Ported from VODKA (`larp-hle/src/population.rs`, `apps/larp/src/hooks.rs`,
//! `larp-game/src/hooks.rs`, LarpCity #2563, GPL-3.0-or-later).
//!
//! Population density getters in the title return an `f32` multiplier in `xmm0`.
//! Multiplying those return values live scales ambient pedestrian counts,
//! scenario peds, active traffic vehicles, and parked vehicles without waiting
//! for a restart or modifying assets.
//!
//! Environment variables:
//! - `VICTORY_CROWD_DENSITY`: float multiplier (`0.0..=1.5`) or percentage (`0%..=150%`).
//! - `VICTORY_TRAFFIC_DENSITY`: float multiplier (`0.0..=1.5`) or percentage (`0%..=150%`).
//!
//! Live updates (e.g. from `live.toml` or an overlay) call [`set_crowd`] and
//! [`set_traffic`]. The active ped pool cap (`ped_desired_scale`) is always
//! clamped to `<= 1.0` even when crowd density is raised above `1.0`, so pool
//! capacity is never exceeded.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const MAX_DENSITY_SCALE: f32 = 1.5;

/// Full 64-hex BLAKE3 of Xbox Series X build 1.0.2.1 (`game_scarlett_master.exe`).
const BUILD_1_0_2_1_FULL: &str =
    "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const BUILD_1_0_2_1_PREFIX: &str = "b99f876b74d4a77f";

struct HookTargets {
    crowd_cap: &'static AtomicU32,
    crowd: &'static AtomicU32,
    traffic: &'static AtomicU32,
}

struct PopulationState {
    crowd_scale_bits: AtomicU32,
    crowd_cap_scale_bits: AtomicU32,
    traffic_scale_bits: AtomicU32,
    crowd_explicit: AtomicBool,
    traffic_explicit: AtomicBool,
    crowd_hooked: AtomicBool,
    traffic_hooked: AtomicBool,
    targets: OnceLock<HookTargets>,
}

static STATE: PopulationState = PopulationState::new();

fn clamp_scale(scale: Option<f32>) -> f32 {
    match scale {
        Some(v) if v.is_finite() => v.clamp(0.0, MAX_DENSITY_SCALE),
        _ => 1.0,
    }
}

/// Parses a `VICTORY_CROWD_DENSITY` / `VICTORY_TRAFFIC_DENSITY` value:
/// - percentage (`"0%"`, `"50%"`, `"125%"`) -> `0.0..=1.5`
/// - plain multiplier (`"0.0"`, `"0.75"`, `"1.5"`) -> `0.0..=1.5`
/// - `"off"` / `"none"` -> `0.0`, `"default"` / `"auto"` -> `1.0`
pub(crate) fn parse_density(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("none") {
        return Some(0.0);
    }
    if trimmed.eq_ignore_ascii_case("default") || trimmed.eq_ignore_ascii_case("auto") {
        return Some(1.0);
    }
    if let Some(pct) = trimmed.strip_suffix('%') {
        let v: f32 = pct.trim().parse().ok()?;
        if !v.is_finite() || v < 0.0 {
            return None;
        }
        return Some((v / 100.0).clamp(0.0, MAX_DENSITY_SCALE));
    }
    let v: f32 = trimmed.parse().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    Some(v.clamp(0.0, MAX_DENSITY_SCALE))
}

fn matches_build_1_0_2_1(blake3_hex: &str) -> bool {
    let hex = blake3_hex.trim();
    if hex.len() >= BUILD_1_0_2_1_FULL.len() {
        hex.eq_ignore_ascii_case(BUILD_1_0_2_1_FULL)
    } else if hex.len() >= BUILD_1_0_2_1_PREFIX.len() {
        hex[..BUILD_1_0_2_1_PREFIX.len()].eq_ignore_ascii_case(BUILD_1_0_2_1_PREFIX)
    } else {
        false
    }
}

impl PopulationState {
    const fn new() -> Self {
        Self {
            crowd_scale_bits: AtomicU32::new(1.0_f32.to_bits()),
            crowd_cap_scale_bits: AtomicU32::new(1.0_f32.to_bits()),
            traffic_scale_bits: AtomicU32::new(1.0_f32.to_bits()),
            crowd_explicit: AtomicBool::new(false),
            traffic_explicit: AtomicBool::new(false),
            crowd_hooked: AtomicBool::new(false),
            traffic_hooked: AtomicBool::new(false),
            targets: OnceLock::new(),
        }
    }

    fn set_hook_targets(
        &self,
        crowd_cap: &'static AtomicU32,
        crowd: &'static AtomicU32,
        traffic: &'static AtomicU32,
    ) {
        let _ = self.targets.set(HookTargets {
            crowd_cap,
            crowd,
            traffic,
        });
        self.sync_targets();
    }

    fn mark_hooked(&self, crowd: bool, traffic: bool) {
        self.crowd_hooked.store(crowd, Ordering::Release);
        self.traffic_hooked.store(traffic, Ordering::Release);
        self.sync_targets();
    }

    fn sync_targets(&self) {
        if let Some(t) = self.targets.get() {
            t.crowd_cap
                .store(self.effective_crowd_cap().to_bits(), Ordering::Release);
            t.crowd
                .store(self.effective_crowd().to_bits(), Ordering::Release);
            t.traffic
                .store(self.effective_traffic().to_bits(), Ordering::Release);
        }
    }

    fn set_crowd(&self, scale: Option<f32>) {
        let s = clamp_scale(scale);
        let cap = s.min(1.0).to_bits();
        let dens = s.to_bits();
        self.crowd_explicit.store(true, Ordering::Release);
        self.crowd_cap_scale_bits.store(cap, Ordering::Release);
        self.crowd_scale_bits.store(dens, Ordering::Release);
        self.sync_targets();
    }

    fn crowd(&self) -> f32 {
        f32::from_bits(self.crowd_scale_bits.load(Ordering::Acquire))
    }

    fn crowd_cap(&self) -> f32 {
        f32::from_bits(self.crowd_cap_scale_bits.load(Ordering::Acquire))
    }

    fn is_crowd_hooked(&self) -> bool {
        self.crowd_hooked.load(Ordering::Acquire)
    }

    fn effective_crowd(&self) -> f32 {
        if self.is_crowd_hooked() {
            self.crowd()
        } else {
            1.0
        }
    }

    fn effective_crowd_cap(&self) -> f32 {
        if self.is_crowd_hooked() {
            self.crowd_cap()
        } else {
            1.0
        }
    }

    fn set_traffic(&self, scale: Option<f32>) {
        let dens = clamp_scale(scale).to_bits();
        self.traffic_explicit.store(true, Ordering::Release);
        self.traffic_scale_bits.store(dens, Ordering::Release);
        self.sync_targets();
    }

    fn traffic(&self) -> f32 {
        f32::from_bits(self.traffic_scale_bits.load(Ordering::Acquire))
    }

    fn is_traffic_hooked(&self) -> bool {
        self.traffic_hooked.load(Ordering::Acquire)
    }

    fn effective_traffic(&self) -> f32 {
        if self.is_traffic_hooked() {
            self.traffic()
        } else {
            1.0
        }
    }

    fn crowd_status(&self) -> String {
        if self.is_crowd_hooked() {
            String::new()
        } else {
            "Crowd density hooks are unavailable for this build.".to_owned()
        }
    }

    fn traffic_status(&self) -> String {
        if self.is_traffic_hooked() {
            String::new()
        } else {
            "Traffic density hooks are unavailable for this build.".to_owned()
        }
    }
}

/// Registers local hook atomics so naked detours can load scale factors with
/// a single local RIP-relative `vmulss`.
pub fn set_hook_targets(
    crowd_cap: &'static AtomicU32,
    crowd: &'static AtomicU32,
    traffic: &'static AtomicU32,
) {
    STATE.set_hook_targets(crowd_cap, crowd, traffic);
}

/// Marks whether crowd (`ped_desired_scale`, `ped_density`, `ped_scenario_density`)
/// and traffic (`vehicle_density`, `vehicle_parked_density`) hook groups were all
/// placed cleanly for this executable build. Incomplete groups stay locked at `1.0`.
pub fn mark_hooked(crowd: bool, traffic: bool) {
    STATE.mark_hooked(crowd, traffic);
}

/// Sets the live ambient pedestrian & scenario crowd density multiplier (`0.0..=1.5`, `None` -> `1.0`).
/// Desired active-pool cap scale is clamped to `<= 1.0` so pool capacity is never exceeded.
pub fn set_crowd(scale: Option<f32>) {
    STATE.set_crowd(scale);
}

/// Current requested pedestrian crowd density multiplier.
pub fn crowd() -> f32 {
    STATE.crowd()
}

/// Current requested pedestrian desired-cap multiplier (clamped to `<= 1.0`).
pub fn crowd_cap() -> f32 {
    STATE.crowd_cap()
}

/// Sets the live road & parked traffic density multiplier (`0.0..=1.5`, `None` -> `1.0`).
pub fn set_traffic(scale: Option<f32>) {
    STATE.set_traffic(scale);
}

/// Current requested vehicle traffic density multiplier.
pub fn traffic() -> f32 {
    STATE.traffic()
}

/// Status string when crowd hooks are unavailable (empty string when hooked).
pub fn crowd_status() -> String {
    STATE.crowd_status()
}

/// Status string when traffic hooks are unavailable (empty string when hooked).
pub fn traffic_status() -> String {
    STATE.traffic_status()
}

/// Reads `VICTORY_CROWD_DENSITY` and `VICTORY_TRAFFIC_DENSITY` from the
/// environment and applies them unless overridden by a prior explicit call to
/// [`set_crowd`] / [`set_traffic`].
pub fn apply_env() {
    if !STATE.crowd_explicit.load(Ordering::Acquire)
        && let Ok(raw) = std::env::var("VICTORY_CROWD_DENSITY")
    {
        match parse_density(&raw) {
            Some(v) => STATE.set_crowd(Some(v)),
            None => tracing::warn!(
                value = raw,
                "population: ignoring invalid VICTORY_CROWD_DENSITY"
            ),
        }
    }
    if !STATE.traffic_explicit.load(Ordering::Acquire)
        && let Ok(raw) = std::env::var("VICTORY_TRAFFIC_DENSITY")
    {
        match parse_density(&raw) {
            Some(v) => STATE.set_traffic(Some(v)),
            None => tracing::warn!(
                value = raw,
                "population: ignoring invalid VICTORY_TRAFFIC_DENSITY"
            ),
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod hooks {
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use super::{STATE, apply_env, matches_build_1_0_2_1};

    struct HookSpec {
        name: &'static str,
        rva: usize,
        entry: &'static [u8],
        rip_relative: &'static [usize],
        hook: usize,
        slot: &'static AtomicUsize,
    }

    static ORIG_PED_DESIRED_SCALE: AtomicUsize = AtomicUsize::new(0);
    static ORIG_PED_DENSITY: AtomicUsize = AtomicUsize::new(0);
    static ORIG_PED_SCENARIO_DENSITY: AtomicUsize = AtomicUsize::new(0);
    static ORIG_VEHICLE_DENSITY: AtomicUsize = AtomicUsize::new(0);
    static ORIG_VEHICLE_PARKED_DENSITY: AtomicUsize = AtomicUsize::new(0);

    static HOOK_CROWD_CAP: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());
    static HOOK_CROWD: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());
    static HOOK_TRAFFIC: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());

    macro_rules! pop_density_hook {
        ($name:ident, $orig:ident, $scale:ident) => {
            #[unsafe(naked)]
            extern "C" fn $name() {
                core::arch::naked_asm!(
                    "pushfq",
                    "sub rsp, 0x20",
                    "call qword ptr [rip + {orig}]",
                    "vmulss xmm0, xmm0, dword ptr [rip + {scale}]",
                    "add rsp, 0x20",
                    "popfq",
                    "ret",
                    orig = sym $orig,
                    scale = sym $scale,
                )
            }
        };
    }

    pop_density_hook!(ped_desired_scale_hook, ORIG_PED_DESIRED_SCALE, HOOK_CROWD_CAP);
    pop_density_hook!(ped_density_hook, ORIG_PED_DENSITY, HOOK_CROWD);
    pop_density_hook!(ped_scenario_density_hook, ORIG_PED_SCENARIO_DENSITY, HOOK_CROWD);
    pop_density_hook!(vehicle_density_hook, ORIG_VEHICLE_DENSITY, HOOK_TRAFFIC);
    pop_density_hook!(
        vehicle_parked_density_hook,
        ORIG_VEHICLE_PARKED_DENSITY,
        HOOK_TRAFFIC
    );

    // Verified build 1.0.2.1 prologues (VODKA larp-game/src/hooks.rs).
    // `ped_desired_scale`: sub rsp, 48h; vmovaps [rsp+30h], xmm7.
    const PED_DESIRED_SCALE_ENTRY: &[u8] = &[0x48, 0x83, 0xEC, 0x48, 0xC5, 0xF8, 0x29, 0x7C, 0x24, 0x30];
    // Leaf density getters: vmovss xmm0, [rip+disp32].
    const PED_DENSITY_ENTRY: &[u8] = &[0xC5, 0xFA, 0x10, 0x05, 0x78, 0x09, 0xF0, 0x01];
    const PED_SCENARIO_DENSITY_ENTRY: &[u8] = &[0xC5, 0xFA, 0x10, 0x05, 0x3C, 0xB9, 0xCE, 0x06];
    const VEHICLE_DENSITY_ENTRY: &[u8] = &[0xC5, 0xFA, 0x10, 0x05, 0x0C, 0x8A, 0x36, 0x05];
    const VEHICLE_PARKED_DENSITY_ENTRY: &[u8] = &[0xC5, 0xFA, 0x10, 0x05, 0x78, 0x16, 0x55, 0x05];

    fn install_group(
        specs: &[HookSpec],
        mut place: impl FnMut(&HookSpec) -> bool,
    ) -> usize {
        specs.iter().take_while(|spec| place(spec)).count()
    }

    /// Detours the title's 5 population density getters in the mapped image at
    /// `base` (build 1.0.2.1 only) so `VICTORY_CROWD_DENSITY` /
    /// `VICTORY_TRAFFIC_DENSITY` and live [`super::set_crowd`] /
    /// [`super::set_traffic`] adjust ambient spawns live.
    ///
    /// Group-atomic degradation: if any hook in the crowd group (3 hooks) or
    /// traffic group (2 hooks) cannot be placed, that group stays locked at
    /// `1.0` (`* 1.0` identity) without affecting the other group.
    ///
    /// # Safety
    /// `base` is the mapped title image and no title thread runs yet.
    pub unsafe fn install(blake3_hex: &str, base: usize) {
        apply_env();
        if !matches_build_1_0_2_1(blake3_hex) {
            tracing::warn!(
                "hook: none for this build (population): crowd/traffic density sliders stay at 1.0"
            );
            STATE.mark_hooked(false, false);
            return;
        }
        let crowd_specs = [
            HookSpec {
                name: "ped desired scale",
                rva: 0x0004_0580,
                entry: PED_DESIRED_SCALE_ENTRY,
                rip_relative: &[],
                hook: ped_desired_scale_hook as *const () as usize,
                slot: &ORIG_PED_DESIRED_SCALE,
            },
            HookSpec {
                name: "ped density",
                rva: 0x04ED_4F00,
                entry: PED_DENSITY_ENTRY,
                rip_relative: &[4],
                hook: ped_density_hook as *const () as usize,
                slot: &ORIG_PED_DENSITY,
            },
            HookSpec {
                name: "ped scenario density",
                rva: 0x000E_9F40,
                entry: PED_SCENARIO_DENSITY_ENTRY,
                rip_relative: &[4],
                hook: ped_scenario_density_hook as *const () as usize,
                slot: &ORIG_PED_SCENARIO_DENSITY,
            },
        ];
        let traffic_specs = [
            HookSpec {
                name: "vehicle density",
                rva: 0x0513_F300,
                entry: VEHICLE_DENSITY_ENTRY,
                rip_relative: &[4],
                hook: vehicle_density_hook as *const () as usize,
                slot: &ORIG_VEHICLE_DENSITY,
            },
            HookSpec {
                name: "vehicle parked density",
                rva: 0x04F5_66A0,
                entry: VEHICLE_PARKED_DENSITY_ENTRY,
                rip_relative: &[4],
                hook: vehicle_parked_density_hook as *const () as usize,
                slot: &ORIG_VEHICLE_PARKED_DENSITY,
            },
        ];

        // Verify all prologues in each group before modifying code so a
        // mismatch leaves the whole group untouched.
        let group_matches = |specs: &[HookSpec]| -> bool {
            for spec in specs {
                // SAFETY: caller guarantees `base` is the validated build 1.0.2.1 image.
                let found =
                    unsafe { std::slice::from_raw_parts((base + spec.rva) as *const u8, spec.entry.len()) };
                if found != spec.entry {
                    tracing::warn!(
                        "hook: {} at title+{:#x} prologue mismatch; skipping group",
                        spec.name,
                        spec.rva
                    );
                    return false;
                }
            }
            true
        };

        let mut place = |spec: &HookSpec| -> bool {
            // SAFETY: exact verified prologues in mapped image `base` before title execution starts.
            match unsafe {
                victory_loader::detour(
                    base + spec.rva,
                    spec.entry,
                    spec.rip_relative,
                    spec.hook,
                    spec.slot,
                )
            } {
                Ok(()) => {
                    tracing::debug!("hook: {} at title+{:#x}", spec.name, spec.rva);
                    true
                }
                Err(e) => {
                    tracing::warn!("hook: {} at title+{:#x} not placed: {e}", spec.name, spec.rva);
                    false
                }
            }
        };

        let crowd_placed = if group_matches(&crowd_specs) {
            install_group(&crowd_specs, &mut place)
        } else {
            0
        };
        let traffic_placed = if group_matches(&traffic_specs) {
            install_group(&traffic_specs, &mut place)
        } else {
            0
        };

        let crowd_ok = crowd_placed == crowd_specs.len();
        let traffic_ok = traffic_placed == traffic_specs.len();
        if !crowd_ok {
            tracing::warn!(
                "hook: crowd population hooks incomplete ({crowd_placed} of {} placed); crowd_density stays at 1.0",
                crowd_specs.len()
            );
        }
        if !traffic_ok {
            tracing::warn!(
                "hook: traffic population hooks incomplete ({traffic_placed} of {} placed); traffic_density stays at 1.0",
                traffic_specs.len()
            );
        }

        // Bind hook atomics and publish effective scales (locks incomplete groups to 1.0).
        STATE.mark_hooked(crowd_ok, traffic_ok);
        STATE.set_hook_targets(&HOOK_CROWD_CAP, &HOOK_CROWD, &HOOK_TRAFFIC);
        // Ensure any previously-placed hook in a failed group explicitly reads 1.0.
        if !crowd_ok {
            HOOK_CROWD_CAP.store(1.0_f32.to_bits(), Ordering::Release);
            HOOK_CROWD.store(1.0_f32.to_bits(), Ordering::Release);
        }
        if !traffic_ok {
            HOOK_TRAFFIC.store(1.0_f32.to_bits(), Ordering::Release);
        }

        if crowd_ok || traffic_ok {
            tracing::info!(
                crowd_hooked = crowd_ok,
                traffic_hooked = traffic_ok,
                crowd = STATE.effective_crowd(),
                crowd_cap = STATE.effective_crowd_cap(),
                traffic = STATE.effective_traffic(),
                "population: live density hooks installed"
            );
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub use hooks::install;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crowd_and_traffic_scales_clamp_safely() {
        let state = PopulationState::new();
        state.set_crowd(None);
        assert_eq!(state.crowd(), 1.0);
        assert_eq!(state.crowd_cap(), 1.0);
        state.set_crowd(Some(-0.5));
        assert_eq!(state.crowd(), 0.0);
        assert_eq!(state.crowd_cap(), 0.0);
        state.set_crowd(Some(2.5));
        assert_eq!(state.crowd(), 1.5);
        assert_eq!(state.crowd_cap(), 1.0);
        state.set_crowd(Some(f32::NAN));
        assert_eq!(state.crowd(), 1.0);

        state.set_traffic(None);
        assert_eq!(state.traffic(), 1.0);
        state.set_traffic(Some(-1.0));
        assert_eq!(state.traffic(), 0.0);
        state.set_traffic(Some(3.0));
        assert_eq!(state.traffic(), 1.5);
        state.set_traffic(Some(f32::INFINITY));
        assert_eq!(state.traffic(), 1.0);
    }

    #[test]
    fn partial_hook_readiness_locks_failed_group_scales() {
        static TEST_CROWD_CAP: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());
        static TEST_CROWD: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());
        static TEST_TRAFFIC: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());

        let state = PopulationState::new();
        let bits = |a: &AtomicU32| f32::from_bits(a.load(Ordering::Acquire));

        state.set_crowd(Some(0.4));
        state.set_traffic(Some(0.6));
        state.set_hook_targets(&TEST_CROWD_CAP, &TEST_CROWD, &TEST_TRAFFIC);
        assert_eq!(bits(&TEST_CROWD_CAP), 1.0);
        assert_eq!(bits(&TEST_CROWD), 1.0);
        assert_eq!(bits(&TEST_TRAFFIC), 1.0);

        state.mark_hooked(false, true);
        assert_eq!(bits(&TEST_CROWD_CAP), 1.0);
        assert_eq!(bits(&TEST_CROWD), 1.0);
        assert!((bits(&TEST_TRAFFIC) - 0.6).abs() < 1e-6);
        assert!(!state.crowd_status().is_empty());
        assert!(state.traffic_status().is_empty());

        state.mark_hooked(true, true);
        assert!((bits(&TEST_CROWD_CAP) - 0.4).abs() < 1e-6);
        assert!((bits(&TEST_CROWD) - 0.4).abs() < 1e-6);
        assert!((bits(&TEST_TRAFFIC) - 0.6).abs() < 1e-6);
        assert!(state.crowd_status().is_empty());

        // Raising crowd density above 1.0 keeps ped_desired_scale capped at 1.0.
        state.set_crowd(Some(1.4));
        assert!((bits(&TEST_CROWD_CAP) - 1.0).abs() < 1e-6);
        assert!((bits(&TEST_CROWD) - 1.4).abs() < 1e-6);
    }

    #[test]
    fn density_env_parser_accepts_multipliers_and_percentages() {
        assert_eq!(parse_density("0%"), Some(0.0));
        assert_eq!(parse_density(" 50% "), Some(0.5));
        assert_eq!(parse_density("125%"), Some(1.25));
        assert_eq!(parse_density("200%"), Some(1.5));
        assert_eq!(parse_density("0.75"), Some(0.75));
        assert_eq!(parse_density("2.0"), Some(1.5));
        assert_eq!(parse_density("off"), Some(0.0));
        assert_eq!(parse_density("default"), Some(1.0));
        assert_eq!(parse_density("-0.5"), None);
        assert_eq!(parse_density("NaN"), None);
        assert_eq!(parse_density(""), None);
        assert_eq!(parse_density("lots"), None);
    }

    #[test]
    fn build_hash_matcher_handles_full_and_prefix() {
        assert!(matches_build_1_0_2_1(BUILD_1_0_2_1_FULL));
        assert!(matches_build_1_0_2_1(&BUILD_1_0_2_1_FULL.to_uppercase()));
        assert!(matches_build_1_0_2_1(BUILD_1_0_2_1_PREFIX));
        assert!(!matches_build_1_0_2_1("0000000000000000"));
        assert!(!matches_build_1_0_2_1("b99f876b"));
    }
}
