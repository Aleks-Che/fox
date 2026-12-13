//! Ported from VODKA / LarpCity (`crates/larp-game/src/hooks.rs`, GPL-3.0-or-later).
//!
//! Build-gated hook tables for the retail executable (Xbox Series master 1.0.2.1,
//! BLAKE3 `b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93`):
//! exact RVAs, displaced entry instructions, RIP-relative displacement offsets,
//! and verified patch/call-site byte patterns.

/// A title function to detour.
#[derive(Debug, Clone, Copy)]
pub struct Function {
    /// Its offset in the image.
    pub rva: usize,
    /// Its first whole instructions, five bytes or more: what the detour's
    /// jump displaces. None is a relative branch or a branch's target.
    pub entry: &'static [u8],
    /// Offsets in `entry` of the 32-bit displacements of RIP-relative
    /// operands.
    pub rip_relative: &'static [usize],
}

/// A load or branch in title code rewritten in place: its expected bytes and
/// what they become (the same length).
#[derive(Debug, Clone, Copy)]
pub struct Load {
    pub rva: usize,
    pub old: &'static [u8],
    pub new: &'static [u8],
}

/// A direct 5-byte `call rel32` (`E8 xx xx xx xx`) in title code.
#[derive(Debug, Clone, Copy)]
pub struct CallSite {
    pub rva: usize,
    pub bytes: [u8; 5],
}

/// The title's settings manager, through which live graphics settings
/// (`crate::settings`) reach it at every apply of the `0x6F8` settings block.
#[derive(Debug, Clone, Copy)]
pub struct SettingsManager {
    /// `frame_settings_mgr_apply(manager, settings, flag)`: copies a settings
    /// block (`0x6F8` bytes) over the manager's current one and applies it.
    pub apply: Function,
    /// `frame_settings_mgr_update(manager)`, the manager's `vt+0x18`.
    pub update: Function,
    /// `frame_settings_mgr_needs_update(manager) -> bool`, the manager's `vt+0x20`.
    pub needs_update: Function,
    /// Offsets in the manager: current block, pending flag, restart-pending flag.
    pub current_at: usize,
    pub pending_flag_at: usize,
    pub restart_flag_at: usize,
    /// Vtable slot of `frame_settings_mgr_set(manager, settings) -> bool`.
    pub set_slot: usize,
}

/// Dynamic weather progression and seasonal schedule fixes.
/// Ported from `sov87/larp-weather-fix` & LarpCity PR #3715 (maxdoorman, GPL-3.0-or-later).
#[derive(Debug, Clone, Copy)]
pub struct Weather {
    pub overtime_persist_patch: Load,
    pub clear_weather_persist: Function,
    pub reset_weather_overrides: Function,
    pub find_weather_in_season: Function,
    pub handoff_to_dynamic: Function,
    pub eval_offset_hours: Function,
    pub get_prev_day_pattern: Function,
    pub update_dynamic: Function,
    pub update_overtime: Function,
    pub weather_clock_save: Function,
    pub weather_clock_load: Function,
    pub calls: WeatherCalls,
    pub globals: WeatherGlobals,
    /// Opaque progression condition hashes -> minimum `(cycle_idx, season_idx)`, checked highest first.
    pub story_stages: [(u32, u32, u32); 5],
}

/// Title functions called by the weather fix, by offset in the image.
#[derive(Debug, Clone, Copy)]
pub struct WeatherCalls {
    pub lock_mutex: usize,
    pub unlock_mutex: usize,
    pub condition_is_active: usize,
    pub get_ms_per_game_min: usize,
    pub eval_dynamic_at_date: usize,
    pub set_weather_cycle_season: usize,
    pub clear_forced_weather: usize,
    pub start_overtime_weather: usize,
    pub find_segment_end_time: usize,
    pub find_segment_start_time: usize,
    pub get_time_scale_for_tod: usize,
    pub frac_day_to_hms: usize,
    pub diff_seconds: usize,
    pub add_seconds: usize,
    pub add_days: usize,
    pub epoch_seconds: usize,
    pub days_since_year: usize,
}

/// Title globals read or updated by the weather fix, by offset in the image.
#[derive(Debug, Clone, Copy)]
pub struct WeatherGlobals {
    pub story_cond_slots: usize,
    pub story_cond_table_ptr: usize,
    pub script_mutex: usize,
    pub atmos_preset_mgr_ptr: usize,
    pub on_mission_flag: usize,
    pub clock_paused_flag: usize,
    pub clock: usize,
    pub frame_dt: usize,
    pub clock_time_scale: usize,
    pub day_offset: usize,
    pub time_offset: usize,
    pub over_type_idx: usize,
    pub over_dur_ms: usize,
    pub over_rem_ms: usize,
    pub release_dur: usize,
    pub persist_after_over: usize,
    pub release_pending: usize,
    pub hold_until_epoch_sec: usize,
    pub force_type_idx: usize,
    pub freeze_weather: usize,
    pub script_trans_prev: usize,
    pub script_trans_next: usize,
    pub override_type_idx: usize,
    pub transition_frac: usize,
    pub day_patterns_ptr: usize,
    pub day_patterns_count: usize,
    pub weather_sets_ptr: usize,
    pub weather_set_count: usize,
    pub active_cycle_idx: usize,
    pub active_season_idx: usize,
}

/// Population density getter functions in the title executable, scaled on return
/// to adjust ambient pedestrian crowds and road/parked traffic live.
#[derive(Debug, Clone, Copy)]
pub struct Population {
    /// `CPedPopulation` desired active ped count fraction (`0..=1.0` returned in `xmm0`).
    pub ped_desired_scale: Function,
    /// `CPedPopulation` ambient/zone ped density multiplier (leaf returning `f32` in `xmm0`).
    pub ped_density: Function,
    /// `CPedPopulation` scenario cluster ped density multiplier (leaf returning `f32` in `xmm0`).
    pub ped_scenario_density: Function,
    /// `CVehiclePopulation` road vehicle density multiplier (leaf returning `f32` in `xmm0`).
    pub vehicle_density: Function,
    /// `CVehiclePopulation` parked/ambient vehicle density multiplier (leaf returning `f32` in `xmm0`).
    pub vehicle_parked_density: Function,
}

/// The rain collision volume's height range, snapshotted at `prepare` and read
/// through the two redirected call sites so height-map builds never see the next
/// tick's range (fixes 1-frame ground-fog jumps in rain).
#[derive(Debug, Clone, Copy)]
pub struct RainRange {
    /// `pass_rain_collision_render_prepare_q(phase) -> byte`.
    pub prepare: Function,
    /// The two `pass_rain_collision_phase_get()` calls in `pass_weathering_heightmap_build`.
    pub reads: [CallSite; 2],
    /// Offset of `(top, bottom)` `f32` pair inside the phase object (`+0xF50`).
    pub range_at: usize,
}

/// Alias matching upstream `RainHeightRange` naming.
pub type RainHeightRange = RainRange;

/// The darker vignette when aiming or moving fast (`aim_vignette`).
///
/// From Darner's `vi_patch` (GPL-3.0, TrustNo1) / ZiZc3's VI-Patch via VODKA:
/// both `SPOTMETER_aiming` and `SPOTMETER_fast` blocks are guarded by a short
/// `jne rel8` (`0x75 xx`); replacing `0x75` with `0xEB` (`jmp rel8`) skips them.
#[derive(Debug, Clone, Copy)]
pub struct Spotmeter {
    /// Offsets in the image of the two blocks' guards, with their bytes, each ending
    /// in the `jne rel8` (`75 xx`) that skips its block when not taken.
    pub guards: [(usize, &'static [u8]); 2],
}

impl Spotmeter {
    /// Offsets in the image of the two guards' `jne rel8`.
    pub const fn jumps(&self) -> [usize; 2] {
        let [(aim, a), (fast, f)] = self.guards;
        [aim + a.len() - 2, fast + f.len() - 2]
    }
}

/// Alias matching upstream `AimVignette` naming.
pub type AimVignette = Spotmeter;

/// The title's pick of its upscaler (including Series S TAAU fallback when
/// host upscaling is off so Xbox FSR4 ACO's 1080p tables do not divide by zero).
#[derive(Debug, Clone, Copy)]
pub struct UpscalerPickMode {
    /// `frame_upscaler_pick_mode() -> u32`: 7 (FSR) on Series S with caps `0x40`,
    /// else 6 (title TAAU).
    pub pick: Function,
    /// Offset in the image of `g_frame_upscaler_caps`.
    pub caps: usize,
    /// `frame_upscaler_fsr_render_size(fsr, *width, *height, output_w, output_h)`.
    pub render_size: Function,
    /// `frame_reset_cb_output_render_size()`.
    pub reset_sizes: Function,
    /// Offset in the image of `g_frame_reset_request`.
    pub reset_request: usize,
}

/// Alias matching upstream `UpscalerMode` naming.
pub type UpscalerMode = UpscalerPickMode;

/// The title's first-person view camera selector hook.
#[derive(Debug, Clone, Copy)]
pub struct FirstPerson {
    pub select: Function,
    pub view_state: usize,
    pub view_mode_at: usize,
}

/// The title's audio mixer tick unlocks on its normal exit, not on its
/// early return when there is no output device: the render thread then
/// waits on that lock forever (#930 / #211).
///
/// Upstream attribution: LarpCity / Vodka (GPL-3.0-or-later).
/// [`SpatialAudioInit`] diagnoses COM spatial-audio init failures and
/// recovers via stereo retry or active physical endpoint fallback;
/// `AudioMixUnlock` remains the last-resort deadlock guard if zero
/// endpoints on the system support spatial audio.
#[derive(Debug, Clone, Copy)]
pub struct AudioMixUnlock {
    /// Offset in the image of the early return's `je rel32` (after the
    /// lock and `cmp dword [rdi+52Ch], 0`), with its bytes.
    pub rva: usize,
    pub bytes: [u8; 6],
    /// Offset in the image of the function's unlocking exit (`mov rcx,
    /// rdi`, the epilogue, `vzeroupper` and a jump to the unlock; `rdi`
    /// holds the manager from before the lock on), with all its bytes. The
    /// early return's epilogue is the same but for the unlock, so the frame
    /// is as the exit expects it.
    pub tail: usize,
    pub tail_bytes: [u8; 30],
    /// `aud_engine_set_no_output_q(engine, on)`: `on` (dl) 1 when the
    /// title gives up on an output, 0 when it has one again; hooked to say
    /// so, every register kept.
    pub no_output: Function,
}

impl AudioMixUnlock {
    /// The `je rel32` that goes to [`Self::tail`] in place of
    /// [`Self::bytes`]; `None` if the distance does not fit.
    pub fn patched(&self) -> Option<[u8; 6]> {
        let rel = i32::try_from(self.tail as i64 - (self.rva as i64 + 6)).ok()?;
        let mut code = [0x0F, 0x84, 0, 0, 0, 0];
        code[2..].copy_from_slice(&rel.to_le_bytes());
        Some(code)
    }
}

/// The title's spatial audio endpoint initializer (`title+0x1E7_F580` on
/// 1.0.2.1), called from `aud_engine_init_devices_q` (`title+0x43A_EA20`)
/// with the selected `IMMDevice*` (#3179 / #3794).
///
/// Upstream attribution: LarpCity (GPL-3.0-or-later).
/// When `*force_stereo` (`title+0x9AE_A534`, `u8`) is non-zero, the
/// initializer forces stereo format selection. Detoured in HLE to diagnose
/// COM failures and fall back to a working spatial endpoint while
/// [`AudioMixUnlock`] remains the last-resort deadlock guard if no endpoint
/// supports spatial audio.
#[derive(Debug, Clone, Copy)]
pub struct SpatialAudioInit {
    /// `aud_spatial_init_q(this, device, headphones, device_changed, config) -> u32`
    /// (`rcx`, `rdx`, `r8d`, `r9d`, `[rsp+0x28]`; returns 1 on success, 0 on failure).
    pub init: Function,
    /// Offset in the image of the title's `u8` force-stereo flag.
    pub force_stereo_rva: usize,
}

/// The checked turn-rate clamp removal patch for Series master 1.0.2.1.
/// Removes the ~330 deg/s inter-frame camera turn clamp (`ja +0x326` -> 6x NOP)
/// so fast mouse turns produce accurate motion vectors for TAA/DLSS/FSR/FG.
/// From SAS CNF LARP LAUNCHER 1.4.2 (SASKOMANDO, GPL-3.0, via LarpCity #3362).
pub const TURN_LIMIT_1_0_2_1: Load = Load {
    rva: 0x87_52D4,
    old: &[0x0F, 0x87, 0x26, 0x03, 0x00, 0x00],
    new: &[0x90; 6],
};

/// The hooks of one build.
#[derive(Debug, Clone, Copy)]
pub struct Hooks {
    /// BLAKE3 of the original executable, hex.
    pub blake3: &'static str,
    pub settings: Option<SettingsManager>,
    pub weather: Option<Weather>,
    pub population: Option<Population>,
    pub rain_range: Option<RainRange>,
    pub spotmeter: Option<Spotmeter>,
    pub upscaler_pick_mode: Option<UpscalerPickMode>,
    pub turn_limit: Option<Load>,
    pub first_person: Option<FirstPerson>,
    pub audio_mix_unlock: Option<AudioMixUnlock>,
    pub spatial_audio_init: Option<SpatialAudioInit>,
}

const HOOKS: &[Hooks] = &[Hooks {
    blake3: "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
    settings: Some(SettingsManager {
        apply: Function {
            rva: 0x1D7_0C40,
            // push r15, r14, r13, r12, rsi, rdi, rbp, rbx.
            entry: &[
                0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
            ],
            rip_relative: &[],
        },
        // push rsi; sub rsp, 20h.
        update: Function {
            rva: 0xCA_B420,
            entry: &[0x56, 0x48, 0x83, 0xEC, 0x20],
            rip_relative: &[],
        },
        // mov edx, [rcx+840h]; mov al, 1.
        needs_update: Function {
            rva: 0x4F_6C90,
            entry: &[0x8B, 0x91, 0x40, 0x08, 0x00, 0x00, 0xB0, 0x01],
            rip_relative: &[],
        },
        current_at: 0x848,
        pending_flag_at: 0x2488,
        restart_flag_at: 0x248B,
        set_slot: 0x40,
    }),
    weather: Some(Weather {
        // `mov r8b, 1` -> `mov r8b, bl` inside SET_WEATHER_TYPE (honors bPersist=0 on overtime transitions).
        overtime_persist_patch: Load {
            rva: 0x3E9_5141,
            old: &[0x41, 0xB0, 0x01],
            new: &[0x41, 0x88, 0xD8],
        },
        // mov ecx, [rip + 0x06C8DCB6] (m_forceTypeIndex).
        clear_weather_persist: Function {
            rva: 0x3EB_8510,
            entry: &[0x8B, 0x0D, 0xB6, 0xDC, 0xC8, 0x06],
            rip_relative: &[2],
        },
        // push rsi; sub rsp, 20h.
        reset_weather_overrides: Function {
            rva: 0x3E8_FC40,
            entry: &[0x56, 0x48, 0x83, 0xEC, 0x20],
            rip_relative: &[],
        },
        // push r15, r14, r13.
        find_weather_in_season: Function {
            rva: 0x237_0A60,
            entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
            rip_relative: &[],
        },
        // push rsi, rdi, rbx; sub rsp, 40h.
        handoff_to_dynamic: Function {
            rva: 0x237_0C10,
            entry: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x40],
            rip_relative: &[],
        },
        // sub rsp, 38h; mov r8, rdx.
        eval_offset_hours: Function {
            rva: 0x237_0E40,
            entry: &[0x48, 0x83, 0xEC, 0x38, 0x49, 0x89, 0xD0],
            rip_relative: &[],
        },
        // mov edx, [rcx]; mov rax, [rip + 0x087D562F] (m_weatherSetsPtr).
        get_prev_day_pattern: Function {
            rva: 0x237_0F00,
            entry: &[0x8B, 0x11, 0x48, 0x8B, 0x05, 0x2F, 0x56, 0x7D, 0x08],
            rip_relative: &[5],
        },
        // push rsi; sub rsp, 50h.
        update_dynamic: Function {
            rva: 0x237_0F50,
            entry: &[0x56, 0x48, 0x83, 0xEC, 0x50],
            rip_relative: &[],
        },
        // push r14, rsi, rdi, rbx.
        update_overtime: Function {
            rva: 0x237_1B40,
            entry: &[0x41, 0x56, 0x56, 0x57, 0x53],
            rip_relative: &[],
        },
        // push rsi, rdi; sub rsp, 28h.
        weather_clock_save: Function {
            rva: 0x288_0CB0,
            entry: &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x28],
            rip_relative: &[],
        },
        // push rsi; sub rsp, 20h.
        weather_clock_load: Function {
            rva: 0x288_0D50,
            entry: &[0x56, 0x48, 0x83, 0xEC, 0x20],
            rip_relative: &[],
        },
        calls: WeatherCalls {
            lock_mutex: 0x000_4B40,
            unlock_mutex: 0x4D9_DAB0,
            condition_is_active: 0x00F_CE80,
            get_ms_per_game_min: 0x036_39B0,
            eval_dynamic_at_date: 0x158_12E0,
            set_weather_cycle_season: 0x237_0890,
            clear_forced_weather: 0x237_0E70,
            start_overtime_weather: 0x237_0EB0,
            find_segment_end_time: 0x237_1ED0,
            find_segment_start_time: 0x237_1F30,
            get_time_scale_for_tod: 0x434_5340,
            frac_day_to_hms: 0x4EB_B950,
            diff_seconds: 0x51A_CF50,
            add_seconds: 0x51A_CFB0,
            add_days: 0x51A_D0A0,
            epoch_seconds: 0x535_1DC0,
            days_since_year: 0x535_1DF0,
        },
        globals: WeatherGlobals {
            story_cond_slots: 0x9DF_7A28,
            story_cond_table_ptr: 0x9DF_7A30,
            script_mutex: 0xAAD_44E0,
            atmos_preset_mgr_ptr: 0x856_E340,
            on_mission_flag: 0x9E4_0E38,
            clock_paused_flag: 0x7F0_28B3,
            clock: 0xAB5_CDC0,
            frame_dt: 0xABB_EF4C,
            clock_time_scale: 0xAB4_9E78,
            day_offset: 0xAB4_6140,
            time_offset: 0xAB4_6144,
            over_type_idx: 0xAB4_61B0,
            over_dur_ms: 0xAB4_61B4,
            over_rem_ms: 0xAB4_61B8,
            release_dur: 0xAB4_61C0,
            persist_after_over: 0xAB4_61C5,
            release_pending: 0xAB4_61C6,
            hold_until_epoch_sec: 0xAB4_61C8,
            force_type_idx: 0xAB4_61CC,
            freeze_weather: 0xAB4_61D0,
            script_trans_prev: 0xAB4_61E8,
            script_trans_next: 0xAB4_61EC,
            override_type_idx: 0xAB4_6418,
            transition_frac: 0xAB4_651C,
            day_patterns_ptr: 0xAB4_6528,
            day_patterns_count: 0xAB4_6530,
            weather_sets_ptr: 0xAB4_6538,
            weather_set_count: 0xAB4_6540,
            active_cycle_idx: 0xAB4_6548,
            active_season_idx: 0xAB4_654C,
        },
        story_stages: [
            (0x9817_5B29, 3, 0),
            (0x47B0_3A5C, 2, 0),
            (0x35C1_167E, 1, 1),
            (0x63F7_F2EB, 1, 0),
            (0x0161_2DBB, 0, 1),
        ],
    }),
    population: Some(Population {
        // sub rsp, 48h; vmovaps [rsp+30h], xmm7.
        ped_desired_scale: Function {
            rva: 0x4_0580,
            entry: &[0x48, 0x83, 0xEC, 0x48, 0xC5, 0xF8, 0x29, 0x7C, 0x24, 0x30],
            rip_relative: &[],
        },
        // vmovss xmm0, [rip+disp32] (leaf returning density multiplier in xmm0).
        ped_density: Function {
            rva: 0x4ED_4F00,
            entry: &[0xC5, 0xFA, 0x10, 0x05, 0x78, 0x09, 0xF0, 0x01],
            rip_relative: &[4],
        },
        // vmovss xmm0, [rip+disp32] (leaf returning scenario density multiplier in xmm0).
        ped_scenario_density: Function {
            rva: 0xE_9F40,
            entry: &[0xC5, 0xFA, 0x10, 0x05, 0x3C, 0xB9, 0xCE, 0x06],
            rip_relative: &[4],
        },
        // vmovss xmm0, [rip+disp32] (leaf returning road vehicle density multiplier in xmm0).
        vehicle_density: Function {
            rva: 0x513_F300,
            entry: &[0xC5, 0xFA, 0x10, 0x05, 0x0C, 0x8A, 0x36, 0x05],
            rip_relative: &[4],
        },
        // vmovss xmm0, [rip+disp32] (leaf returning parked vehicle density multiplier in xmm0).
        vehicle_parked_density: Function {
            rva: 0x4F5_66A0,
            entry: &[0xC5, 0xFA, 0x10, 0x05, 0x78, 0x16, 0x55, 0x05],
            rip_relative: &[4],
        },
    }),
    rain_range: Some(RainRange {
        // push rsi, rdi; sub rsp, 38h.
        prepare: Function {
            rva: 0x200_E050,
            entry: &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x38],
            rip_relative: &[],
        },
        reads: [
            CallSite {
                rva: 0x359_DEFD,
                bytes: [0xE8, 0x2E, 0xB5, 0xC0, 0xFD],
            },
            CallSite {
                rva: 0x359_DF10,
                bytes: [0xE8, 0x1B, 0xB5, 0xC0, 0xFD],
            },
        ],
        range_at: 0xF50,
    }),
    spotmeter: Some(Spotmeter {
        guards: [
            // cmp byte [rip+7700FF6h], 1; jne +27h: SPOTMETER_aiming's block.
            (
                0x49_6aaf,
                &[0x80, 0x3d, 0xf6, 0x0f, 0x70, 0x07, 0x01, 0x75, 0x27],
            ),
            // test al, 40h; sete cl; or cl, bl; test cl, 1; jne +43h: SPOTMETER_fast's block.
            (
                0x49_6b47,
                &[
                    0xa8, 0x40, 0x0f, 0x94, 0xc1, 0x08, 0xd9, 0xf6, 0xc1, 0x01, 0x75, 0x43,
                ],
            ),
        ],
    }),
    upscaler_pick_mode: Some(UpscalerPickMode {
        pick: Function {
            rva: 0x7E_93F0,
            // sub rsp, 28h; cmp byte ptr [rip + 0x073AF06D], 0
            entry: &[
                0x48, 0x83, 0xEC, 0x28, 0x80, 0x3D, 0x6D, 0xF0, 0x3A, 0x07, 0x00,
            ],
            rip_relative: &[6],
        },
        caps: 0x7B9_846C,
        render_size: Function {
            rva: 0x28E_F680,
            // push r14, rsi, rdi, rbx.
            entry: &[0x41, 0x56, 0x56, 0x57, 0x53],
            rip_relative: &[],
        },
        reset_sizes: Function {
            rva: 0x261_92A0,
            // push rsi; sub rsp, 0x210.
            entry: &[0x56, 0x48, 0x81, 0xEC, 0x10, 0x02, 0x00, 0x00],
            rip_relative: &[],
        },
        reset_request: 0x75D_E420,
    }),
    turn_limit: Some(TURN_LIMIT_1_0_2_1),
    first_person: Some(FirstPerson {
        // push r15, r14, rsi, rdi, rbx.
        select: Function {
            rva: 0x83_17A0,
            entry: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53],
            rip_relative: &[],
        },
        view_state: 0x507_3C20,
        view_mode_at: 0x98,
    }),
    audio_mix_unlock: Some(AudioMixUnlock {
        // je title+0x526_7CFB (the epilogue and ret that skip the unlock).
        rva: 0x526_7747,
        bytes: [0x0F, 0x84, 0xAE, 0x05, 0x00, 0x00],
        // mov rcx, rdi; add rsp, 468h; pop rbx, rbp, rdi, rsi, r12, r13,
        // r14, r15; vzeroupper; jmp title+0x4D9_DAB0 (the unlock).
        tail: 0x526_7C7F,
        tail_bytes: [
            0x48, 0x89, 0xF9, 0x48, 0x81, 0xC4, 0x68, 0x04, 0x00, 0x00, 0x5B, 0x5D, 0x5F, 0x5E,
            0x41, 0x5C, 0x41, 0x5D, 0x41, 0x5E, 0x41, 0x5F, 0xC5, 0xF8, 0x77, 0xE9, 0x13, 0x5E,
            0xB3, 0xFF,
        ],
        // push rsi, rdi, rbx; sub rsp, 20h.
        no_output: Function {
            rva: 0x5A6_5430,
            entry: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20],
            rip_relative: &[],
        },
    }),
    spatial_audio_init: Some(SpatialAudioInit {
        // push rbp; push r15; push r14; push r13; push r12; push rsi; push rdi; push rbx.
        init: Function {
            rva: 0x1E7_F580,
            entry: &[
                0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x53,
            ],
            rip_relative: &[],
        },
        force_stereo_rva: 0x9AE_A534,
    }),
}];

/// The hooks of the build with this BLAKE3 hash, if we have any for it.
pub fn hooks(blake3_hex: &str) -> Option<&'static Hooks> {
    HOOKS
        .iter()
        .find(|h| h.blake3.eq_ignore_ascii_case(blake3_hex))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RETAIL: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

    fn retail() -> &'static Hooks {
        hooks(RETAIL).expect("retail 1.0.2.1 hook table")
    }

    #[test]
    fn weather_hook_table_is_consistent() {
        let w = retail().weather.expect("the build's weather entry");

        let p = w.overtime_persist_patch;
        assert_eq!(p.old, &[0x41, 0xB0, 0x01]);
        assert_eq!(p.new, &[0x41, 0x88, 0xD8]);
        assert_eq!(p.old.len(), p.new.len());
        assert_eq!(p.old[0], p.new[0]);
        assert!(p.rva != 0);

        let disp =
            i32::from_le_bytes(w.clear_weather_persist.entry[2..6].try_into().unwrap()) as isize;
        let target = (w.clear_weather_persist.rva + 6).wrapping_add_signed(disp);
        assert_eq!(target, w.globals.force_type_idx);

        let disp =
            i32::from_le_bytes(w.get_prev_day_pattern.entry[5..9].try_into().unwrap()) as isize;
        let target = (w.get_prev_day_pattern.rva + 9).wrapping_add_signed(disp);
        assert_eq!(target, w.globals.weather_sets_ptr);

        let sites = [
            ("clear_weather_persist", w.clear_weather_persist),
            ("reset_weather_overrides", w.reset_weather_overrides),
            ("find_weather_in_season", w.find_weather_in_season),
            ("handoff_to_dynamic", w.handoff_to_dynamic),
            ("eval_offset_hours", w.eval_offset_hours),
            ("get_prev_day_pattern", w.get_prev_day_pattern),
            ("update_dynamic", w.update_dynamic),
            ("update_overtime", w.update_overtime),
            ("weather_clock_save", w.weather_clock_save),
            ("weather_clock_load", w.weather_clock_load),
        ];
        let mut rvas = vec![p.rva];
        for (name, f) in sites {
            assert!(f.entry.len() >= 5, "{name}: entry shorter than 5 bytes");
            assert!(f.rva != 0, "{name}: no offset");
            for &off in f.rip_relative {
                assert!(
                    off + 4 <= f.entry.len(),
                    "{name}: RIP-relative read at {off} past entry"
                );
            }
            rvas.push(f.rva);
        }
        let named = rvas.len();
        rvas.sort_unstable();
        rvas.dedup();
        assert_eq!(rvas.len(), named, "two hook sites share one offset");
        assert_eq!(named, 11, "the table names eleven sites");
    }

    #[test]
    fn the_spotmeter_guards_end_in_a_short_jne() {
        let p = retail().spotmeter.expect("the build's spotmeter entry");
        assert_eq!(p.jumps(), [0x49_6ab6, 0x49_6b51]);
        for ((rva, bytes), jump) in p.guards.into_iter().zip(p.jumps()) {
            assert_eq!(bytes[bytes.len() - 2], 0x75, "a jne rel8");
            assert!(bytes[bytes.len() - 1] < 0x80, "a jump forward, over the block");
            assert_eq!(rva + bytes.len() - 2, jump);
        }
    }

    #[test]
    fn the_turn_limit_is_a_ja_made_nops_of_its_length() {
        for h in HOOKS {
            let Some(l) = h.turn_limit else { continue };
            assert_eq!(l.old.len(), l.new.len());
            assert_eq!(l.old[..2], [0x0F, 0x87], "a ja rel32");
            assert!(l.new.iter().all(|&b| b == 0x90));
        }
        let l = retail().turn_limit.expect("1.0.2.1 turn_limit entry");
        assert_eq!(l.rva, 0x87_52D4);
        assert_eq!(l.old, [0x0F, 0x87, 0x26, 0x03, 0x00, 0x00]);
    }

    #[test]
    fn settings_population_rain_and_upscaler_tables_are_consistent() {
        let h = retail();

        let s = h.settings.expect("settings manager");
        for f in [s.apply, s.update, s.needs_update] {
            assert!(f.rva != 0 && f.entry.len() >= 5);
        }
        assert_eq!(s.current_at, 0x848);
        assert_eq!(s.pending_flag_at, 0x2488);
        assert_eq!(s.restart_flag_at, 0x248B);
        assert_eq!(s.set_slot, 0x40);

        let pop = h.population.expect("population hooks");
        for (name, f) in [
            ("ped_desired_scale", pop.ped_desired_scale),
            ("ped_density", pop.ped_density),
            ("ped_scenario_density", pop.ped_scenario_density),
            ("vehicle_density", pop.vehicle_density),
            ("vehicle_parked_density", pop.vehicle_parked_density),
        ] {
            assert!(f.rva != 0 && f.entry.len() >= 5, "{name}");
            for &off in f.rip_relative {
                assert!(off + 4 <= f.entry.len(), "{name}: rip_relative out of range");
            }
        }

        let rain = h.rain_range.expect("rain range hooks");
        assert!(rain.prepare.rva != 0 && rain.prepare.entry.len() >= 5);
        // Both call sites call the same `pass_rain_collision_phase_get()` target.
        let targets: Vec<usize> = rain
            .reads
            .iter()
            .map(|c| {
                assert_eq!(c.bytes[0], 0xE8);
                let rel = i32::from_le_bytes(c.bytes[1..5].try_into().unwrap()) as isize;
                (c.rva + 5).wrapping_add_signed(rel)
            })
            .collect();
        assert_eq!(targets[0], targets[1]);
        assert_eq!(rain.range_at, 0xF50);

        let up = h.upscaler_pick_mode.expect("upscaler pick mode");
        assert_eq!(up.pick.rva, 0x7E_93F0);
        assert_eq!(up.pick.rip_relative, &[6]);
        let disp = i32::from_le_bytes(up.pick.entry[6..10].try_into().unwrap()) as isize;
        // `cmp byte ptr [rip+disp32], imm8` is 7 bytes starting at +4, so RIP after it is rva + 11.
        let guard_rva = (up.pick.rva + 11).wrapping_add_signed(disp);
        assert_eq!(guard_rva, 0x7B9_8468);
        assert_eq!(up.caps, 0x7B9_846C);
    }

    #[test]
    fn the_audio_mix_early_return_goes_to_the_unlocking_exit() {
        for h in HOOKS {
            let Some(p) = h.audio_mix_unlock else {
                continue;
            };
            let next = p.rva as i64 + 6;
            let old = i32::from_le_bytes(p.bytes[2..].try_into().unwrap()) as i64;
            assert_eq!(p.bytes[..2], [0x0F, 0x84], "a je rel32");
            assert!(
                next + old > p.tail as i64,
                "the plain epilogue follows the unlocking exit"
            );
            let new = p.patched().expect("in reach");
            assert_eq!(new[..2], [0x0F, 0x84]);
            let rel = i32::from_le_bytes(new[2..].try_into().unwrap()) as i64;
            assert_eq!(next + rel, p.tail as i64);
        }
        let p = retail()
            .audio_mix_unlock
            .expect("1.0.2.1 audio_mix_unlock entry");
        assert_eq!(p.patched(), Some([0x0F, 0x84, 0x32, 0x05, 0x00, 0x00]));
    }

    #[test]
    fn spatial_audio_init_prologue_meets_detour_invariants() {
        for h in HOOKS {
            let Some(s) = h.spatial_audio_init else {
                continue;
            };
            assert!(
                (5..=19).contains(&s.init.entry.len()),
                "detour prologue length must be in 5..=19, got {}",
                s.init.entry.len()
            );
            assert!(
                s.init.rip_relative.is_empty(),
                "spatial_audio_init prologue must have no RIP-relative operands"
            );
            assert_ne!(s.force_stereo_rva, 0, "force_stereo_rva must be non-zero");
        }
        let s = retail()
            .spatial_audio_init
            .expect("1.0.2.1 spatial_audio_init entry");
        assert_eq!(s.init.rva, 0x1E7_F580);
        assert_eq!(
            s.init.entry,
            &[0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x53]
        );
        assert_eq!(s.force_stereo_rva, 0x9AE_A534);
    }

    #[test]
    fn unknown_build_returns_none() {
        assert!(hooks("00000000000000000000000000000000").is_none());
    }
}
