//! Native Windows GUI for `victory-launcher.exe`.

#![cfg(windows)]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, COLOR_BTNFACE, COLOR_WINDOW, CreateFontW, DEFAULT_CHARSET, DeleteObject,
    FW_BOLD, FW_NORMAL, GetDC, GetDeviceCaps, GetSysColorBrush, HFONT, InvalidateRect, LOGPIXELSY,
    OUT_DEFAULT_PRECIS, ReleaseDC, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    ICC_STANDARD_CLASSES, ICC_TAB_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, NMHDR,
    TCIF_TEXT, TCITEMW, TCM_GETCURSEL, TCM_INSERTITEMW, TCM_SETCURSEL, TCN_SELCHANGE,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_GROUPBOX,
    BS_PUSHBUTTON, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBN_SELCHANGE, CBS_DROPDOWNLIST,
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DispatchMessageW, EN_CHANGE,
    ES_AUTOHSCROLL, ES_NUMBER, GWL_USERDATA, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, HWND_BOTTOM, IDC_ARROW, IDNO, IDYES,
    IsDialogMessageW, LoadCursorW, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION,
    MB_ICONWARNING, MB_OK, MB_YESNO, MB_YESNOCANCEL, MSG, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW, SW_SHOWNORMAL,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SendMessageW, SetWindowLongPtrW, SetWindowPos,
    SetWindowTextW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE,
    WM_COMMAND, WM_CTLCOLORSTATIC, WM_DESTROY, WM_NOTIFY, WM_SETFONT, WNDCLASSEXW, WS_CAPTION,
    WS_CHILD, WS_CLIPSIBLINGS, WS_EX_CLIENTEDGE, WS_EX_CONTROLPARENT, WS_GROUP, WS_MINIMIZEBOX,
    WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

const SS_LEFT: u32 = 0;
const WM_GAME_CRASH: u32 = WM_APP + 1;
const WM_GAME_EXIT: u32 = WM_APP + 2;

use crate::config::{
    ADS_SENS_PRESETS, AMBIENT_AIR_PRESETS, AMBIENT_PRESETS, AUDIO_BUFFER_MS_PRESETS,
    CARD_WINDOWS_PRESETS, CONFIG_FILE_NAME, ConsoleProfile, CrashDumpMode,
    DEFAULT_AUDIO_BUFFER_MS, DEFAULT_HITCH_MS, DEFAULT_HOST_RAM_FLOOR_MB, DEFAULT_STALL_S,
    DENSITY_PRESETS, DESCRIPTOR_STRIPES_PRESETS, DRAW_SCALE_PRESETS, DSTORAGE_CACHE_GB_PRESETS,
    DarkTitle, DisplayMode, DlssMode, DlssPreset, DlssRrPreset, DsHapticsMode, DsLightbarMode,
    DsPlayerLedsMode, DsTouchpadMode, DsTriggerStrength, DsTriggersMode, EXPOSURE_PRESETS,
    FOV_PRESETS, FpsCap, FrameGenMode, FsrUpscaleMode, GAME_LANGUAGE_PRESETS, HDR_MAX_NITS_PRESETS,
    HDR_PAPER_WHITE_PRESETS, HUD_SCALE_PRESETS, HudPlacement, INFLATE_CACHE_MB_PRESETS,
    KEPT_MIPS_PRESETS, LAZY_COMPARE_PRESETS, LIVE_FRAME_RATE_PRESETS, LauncherConfig,
    MAX_WAIT_SPIN_US, MOTION_BLUR_SCALE_PRESETS, MapMouseMode, MipBiasMode, MouseCameraMode,
    NarrowUavBufMode, NvidiaShadowReplace, OverlayTheme, PANEL_SCALE_PRESETS,
    PRELOAD_THREADS_PRESETS, PerfOverlayMode, PipelineBannerMode, PipelineHoldPriority,
    PlacedWaitMode, PromptsMode, RecordPriorityMode, ReflexMode, ResidencyPriorityMode,
    ResolutionPreset, SHARPEN_PRESETS, SMOOTH_STEERING_PRESETS, STREAMLINE_RELEASE_URL,
    SharpenMode, SkipBink, TEXTURE_DETAIL_PRESETS, UPLOAD_QUEUE_PRESETS, VehicleAutoCenter,
    WarmManifestMode, cpu_thread_budget, detected_logical_threads, find_game_exe, find_victory_exe,
    hags_enabled, inspect_streamline,
};
use crate::crash_diag::{self, CrashDiagnosis};
use crate::live;
use crate::pc_check::{self, CheckStatus};
use crate::runner::{self, NvProfileAction, NvProfileCheck};
use crate::save_import;
use crate::stats;

const BST_CHECKED: usize = 1;
const BST_UNCHECKED: usize = 0;

// Control IDs
const ID_GAME_EDIT: i32 = 101;
const ID_GAME_BROWSE: i32 = 102;
const ID_SL_EDIT: i32 = 103;
const ID_SL_BROWSE: i32 = 104;
const ID_SL_DOWNLOAD: i32 = 105;
const ID_SL_STATUS: i32 = 106;
const ID_CACHE_EDIT: i32 = 107;
const ID_CACHE_BROWSE: i32 = 108;
const ID_TAB_MAIN: i32 = 120;

// Tab 0: Graphics, Upscalers & Visuals
const ID_CONSOLE_COMBO: i32 = 201;
const ID_RES_COMBO: i32 = 202;
const ID_DISPLAY_COMBO: i32 = 203;
const ID_FPS_COMBO: i32 = 204;
const ID_DLSS_COMBO: i32 = 205;
const ID_DLSS_PRESET_COMBO: i32 = 206;
const ID_FRAMEGEN_COMBO: i32 = 207;
const ID_FSR_UPSCALE_COMBO: i32 = 208;
const ID_FIT_BARS_CHECK: i32 = 209;
const ID_RAW_KEYS_CHECK: i32 = 210;
const ID_DLSS_RR_CHECK: i32 = 211;
const ID_DLSS_RR_PRESET_COMBO: i32 = 212;
const ID_DLSS_KEEP_SR_CHECK: i32 = 213;
const ID_SHARPEN_COMBO: i32 = 214;
const ID_SHARPEN_MODE_COMBO: i32 = 215;
const ID_MIP_BIAS_COMBO: i32 = 216;
const ID_REFLEX_COMBO: i32 = 217;
const ID_VSYNC_CHECK: i32 = 218;
const ID_ULTRAWIDE_CHECK: i32 = 219;

const ID_RT_CHECK: i32 = 301;
const ID_HAIR_CHECK: i32 = 302;
const ID_TEXGUARD_CHECK: i32 = 303;
const ID_AMBIENT_COMBO: i32 = 304;
const ID_AMBIENT_AIR_COMBO: i32 = 305;
const ID_WEATHER_FIX_CHECK: i32 = 306;
const ID_DOF_CHECK: i32 = 307;
const ID_VIGNETTE_CHECK: i32 = 308;
const ID_AIM_VIGNETTE_CHECK: i32 = 309;
const ID_DARK_EDGES_CHECK: i32 = 310;
const ID_HEAT_HAZE_CHECK: i32 = 311;
const ID_MOTION_BLUR_CHECK: i32 = 312;
const ID_MOTION_BLUR_SCALE_COMBO: i32 = 313;
const ID_FILM_GRAIN_CHECK: i32 = 314;
const ID_LENS_FLARES_CHECK: i32 = 315;
const ID_FOV_3P_FOOT_COMBO: i32 = 316;
const ID_FOV_3P_VEH_COMBO: i32 = 317;
const ID_FOV_1P_FOOT_COMBO: i32 = 318;
const ID_FOV_1P_VEH_COMBO: i32 = 319;

// Tab 1: Optimizations (Waves 1-5A)
const ID_WCNOBACK_CHECK: i32 = 401;
const ID_EARLYDEPTH_CHECK: i32 = 402;
const ID_THIN_CHECK: i32 = 403;
const ID_ALLMIPS_CHECK: i32 = 404;
const ID_CARDWIN_COMBO: i32 = 405;
const ID_UPQ_COMBO: i32 = 408;
const ID_LAZY_COMBO: i32 = 409;
const ID_SKIP_DEFRAG_CHECK: i32 = 410;
const ID_ALIAS_VIEW_CHECK: i32 = 411;
const ID_UNIFIED_BACK_CHECK: i32 = 412;
const ID_RT_SKIP_CONST_GI_CHECK: i32 = 413;
const ID_NARROW_UAV_COMBO: i32 = 414;
const ID_BVH_STUB_CHECK: i32 = 415;
const ID_PLACED_WAIT_COMBO: i32 = 416;
const ID_RESIDENCY_COMBO: i32 = 417;
const ID_HOST_FLOAT_CHECK: i32 = 418;
const ID_LDS_LOCKSTEP_CHECK: i32 = 419;
const ID_MESH_ONE_DIM_CHECK: i32 = 420;
const ID_HW_RT_CHECK: i32 = 421;
const ID_MESH_EXACT_CHECK: i32 = 422;
const ID_CULL_FIRST_CHECK: i32 = 423;
const ID_DRIVER_CACHE_TRIM_CHECK: i32 = 424;

// Tab 2: Wave 4 Experimental, Audio, Language & Logs
const ID_W4_LAND_CAPTURE: i32 = 451;
const ID_W4_PRESENT_ASIDE: i32 = 452;
const ID_W4_GPU_DETILE: i32 = 453;
const ID_W4_POOLED_BUFFERS: i32 = 454;
const ID_W4_TEXTURE_PARTIAL: i32 = 455;
const ID_W4_TABLE_DEDUPE: i32 = 456;
const ID_W4_OCCLUSION_QUERIES: i32 = 457;
const ID_W4_VIEW_REPOINT: i32 = 458;
const ID_W4_WINDOWS_TILED: i32 = 459;
const ID_W4_LAZY_TWINS: i32 = 460;
const ID_GAME_LANGUAGE_COMBO: i32 = 461;
const ID_AUDIO_ASYNC_CHECK: i32 = 462;
const ID_AUDIO_BUFFER_MS_COMBO: i32 = 463;
const ID_DENORMALS_CHECK: i32 = 464;
const ID_PROFLOG_CHECK: i32 = 406;
const ID_EXTRA_EDIT: i32 = 407;

// Tab 3: LARP Diagnostics & PC Health (plan N2, N7-N11, N17, V6.4/V6.5)
const ID_STACKS_AT_KILL_CHECK: i32 = 701;
const ID_TITLE_WATCHDOG_OFF_CHECK: i32 = 702;
const ID_AGILITY_SYSTEM_CHECK: i32 = 703;
const ID_BYTE_VIEWS_CHECK: i32 = 704;
const ID_AFTERMATH_EDIT: i32 = 705;
const ID_AFTERMATH_BROWSE: i32 = 706;
const ID_AFTERMATH_PATH_EDIT: i32 = 707;
const ID_AFTERMATH_PATH_BROWSE: i32 = 708;
const ID_LEAVE_OUT_EDIT: i32 = 709;
const ID_BTN_NV_SHOW: i32 = 710;
const ID_BTN_NV_1024: i32 = 711;
const ID_BTN_NV_2048: i32 = 712;
const ID_BTN_NV_REMOVE: i32 = 713;
const ID_LOOP_REPORT_CHECK: i32 = 714;
const ID_SHADOW_REPLACE_COMBO: i32 = 715;
const ID_HITCH_MS_EDIT: i32 = 716;
const ID_STALL_S_EDIT: i32 = 717;
const ID_BTN_PC_CHECK: i32 = 718;
const ID_SKIP_NVPROFILE_PROMPT_CHECK: i32 = 719;
const ID_BTN_TDR_10: i32 = 720;
const ID_CRASH_DUMP_COMBO: i32 = 721;
const ID_SAFE_MODE_CHECK: i32 = 722;

// Tab 4: LARP VRAM / memory & pipeline cache (plan N1, N3-N6, N18-N23)
const ID_CVV_CHECK: i32 = 801;
const ID_RESIDENCY_TIERS_CHECK: i32 = 802;
const ID_AUDIO_LOCK_CHECK: i32 = 803;
const ID_FG_PACE_CHECK: i32 = 804;
const ID_HOST_RAM_FLOOR_EDIT: i32 = 805;
const ID_KEPT_MIPS_COMBO: i32 = 806;
const ID_TEXTURE_DETAIL_COMBO: i32 = 807;
const ID_KEEP_DRAWN_CHECK: i32 = 808;
const ID_QUAD_WAIT_CHECK: i32 = 809;
const ID_QUAD_PREWARM_CHECK: i32 = 810;
const ID_PRELOAD_THREADS_COMBO: i32 = 811;
const ID_HOLD_PRIORITY_COMBO: i32 = 812;
const ID_WARM_MANIFEST_COMBO: i32 = 813;
const ID_INFLATE_CACHE_COMBO: i32 = 814;
const ID_DSTORAGE_CACHE_COMBO: i32 = 815;
const ID_COMMITTED_RT_PLACED_CHECK: i32 = 816;

// Tab 5: LARP Performance & Live World Sliders (overlap round 2 + V6.2)
const ID_STATE_POOL_CHECK: i32 = 901;
const ID_SKIP_UNTOUCHED_CHECK: i32 = 902;
const ID_VIEW_MIRROR_CHECK: i32 = 903;
const ID_RELEASE_HELD_CHECK: i32 = 904;
const ID_DESCRIPTOR_STRIPES_COMBO: i32 = 905;
const ID_WAIT_SPIN_EDIT: i32 = 906;
const ID_DRAW_SCALE_COMBO: i32 = 907;
const ID_CROWD_DENSITY_COMBO: i32 = 908;
const ID_TRAFFIC_DENSITY_COMBO: i32 = 909;
const ID_LIVE_FPS_COMBO: i32 = 910;
const ID_BTN_LIVE_APPLY: i32 = 911;
const ID_RECORD_PRIORITY_COMBO: i32 = 912;
const ID_EVEN_PACING_CHECK: i32 = 913;
const ID_PARACHUTE_GUARD_CHECK: i32 = 914;

// Tab 6: convenience round 3 + VODKA controls & Save Import
const ID_MOUSE_CAMERA_COMBO: i32 = 1001;
const ID_FIRST_PERSON_CHECK: i32 = 1002;
const ID_KEYBOARD_DRIVING_CHECK: i32 = 1003;
const ID_AUTO_CENTER_COMBO: i32 = 1004;
const ID_LMB_MELEE_CHECK: i32 = 1005;
const ID_ADS_SENS_COMBO: i32 = 1006;
const ID_EXPOSURE_COMBO: i32 = 1007;
const ID_NO_TEARING_CHECK: i32 = 1008;
const ID_DARK_TITLE_COMBO: i32 = 1009;
const ID_SKIP_INTRO_CHECK: i32 = 1010;
const ID_SKIP_BINK_COMBO: i32 = 1011;
const ID_NO_ADVISOR_CHECK: i32 = 1012;
const ID_NO_MODS_CHECK: i32 = 1013;
const ID_BTN_LIVE_DETAIL: i32 = 1014;
const ID_BTN_ZIP_LOGS: i32 = 1015;
const ID_MAP_MOUSE_COMBO: i32 = 1016;
const ID_MAP_WHEEL_INVERT_CHECK: i32 = 1017;
const ID_FLIGHT_MOUSE_CHECK: i32 = 1018;
const ID_PROMPTS_COMBO: i32 = 1019;
const ID_MOUSE_RAW_THREAD_CHECK: i32 = 1020;
const ID_KEEP_TURN_LIMIT_CHECK: i32 = 1021;
const ID_NATIVE_ACTIONS_CHECK: i32 = 1022;
const ID_MENU_MOUSE_CHECK: i32 = 1023;
const ID_HIDE_PAD_CURSOR_CHECK: i32 = 1024;
const ID_BTN_IMPORT_SAVES: i32 = 1025;
const ID_SMOOTH_STEERING_COMBO: i32 = 1026;
const ID_LABEL_TITLE_STATS: i32 = 1027;

// Tab 7: DualSense / HDR / HUD & F9 Overlay
const ID_HDR_CHECK: i32 = 1101;
const ID_HDR_MAX_NITS_COMBO: i32 = 1102;
const ID_HDR_PAPER_WHITE_COMBO: i32 = 1103;
const ID_HUD_PLACEMENT_COMBO: i32 = 1104;
const ID_HUD_SCALE_COMBO: i32 = 1105;
const ID_DS_TRIGGERS_COMBO: i32 = 1106;
const ID_DS_TRIGGER_STRENGTH_COMBO: i32 = 1107;
const ID_DS_LIGHTBAR_COMBO: i32 = 1108;
const ID_DS_PLAYER_LEDS_COMBO: i32 = 1109;
const ID_DS_HAPTICS_COMBO: i32 = 1110;
const ID_DS_TOUCHPAD_COMBO: i32 = 1111;
const ID_PERF_OVERLAY_COMBO: i32 = 1112;
const ID_OVERLAY_THEME_COMBO: i32 = 1113;
const ID_PIPELINE_BANNER_COMBO: i32 = 1114;
const ID_PANEL_SCALE_COMBO: i32 = 1115;

// Action bar
const ID_BTN_LAUNCH: i32 = 501;
const ID_BTN_SAVE: i32 = 502;
const ID_BTN_CHECK_DLSS: i32 = 503;
const ID_BTN_CLEAN_CACHE: i32 = 504;
const ID_BTN_RESET: i32 = 505;

// Status panel
const ID_STATUS_MAIN: i32 = 601;
const ID_STATUS_HINT: i32 = 602;
const ID_STATUS_VERSION: i32 = 603;

/// Build identification: package version, git revision and its commit date,
/// embedded by `build.rs`. Shown in the window title and the status panel so a
/// deployed build can be told apart from another of the same version.
fn version_string() -> String {
    format!(
        "v{} · {} · {}",
        env!("VICTORY_VERSION"),
        env!("VICTORY_GIT_COMMIT"),
        env!("VICTORY_GIT_DATE")
    )
}

struct AppState {
    launcher_dir: PathBuf,
    config_path: PathBuf,
    font_normal: HFONT,
    font_bold: HFONT,
    font_launch: HFONT,
    tab_ctrl: HWND,
    tab_pages: [Vec<HWND>; 8],
    active_tab: usize,
    edit_game: HWND,
    edit_sl: HWND,
    label_sl_status: HWND,
    edit_cache: HWND,
    // Tab 0
    combo_console: HWND,
    combo_res: HWND,
    combo_display: HWND,
    combo_fps: HWND,
    combo_dlss: HWND,
    combo_dlss_preset: HWND,
    combo_fsr_upscale: HWND,
    combo_framegen: HWND,
    check_dlss_rr: HWND,
    combo_dlss_rr_preset: HWND,
    check_dlss_keep_sr: HWND,
    combo_sharpen: HWND,
    combo_sharpen_mode: HWND,
    combo_mip_bias: HWND,
    combo_reflex: HWND,
    check_vsync: HWND,
    check_ultrawide: HWND,
    check_fit_bars: HWND,
    check_raw_keys: HWND,
    check_rt: HWND,
    check_hair: HWND,
    check_texguard: HWND,
    check_weather_fix: HWND,
    combo_ambient: HWND,
    combo_ambient_air: HWND,
    check_dof: HWND,
    check_vignette: HWND,
    check_aim_vignette: HWND,
    check_dark_edges: HWND,
    check_heat_haze: HWND,
    check_motion_blur: HWND,
    combo_motion_blur_scale: HWND,
    check_film_grain: HWND,
    check_lens_flares: HWND,
    combo_fov_3p_foot: HWND,
    combo_fov_3p_veh: HWND,
    combo_fov_1p_foot: HWND,
    combo_fov_1p_veh: HWND,
    // Tab 1
    check_wcnoback: HWND,
    check_earlydepth: HWND,
    check_thin: HWND,
    check_allmips: HWND,
    check_alias_view: HWND,
    check_unified_back: HWND,
    check_bvh_stub: HWND,
    check_rt_skip_const_gi: HWND,
    check_skip_defrag: HWND,
    combo_cardwin: HWND,
    combo_placed_wait: HWND,
    combo_narrow_uav: HWND,
    combo_upq: HWND,
    combo_lazy: HWND,
    combo_residency: HWND,
    check_host_float: HWND,
    check_lds_lockstep: HWND,
    check_mesh_one_dim: HWND,
    check_mesh_exact: HWND,
    check_cull_first: HWND,
    check_driver_cache_trim: HWND,
    check_hw_rt: HWND,
    // Tab 2
    check_land_capture: HWND,
    check_present_aside: HWND,
    check_gpu_detile: HWND,
    check_pooled_buffers: HWND,
    check_texture_partial: HWND,
    check_table_dedupe: HWND,
    check_occlusion_queries: HWND,
    check_view_repoint: HWND,
    check_windows_tiled: HWND,
    check_lazy_twins: HWND,
    combo_game_language: HWND,
    check_audio_async: HWND,
    combo_audio_buffer_ms: HWND,
    check_denormals: HWND,
    check_proflog: HWND,
    edit_extra: HWND,
    // Tab 3: LARP diagnostics & PC check
    check_stacks_at_kill: HWND,
    check_title_watchdog_off: HWND,
    check_agility_system: HWND,
    check_byte_views: HWND,
    edit_hitch_ms: HWND,
    edit_stall_s: HWND,
    edit_aftermath: HWND,
    edit_aftermath_path: HWND,
    edit_leave_out: HWND,
    check_skip_nvprofile_prompt: HWND,
    check_loop_report: HWND,
    combo_shadow_replace: HWND,
    combo_crash_dump: HWND,
    check_safe_mode: HWND,
    // Tab 4: LARP VRAM / memory & pipeline cache
    check_cvv: HWND,
    check_residency_tiers: HWND,
    check_audio_lock: HWND,
    check_fg_pace: HWND,
    check_committed_rt_placed: HWND,
    edit_host_ram_floor: HWND,
    combo_kept_mips: HWND,
    combo_texture_detail: HWND,
    combo_inflate_cache: HWND,
    combo_dstorage_cache: HWND,
    check_keep_drawn: HWND,
    check_quad_wait: HWND,
    check_quad_prewarm: HWND,
    combo_preload_threads: HWND,
    combo_hold_priority: HWND,
    combo_warm_manifest: HWND,
    // Tab 5: LARP performance & live world sliders
    check_state_pool: HWND,
    check_skip_untouched: HWND,
    check_view_mirror: HWND,
    check_release_held: HWND,
    combo_descriptor_stripes: HWND,
    edit_wait_spin: HWND,
    combo_record_priority: HWND,
    check_even_pacing: HWND,
    check_parachute_guard: HWND,
    combo_draw_scale: HWND,
    combo_crowd_density: HWND,
    combo_traffic_density: HWND,
    combo_live_fps: HWND,
    // Tab 6: convenience round 3 + VODKA controls & save import
    combo_mouse_camera: HWND,
    check_first_person: HWND,
    check_keyboard_driving: HWND,
    combo_auto_center: HWND,
    combo_smooth_steering: HWND,
    check_lmb_melee: HWND,
    combo_ads_sens: HWND,
    combo_map_mouse: HWND,
    check_map_wheel_invert: HWND,
    check_flight_mouse: HWND,
    check_mouse_raw_thread: HWND,
    check_keep_turn_limit: HWND,
    check_native_actions: HWND,
    check_menu_mouse: HWND,
    check_hide_pad_cursor: HWND,
    combo_prompts: HWND,
    combo_exposure: HWND,
    check_no_tearing: HWND,
    combo_dark_title: HWND,
    check_skip_intro: HWND,
    combo_skip_bink: HWND,
    check_no_advisor: HWND,
    check_no_mods: HWND,
    label_title_stats: HWND,
    // Tab 7: DualSense / HDR / HUD & F9 overlay
    check_hdr: HWND,
    combo_hdr_max_nits: HWND,
    combo_hdr_paper_white: HWND,
    combo_perf_overlay: HWND,
    combo_overlay_theme: HWND,
    combo_pipeline_banner: HWND,
    combo_panel_scale: HWND,
    combo_hud_placement: HWND,
    combo_hud_scale: HWND,
    combo_ds_triggers: HWND,
    combo_ds_trigger_strength: HWND,
    combo_ds_lightbar: HWND,
    combo_ds_player_leds: HWND,
    combo_ds_haptics: HWND,
    combo_ds_touchpad: HWND,
    // Status
    label_status_main: HWND,
    label_status_hint: HWND,
    label_status_version: HWND,
    populating: bool,
    sl_ok: bool,
}

impl Drop for AppState {
    fn drop(&mut self) {
        unsafe {
            if !self.font_normal.is_null() {
                DeleteObject(self.font_normal);
            }
            if !self.font_bold.is_null() {
                DeleteObject(self.font_bold);
            }
            if !self.font_launch.is_null() {
                DeleteObject(self.font_launch);
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn get_dpi() -> i32 {
    unsafe {
        let hdc = GetDC(null_mut());
        if hdc.is_null() {
            96
        } else {
            let y = GetDeviceCaps(hdc, LOGPIXELSY as i32);
            ReleaseDC(null_mut(), hdc);
            if y > 0 { y } else { 96 }
        }
    }
}

fn s(px: i32, dpi: i32) -> i32 {
    (px * dpi + 48) / 96
}

fn make_font(pt: i32, bold: bool, dpi: i32) -> HFONT {
    let height = -((pt * dpi + 36) / 72);
    let face = wide("Segoe UI");
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            if bold {
                FW_BOLD as i32
            } else {
                FW_NORMAL as i32
            },
            0,
            0,
            0,
            DEFAULT_CHARSET.into(),
            OUT_DEFAULT_PRECIS.into(),
            0,
            CLEARTYPE_QUALITY.into(),
            0,
            face.as_ptr(),
        )
    }
}

fn set_font(hwnd: HWND, font: HFONT) {
    unsafe {
        SendMessageW(hwnd, WM_SETFONT, font as WPARAM, 1);
    }
}

fn set_text(hwnd: HWND, text: &str) {
    let w = wide(text);
    unsafe {
        SetWindowTextW(hwnd, w.as_ptr());
    }
}

fn get_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let written = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..written as usize])
    }
}

fn set_checked(hwnd: HWND, checked: bool) {
    unsafe {
        SendMessageW(
            hwnd,
            BM_SETCHECK,
            if checked { BST_CHECKED } else { BST_UNCHECKED },
            0,
        );
    }
}

fn is_checked(hwnd: HWND) -> bool {
    unsafe { SendMessageW(hwnd, BM_GETCHECK, 0, 0) as usize == BST_CHECKED }
}

fn combo_add(hwnd: HWND, items: &[&str]) {
    for &item in items {
        let w = wide(item);
        unsafe {
            SendMessageW(hwnd, CB_ADDSTRING, 0, w.as_ptr() as LPARAM);
        }
    }
}

fn combo_set(hwnd: HWND, index: usize) {
    unsafe {
        SendMessageW(hwnd, CB_SETCURSEL, index, 0);
    }
}

fn combo_get(hwnd: HWND) -> usize {
    let raw = unsafe { SendMessageW(hwnd, CB_GETCURSEL, 0, 0) };
    if raw < 0 { 0 } else { raw as usize }
}

fn tab_insert(tab: HWND, index: usize, label: &str) {
    let mut w = wide(label);
    let item = TCITEMW {
        mask: TCIF_TEXT,
        dwState: 0,
        dwStateMask: 0,
        pszText: w.as_mut_ptr(),
        cchTextMax: 0,
        iImage: -1,
        lParam: 0,
    };
    unsafe {
        SendMessageW(tab, TCM_INSERTITEMW, index, std::ptr::from_ref(&item) as LPARAM);
    }
}

#[allow(clippy::too_many_arguments)]
fn create_ctrl(
    parent: HWND,
    inst: HINSTANCE,
    class: &str,
    text: &str,
    ex_style: WINDOW_EX_STYLE,
    style: WINDOW_STYLE,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: i32,
    font: HFONT,
    dpi: i32,
) -> HWND {
    let cls = wide(class);
    let txt = wide(text);
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            cls.as_ptr(),
            txt.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | style,
            s(x, dpi),
            s(y, dpi),
            s(w, dpi),
            s(h, dpi),
            parent,
            id as isize as _,
            inst,
            null(),
        )
    };
    set_font(hwnd, font);
    hwnd
}

fn msg_box(parent: HWND, title: &str, body: &str, flags: u32) -> i32 {
    let t = wide(title);
    let b = wide(body);
    unsafe { MessageBoxW(parent, b.as_ptr(), t.as_ptr(), flags) }
}

/// Opens a modern Windows folder picker (`IFileOpenDialog` with `FOS_PICKFOLDERS`).
fn pick_folder(owner: HWND, title: &str, initial: &str) -> Option<String> {
    use windows::Win32::Foundation::HWND as WinHwnd;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
        IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    };
    use windows::core::PCWSTR;

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let need_uninit = hr.is_ok();
        let result = (|| -> windows::core::Result<String> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            let opts = dialog.GetOptions()?;
            dialog.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)?;
            let title_w = wide(title);
            dialog.SetTitle(PCWSTR(title_w.as_ptr()))?;
            let init_trim = initial.trim();
            if !init_trim.is_empty() && Path::new(init_trim).exists() {
                let init_w = wide(init_trim);
                if let Ok(item) =
                    SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(init_w.as_ptr()), None)
                {
                    let _ = dialog.SetFolder(&item);
                }
            }
            dialog.Show(Some(WinHwnd(owner)))?;
            let item = dialog.GetResult()?;
            let display = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = display.to_string().unwrap_or_default();
            CoTaskMemFree(Some(display.0.cast()));
            Ok(path)
        })();
        if need_uninit {
            CoUninitialize();
        }
        result.ok().filter(|p| !p.is_empty())
    }
}

fn open_url(owner: HWND, url: &str) {
    let op = wide("open");
    let target = wide(url);
    unsafe {
        ShellExecuteW(
            owner,
            op.as_ptr(),
            target.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        );
    }
}

impl AppState {
    fn switch_tab(&mut self, parent: HWND, index: usize) {
        let idx = index.min(self.tab_pages.len() - 1);
        self.active_tab = idx;
        for (page_i, ctrls) in self.tab_pages.iter().enumerate() {
            let cmd = if page_i == idx { SW_SHOW } else { SW_HIDE };
            for &h in ctrls {
                unsafe { ShowWindow(h, cmd) };
            }
        }
        unsafe {
            InvalidateRect(parent, null(), 1);
        }
    }

    fn is_tab_page_ctrl(&self, ctrl: HWND) -> bool {
        self.tab_pages.iter().any(|page| page.contains(&ctrl))
    }

    fn apply_config(&mut self, cfg: &LauncherConfig) {
        self.populating = true;
        set_text(self.edit_game, &cfg.game_dir);
        set_text(self.edit_sl, &cfg.streamline_dir);
        set_text(self.edit_cache, &cfg.cache_dir);

        // Tab 0
        combo_set(self.combo_console, cfg.console.index());
        combo_set(self.combo_res, cfg.resolution.index());
        combo_set(self.combo_display, cfg.display_mode.index());
        combo_set(self.combo_fps, cfg.fps_cap.index());
        combo_set(self.combo_dlss, cfg.dlss_mode.index());
        combo_set(self.combo_dlss_preset, cfg.dlss_preset.index());
        combo_set(self.combo_fsr_upscale, cfg.fsr_upscale.index());
        combo_set(self.combo_framegen, cfg.framegen.index());
        set_checked(self.check_dlss_rr, cfg.dlss_rr);
        combo_set(self.combo_dlss_rr_preset, cfg.dlss_rr_preset.index());
        set_checked(self.check_dlss_keep_sr, cfg.dlss_keep_sr);
        let sharp_idx = SHARPEN_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.sharpen_pct)
            .unwrap_or(0);
        combo_set(self.combo_sharpen, sharp_idx);
        combo_set(self.combo_sharpen_mode, cfg.sharpen_mode.index());
        combo_set(self.combo_mip_bias, cfg.mip_bias.index());
        combo_set(self.combo_reflex, cfg.reflex.index());
        set_checked(self.check_vsync, cfg.vsync);
        set_checked(self.check_ultrawide, cfg.ultrawide);
        set_checked(self.check_fit_bars, cfg.fit_bars);
        set_checked(self.check_raw_keys, cfg.raw_keys);
        set_checked(self.check_rt, cfg.full_rt);
        set_checked(self.check_hair, cfg.hair);
        set_checked(self.check_texguard, cfg.texture_guard_strict);
        set_checked(self.check_weather_fix, cfg.weather_fix);

        let amb_idx = AMBIENT_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.ambient.as_str())
            .unwrap_or(0);
        combo_set(self.combo_ambient, amb_idx);
        let air_idx = AMBIENT_AIR_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.ambient_air.as_str())
            .unwrap_or(0);
        combo_set(self.combo_ambient_air, air_idx);
        set_checked(self.check_dof, cfg.depth_of_field);
        set_checked(self.check_vignette, cfg.vignette);
        set_checked(self.check_aim_vignette, cfg.aim_vignette);
        set_checked(self.check_dark_edges, cfg.dark_edges);
        set_checked(self.check_heat_haze, cfg.heat_haze);
        set_checked(self.check_motion_blur, cfg.motion_blur);
        let mbs_idx = MOTION_BLUR_SCALE_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.motion_blur_scale_pct)
            .unwrap_or(3);
        combo_set(self.combo_motion_blur_scale, mbs_idx);
        set_checked(self.check_film_grain, cfg.film_grain);
        set_checked(self.check_lens_flares, cfg.lens_flares);
        let fov_idx = |deg: u32| {
            FOV_PRESETS
                .iter()
                .position(|(v, _)| *v == deg)
                .unwrap_or(0)
        };
        combo_set(self.combo_fov_3p_foot, fov_idx(cfg.fov_third_on_foot));
        combo_set(self.combo_fov_3p_veh, fov_idx(cfg.fov_third_vehicle));
        combo_set(self.combo_fov_1p_foot, fov_idx(cfg.fov_first_on_foot));
        combo_set(self.combo_fov_1p_veh, fov_idx(cfg.fov_first_vehicle));

        // Tab 1
        set_checked(self.check_wcnoback, cfg.wc_no_back);
        set_checked(self.check_earlydepth, cfg.early_depth);
        set_checked(self.check_thin, cfg.thin_lists);
        set_checked(self.check_allmips, cfg.all_mips);
        set_checked(self.check_alias_view, cfg.alias_view);
        set_checked(self.check_unified_back, cfg.unified_back);
        set_checked(self.check_bvh_stub, cfg.bvh_stub);
        set_checked(self.check_rt_skip_const_gi, cfg.rt_skip_const_gi);
        set_checked(self.check_skip_defrag, cfg.skip_defrag_haze);
        let cw_idx = CARD_WINDOWS_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.card_windows_mb)
            .unwrap_or(2);
        combo_set(self.combo_cardwin, cw_idx);
        combo_set(self.combo_placed_wait, cfg.placed_wait.index());
        combo_set(self.combo_narrow_uav, cfg.narrow_uav_buf.index());
        let upq_idx = UPLOAD_QUEUE_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.upload_queue_mb)
            .unwrap_or(0);
        combo_set(self.combo_upq, upq_idx);
        let lazy_idx = LAZY_COMPARE_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.lazy_compare_mb)
            .unwrap_or(0);
        combo_set(self.combo_lazy, lazy_idx);
        combo_set(self.combo_residency, cfg.residency_priority.index());
        set_checked(self.check_host_float, cfg.host_float);
        set_checked(self.check_lds_lockstep, cfg.lds_lockstep);
        set_checked(self.check_mesh_one_dim, cfg.mesh_one_dim);
        set_checked(self.check_mesh_exact, cfg.mesh_exact);
        set_checked(self.check_cull_first, cfg.cull_first);
        set_checked(self.check_driver_cache_trim, cfg.driver_cache_trim);
        set_checked(self.check_hw_rt, cfg.hw_rt);

        // Tab 2
        set_checked(self.check_land_capture, cfg.land_capture);
        set_checked(self.check_present_aside, cfg.present_aside);
        set_checked(self.check_gpu_detile, cfg.gpu_detile);
        set_checked(self.check_pooled_buffers, cfg.pooled_buffers);
        set_checked(self.check_texture_partial, cfg.texture_partial);
        set_checked(self.check_table_dedupe, cfg.table_dedupe);
        set_checked(self.check_occlusion_queries, cfg.occlusion_queries);
        set_checked(self.check_view_repoint, cfg.view_repoint);
        set_checked(self.check_windows_tiled, cfg.windows_tiled);
        set_checked(self.check_lazy_twins, cfg.lazy_twins);
        let lang_idx = GAME_LANGUAGE_PRESETS
            .iter()
            .position(|(v, _)| v.eq_ignore_ascii_case(cfg.game_language.trim()))
            .unwrap_or(0);
        combo_set(self.combo_game_language, lang_idx);
        set_checked(self.check_audio_async, cfg.audio_async);
        let abuf_idx = AUDIO_BUFFER_MS_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.audio_buffer_ms)
            .unwrap_or(1);
        combo_set(self.combo_audio_buffer_ms, abuf_idx);
        set_checked(self.check_denormals, cfg.denormals_ftz);
        set_checked(self.check_proflog, cfg.profile_log);
        set_text(self.edit_extra, &cfg.extra_env);

        // Tab 3: LARP diagnostics & PC check
        set_checked(self.check_stacks_at_kill, cfg.stacks_at_kill);
        set_checked(self.check_title_watchdog_off, cfg.title_watchdog_off);
        set_checked(self.check_agility_system, cfg.agility_system);
        set_checked(self.check_byte_views, cfg.byte_views);
        set_text(self.edit_hitch_ms, &cfg.hitch_ms.to_string());
        set_text(self.edit_stall_s, &cfg.stall_s.to_string());
        set_text(self.edit_aftermath, &cfg.aftermath_dir);
        set_text(self.edit_aftermath_path, &cfg.aftermath_path);
        set_text(self.edit_leave_out, &cfg.leave_out);
        set_checked(self.check_skip_nvprofile_prompt, cfg.skip_nvprofile_prompt);
        set_checked(self.check_loop_report, cfg.loop_report);
        combo_set(self.combo_shadow_replace, cfg.nvidia_shadow_replace.index());
        combo_set(self.combo_crash_dump, cfg.crash_dump.index());
        set_checked(self.check_safe_mode, cfg.safe_mode);

        // Tab 4: LARP VRAM / memory & pipeline cache
        set_checked(self.check_cvv, cfg.cvv);
        set_checked(self.check_residency_tiers, cfg.residency_tiers);
        set_checked(self.check_audio_lock, cfg.audio_lock);
        set_checked(self.check_fg_pace, cfg.fg_pace_made);
        set_checked(self.check_committed_rt_placed, cfg.committed_rt_placed);
        set_text(self.edit_host_ram_floor, &cfg.host_ram_floor_mb.to_string());
        let kept_idx = KEPT_MIPS_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.kept_mips.as_str())
            .unwrap_or(0);
        combo_set(self.combo_kept_mips, kept_idx);
        let detail_idx = TEXTURE_DETAIL_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.texture_detail)
            .unwrap_or(0);
        combo_set(self.combo_texture_detail, detail_idx);
        let inflate_idx = INFLATE_CACHE_MB_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.inflate_cache_mb.as_str())
            .unwrap_or(0);
        combo_set(self.combo_inflate_cache, inflate_idx);
        let dstore_idx = DSTORAGE_CACHE_GB_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.dstorage_cache_gb)
            .unwrap_or(0);
        combo_set(self.combo_dstorage_cache, dstore_idx);
        set_checked(self.check_keep_drawn, cfg.keep_drawn_pipelines);
        set_checked(self.check_quad_wait, cfg.quad_variant_wait);
        set_checked(self.check_quad_prewarm, cfg.quad_prewarm);
        let preload_idx = PRELOAD_THREADS_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.preload_threads.as_str())
            .unwrap_or(0);
        combo_set(self.combo_preload_threads, preload_idx);
        combo_set(self.combo_hold_priority, cfg.pipeline_hold_priority.index());
        combo_set(self.combo_warm_manifest, cfg.warm_manifest.index());

        // Tab 5: LARP performance & live world sliders
        set_checked(self.check_state_pool, cfg.state_pool);
        set_checked(self.check_skip_untouched, cfg.skip_untouched_lists);
        set_checked(self.check_view_mirror, cfg.opt_view_mirror);
        set_checked(self.check_release_held, cfg.opt_release_held);
        let stripes_idx = DESCRIPTOR_STRIPES_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.descriptor_stripes)
            .unwrap_or(0);
        combo_set(self.combo_descriptor_stripes, stripes_idx);
        set_text(self.edit_wait_spin, &cfg.wait_spin_us.to_string());
        combo_set(self.combo_record_priority, cfg.record_priority.index());
        set_checked(self.check_even_pacing, cfg.even_pacing);
        set_checked(self.check_parachute_guard, cfg.parachute_guard);
        let draw_idx = DRAW_SCALE_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.draw_scale_pct)
            .unwrap_or(5);
        combo_set(self.combo_draw_scale, draw_idx);
        let crowd_idx = DENSITY_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.crowd_density_pct)
            .unwrap_or(4);
        combo_set(self.combo_crowd_density, crowd_idx);
        let traffic_idx = DENSITY_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.traffic_density_pct)
            .unwrap_or(4);
        combo_set(self.combo_traffic_density, traffic_idx);
        let live_fps_idx = LIVE_FRAME_RATE_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.live_frame_rate)
            .unwrap_or(0);
        combo_set(self.combo_live_fps, live_fps_idx);

        // Tab 6: convenience round 3 + VODKA controls
        combo_set(self.combo_mouse_camera, cfg.mouse_camera.index());
        set_checked(self.check_first_person, cfg.first_person);
        set_checked(self.check_keyboard_driving, cfg.keyboard_driving);
        combo_set(self.combo_auto_center, cfg.vehicle_auto_center.index());
        let smooth_idx = SMOOTH_STEERING_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.smooth_steering_ms)
            .unwrap_or(0);
        combo_set(self.combo_smooth_steering, smooth_idx);
        set_checked(self.check_lmb_melee, cfg.lmb_melee);
        combo_set(
            self.combo_ads_sens,
            (cfg.ads_sens as usize).min(ADS_SENS_PRESETS.len() - 1),
        );
        combo_set(self.combo_map_mouse, cfg.map_mouse.index());
        set_checked(self.check_map_wheel_invert, cfg.map_wheel_invert);
        set_checked(self.check_flight_mouse, cfg.flight_mouse);
        set_checked(self.check_mouse_raw_thread, cfg.mouse_raw_thread);
        set_checked(self.check_keep_turn_limit, cfg.keep_turn_limit);
        set_checked(self.check_native_actions, cfg.native_actions);
        set_checked(self.check_menu_mouse, cfg.menu_mouse);
        set_checked(self.check_hide_pad_cursor, cfg.hide_pad_cursor);
        combo_set(self.combo_prompts, cfg.prompts_mode.index());
        combo_set(
            self.combo_exposure,
            (cfg.exposure as usize).min(EXPOSURE_PRESETS.len() - 1),
        );
        set_checked(self.check_no_tearing, cfg.no_tearing);
        combo_set(self.combo_dark_title, cfg.dark_title.index());
        set_checked(self.check_skip_intro, cfg.skip_intro);
        combo_set(self.combo_skip_bink, cfg.skip_bink.index());
        set_checked(self.check_no_advisor, cfg.no_advisor);
        set_checked(self.check_no_mods, cfg.no_mods);

        // Tab 7: DualSense / HDR / HUD & F9 Overlay
        set_checked(self.check_hdr, cfg.hdr);
        let hdr_nits_idx = HDR_MAX_NITS_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.hdr_max_nits)
            .unwrap_or(0);
        combo_set(self.combo_hdr_max_nits, hdr_nits_idx);
        let hdr_pw_idx = HDR_PAPER_WHITE_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.hdr_paper_white)
            .unwrap_or(0);
        combo_set(self.combo_hdr_paper_white, hdr_pw_idx);
        combo_set(self.combo_perf_overlay, cfg.perf_overlay.index());
        combo_set(self.combo_overlay_theme, cfg.overlay_theme.index());
        combo_set(self.combo_pipeline_banner, cfg.pipeline_banner.index());
        let panel_idx = PANEL_SCALE_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.panel_scale)
            .unwrap_or(1);
        combo_set(self.combo_panel_scale, panel_idx);
        combo_set(self.combo_hud_placement, cfg.hud_placement.index());
        combo_set(
            self.combo_hud_scale,
            (cfg.hud_scale as usize).min(HUD_SCALE_PRESETS.len() - 1),
        );
        combo_set(self.combo_ds_triggers, cfg.ds_triggers.index());
        combo_set(
            self.combo_ds_trigger_strength,
            cfg.ds_trigger_strength.index(),
        );
        combo_set(self.combo_ds_lightbar, cfg.ds_lightbar.index());
        combo_set(self.combo_ds_player_leds, cfg.ds_player_leds.index());
        combo_set(self.combo_ds_haptics, cfg.ds_haptics.index());
        combo_set(self.combo_ds_touchpad, cfg.ds_touchpad.index());

        self.populating = false;
        self.refresh_status(None);
    }

    fn read_config(&self) -> LauncherConfig {
        let amb_idx = combo_get(self.combo_ambient);
        let air_idx = combo_get(self.combo_ambient_air);
        let sharp_idx = combo_get(self.combo_sharpen);
        let mbs_idx = combo_get(self.combo_motion_blur_scale);
        let cw_idx = combo_get(self.combo_cardwin);
        let upq_idx = combo_get(self.combo_upq);
        let lazy_idx = combo_get(self.combo_lazy);
        let lang_idx = combo_get(self.combo_game_language);
        let abuf_idx = combo_get(self.combo_audio_buffer_ms);
        let kept_idx = combo_get(self.combo_kept_mips);
        let detail_idx = combo_get(self.combo_texture_detail);
        let inflate_idx = combo_get(self.combo_inflate_cache);
        let dstore_idx = combo_get(self.combo_dstorage_cache);
        let preload_idx = combo_get(self.combo_preload_threads);
        let stripes_idx = combo_get(self.combo_descriptor_stripes);
        let draw_idx = combo_get(self.combo_draw_scale);
        let crowd_idx = combo_get(self.combo_crowd_density);
        let traffic_idx = combo_get(self.combo_traffic_density);
        let live_fps_idx = combo_get(self.combo_live_fps);
        let hdr_nits_idx = combo_get(self.combo_hdr_max_nits);
        let hdr_pw_idx = combo_get(self.combo_hdr_paper_white);
        let fov_val = |hwnd: HWND| {
            FOV_PRESETS
                .get(combo_get(hwnd))
                .map_or(0, |(v, _)| *v)
        };
        let panel_scale_idx = combo_get(self.combo_panel_scale);
        let smooth_idx = combo_get(self.combo_smooth_steering);
        LauncherConfig {
            game_dir: get_text(self.edit_game).trim().to_owned(),
            streamline_dir: get_text(self.edit_sl).trim().to_owned(),
            cache_dir: get_text(self.edit_cache).trim().to_owned(),
            console: ConsoleProfile::from_index(combo_get(self.combo_console)),
            resolution: ResolutionPreset::from_index(combo_get(self.combo_res)),
            display_mode: DisplayMode::from_index(combo_get(self.combo_display)),
            dlss_mode: DlssMode::from_index(combo_get(self.combo_dlss)),
            dlss_preset: DlssPreset::from_index(combo_get(self.combo_dlss_preset)),
            fsr_upscale: FsrUpscaleMode::from_index(combo_get(self.combo_fsr_upscale)),
            framegen: FrameGenMode::from_index(combo_get(self.combo_framegen)),
            fps_cap: FpsCap::from_index(combo_get(self.combo_fps)),
            fit_bars: is_checked(self.check_fit_bars),
            raw_keys: is_checked(self.check_raw_keys),
            full_rt: is_checked(self.check_rt),
            ambient: AMBIENT_PRESETS
                .get(amb_idx)
                .map_or("constant:0.55", |(v, _)| *v)
                .to_owned(),
            ambient_air: AMBIENT_AIR_PRESETS
                .get(air_idx)
                .map_or("0.4", |(v, _)| *v)
                .to_owned(),
            hair: is_checked(self.check_hair),
            texture_guard_strict: is_checked(self.check_texguard),
            wc_no_back: is_checked(self.check_wcnoback),
            early_depth: is_checked(self.check_earlydepth),
            thin_lists: is_checked(self.check_thin),
            alias_view: is_checked(self.check_alias_view),
            unified_back: is_checked(self.check_unified_back),
            bvh_stub: is_checked(self.check_bvh_stub),
            rt_skip_const_gi: is_checked(self.check_rt_skip_const_gi),
            narrow_uav_buf: NarrowUavBufMode::from_index(combo_get(self.combo_narrow_uav)),
            placed_wait: PlacedWaitMode::from_index(combo_get(self.combo_placed_wait)),
            residency_priority: ResidencyPriorityMode::from_index(combo_get(self.combo_residency)),
            host_float: is_checked(self.check_host_float),
            lds_lockstep: is_checked(self.check_lds_lockstep),
            mesh_one_dim: is_checked(self.check_mesh_one_dim),
            card_windows_mb: CARD_WINDOWS_PRESETS
                .get(cw_idx)
                .map_or(1024, |(v, _)| *v),
            upload_queue_mb: UPLOAD_QUEUE_PRESETS
                .get(upq_idx)
                .map_or(0, |(v, _)| *v),
            lazy_compare_mb: LAZY_COMPARE_PRESETS
                .get(lazy_idx)
                .map_or(0, |(v, _)| *v),
            all_mips: is_checked(self.check_allmips),
            skip_defrag_haze: is_checked(self.check_skip_defrag),
            land_capture: is_checked(self.check_land_capture),
            present_aside: is_checked(self.check_present_aside),
            gpu_detile: is_checked(self.check_gpu_detile),
            pooled_buffers: is_checked(self.check_pooled_buffers),
            texture_partial: is_checked(self.check_texture_partial),
            table_dedupe: is_checked(self.check_table_dedupe),
            occlusion_queries: is_checked(self.check_occlusion_queries),
            view_repoint: is_checked(self.check_view_repoint),
            windows_tiled: is_checked(self.check_windows_tiled),
            lazy_twins: is_checked(self.check_lazy_twins),
            profile_log: is_checked(self.check_proflog),
            stacks_at_kill: is_checked(self.check_stacks_at_kill),
            title_watchdog_off: is_checked(self.check_title_watchdog_off),
            agility_system: is_checked(self.check_agility_system),
            byte_views: is_checked(self.check_byte_views),
            aftermath_dir: get_text(self.edit_aftermath).trim().to_owned(),
            aftermath_path: get_text(self.edit_aftermath_path).trim().to_owned(),
            leave_out: get_text(self.edit_leave_out).trim().to_owned(),
            cvv: is_checked(self.check_cvv),
            residency_tiers: is_checked(self.check_residency_tiers),
            host_ram_floor_mb: get_text(self.edit_host_ram_floor)
                .trim()
                .parse()
                .unwrap_or(DEFAULT_HOST_RAM_FLOOR_MB),
            kept_mips: KEPT_MIPS_PRESETS
                .get(kept_idx)
                .map_or("", |(v, _)| *v)
                .to_owned(),
            texture_detail: TEXTURE_DETAIL_PRESETS
                .get(detail_idx)
                .map_or(0, |(v, _)| *v),
            audio_lock: is_checked(self.check_audio_lock),
            fg_pace_made: is_checked(self.check_fg_pace),
            keep_drawn_pipelines: is_checked(self.check_keep_drawn),
            quad_variant_wait: is_checked(self.check_quad_wait),
            quad_prewarm: is_checked(self.check_quad_prewarm),
            preload_threads: PRELOAD_THREADS_PRESETS
                .get(preload_idx)
                .map_or("", |(v, _)| *v)
                .to_owned(),
            pipeline_hold_priority: PipelineHoldPriority::from_index(combo_get(
                self.combo_hold_priority,
            )),
            warm_manifest: WarmManifestMode::from_index(combo_get(self.combo_warm_manifest)),
            state_pool: is_checked(self.check_state_pool),
            skip_untouched_lists: is_checked(self.check_skip_untouched),
            opt_view_mirror: is_checked(self.check_view_mirror),
            descriptor_stripes: DESCRIPTOR_STRIPES_PRESETS
                .get(stripes_idx)
                .map_or(0, |(v, _)| *v),
            opt_release_held: is_checked(self.check_release_held),
            wait_spin_us: get_text(self.edit_wait_spin)
                .trim()
                .parse()
                .unwrap_or(0)
                .min(MAX_WAIT_SPIN_US),
            loop_report: is_checked(self.check_loop_report),
            nvidia_shadow_replace: NvidiaShadowReplace::from_index(combo_get(
                self.combo_shadow_replace,
            )),
            extra_env: get_text(self.edit_extra).trim().to_owned(),
            mouse_camera: MouseCameraMode::from_index(combo_get(self.combo_mouse_camera)),
            first_person: is_checked(self.check_first_person),
            keyboard_driving: is_checked(self.check_keyboard_driving),
            vehicle_auto_center: VehicleAutoCenter::from_index(combo_get(self.combo_auto_center)),
            lmb_melee: is_checked(self.check_lmb_melee),
            ads_sens: combo_get(self.combo_ads_sens) as u32,
            exposure: combo_get(self.combo_exposure) as u32,
            no_tearing: is_checked(self.check_no_tearing),
            dark_title: DarkTitle::from_index(combo_get(self.combo_dark_title)),
            skip_intro: is_checked(self.check_skip_intro),
            skip_bink: SkipBink::from_index(combo_get(self.combo_skip_bink)),
            no_advisor: is_checked(self.check_no_advisor),
            no_mods: is_checked(self.check_no_mods),
            map_mouse: MapMouseMode::from_index(combo_get(self.combo_map_mouse)),
            map_wheel_invert: is_checked(self.check_map_wheel_invert),
            flight_mouse: is_checked(self.check_flight_mouse),
            prompts_mode: PromptsMode::from_index(combo_get(self.combo_prompts)),
            hdr: is_checked(self.check_hdr),
            hdr_max_nits: HDR_MAX_NITS_PRESETS
                .get(hdr_nits_idx)
                .map_or(0, |(v, _)| *v),
            hdr_paper_white: HDR_PAPER_WHITE_PRESETS
                .get(hdr_pw_idx)
                .map_or(0, |(v, _)| *v),
            hud_placement: HudPlacement::from_index(combo_get(self.combo_hud_placement)),
            hud_scale: combo_get(self.combo_hud_scale) as u32,
            ds_triggers: DsTriggersMode::from_index(combo_get(self.combo_ds_triggers)),
            ds_trigger_strength: DsTriggerStrength::from_index(combo_get(
                self.combo_ds_trigger_strength,
            )),
            ds_lightbar: DsLightbarMode::from_index(combo_get(self.combo_ds_lightbar)),
            ds_player_leds: DsPlayerLedsMode::from_index(combo_get(self.combo_ds_player_leds)),
            ds_haptics: DsHapticsMode::from_index(combo_get(self.combo_ds_haptics)),
            ds_touchpad: DsTouchpadMode::from_index(combo_get(self.combo_ds_touchpad)),
            hw_rt: is_checked(self.check_hw_rt),
            dlss_rr: is_checked(self.check_dlss_rr),
            dlss_rr_preset: DlssRrPreset::from_index(combo_get(self.combo_dlss_rr_preset)),
            dlss_keep_sr: is_checked(self.check_dlss_keep_sr),
            sharpen_pct: SHARPEN_PRESETS
                .get(sharp_idx)
                .map_or(0, |(v, _)| *v),
            sharpen_mode: SharpenMode::from_index(combo_get(self.combo_sharpen_mode)),
            mip_bias: MipBiasMode::from_index(combo_get(self.combo_mip_bias)),
            reflex: ReflexMode::from_index(combo_get(self.combo_reflex)),
            vsync: is_checked(self.check_vsync),
            ultrawide: is_checked(self.check_ultrawide),
            weather_fix: is_checked(self.check_weather_fix),
            depth_of_field: is_checked(self.check_dof),
            vignette: is_checked(self.check_vignette),
            aim_vignette: is_checked(self.check_aim_vignette),
            dark_edges: is_checked(self.check_dark_edges),
            heat_haze: is_checked(self.check_heat_haze),
            motion_blur: is_checked(self.check_motion_blur),
            motion_blur_scale_pct: MOTION_BLUR_SCALE_PRESETS
                .get(mbs_idx)
                .map_or(100, |(v, _)| *v),
            draw_scale_pct: DRAW_SCALE_PRESETS
                .get(draw_idx)
                .map_or(100, |(v, _)| *v),
            crowd_density_pct: DENSITY_PRESETS
                .get(crowd_idx)
                .map_or(100, |(v, _)| *v),
            traffic_density_pct: DENSITY_PRESETS
                .get(traffic_idx)
                .map_or(100, |(v, _)| *v),
            live_frame_rate: LIVE_FRAME_RATE_PRESETS
                .get(live_fps_idx)
                .map_or(0, |(v, _)| *v),
            game_language: GAME_LANGUAGE_PRESETS
                .get(lang_idx)
                .map_or("", |(v, _)| *v)
                .to_owned(),
            audio_async: is_checked(self.check_audio_async),
            audio_buffer_ms: AUDIO_BUFFER_MS_PRESETS
                .get(abuf_idx)
                .map_or(DEFAULT_AUDIO_BUFFER_MS, |(v, _)| *v),
            denormals_ftz: is_checked(self.check_denormals),
            inflate_cache_mb: INFLATE_CACHE_MB_PRESETS
                .get(inflate_idx)
                .map_or("", |(v, _)| *v)
                .to_owned(),
            dstorage_cache_gb: DSTORAGE_CACHE_GB_PRESETS
                .get(dstore_idx)
                .map_or(0, |(v, _)| *v),
            mesh_exact: is_checked(self.check_mesh_exact),
            cull_first: is_checked(self.check_cull_first),
            driver_cache_trim: is_checked(self.check_driver_cache_trim),
            hitch_ms: get_text(self.edit_hitch_ms)
                .trim()
                .parse()
                .unwrap_or(DEFAULT_HITCH_MS),
            stall_s: get_text(self.edit_stall_s)
                .trim()
                .parse()
                .unwrap_or(DEFAULT_STALL_S),
            skip_nvprofile_prompt: is_checked(self.check_skip_nvprofile_prompt),
            mouse_raw_thread: is_checked(self.check_mouse_raw_thread),
            keep_turn_limit: is_checked(self.check_keep_turn_limit),
            native_actions: is_checked(self.check_native_actions),
            menu_mouse: is_checked(self.check_menu_mouse),
            hide_pad_cursor: is_checked(self.check_hide_pad_cursor),
            perf_overlay: PerfOverlayMode::from_index(combo_get(self.combo_perf_overlay)),
            overlay_theme: OverlayTheme::from_index(combo_get(self.combo_overlay_theme)),
            pipeline_banner: PipelineBannerMode::from_index(combo_get(self.combo_pipeline_banner)),
            film_grain: is_checked(self.check_film_grain),
            lens_flares: is_checked(self.check_lens_flares),
            fov_third_on_foot: fov_val(self.combo_fov_3p_foot),
            fov_third_vehicle: fov_val(self.combo_fov_3p_veh),
            fov_first_on_foot: fov_val(self.combo_fov_1p_foot),
            fov_first_vehicle: fov_val(self.combo_fov_1p_veh),
            panel_scale: PANEL_SCALE_PRESETS
                .get(panel_scale_idx)
                .map_or(100, |(v, _)| *v),
            smooth_steering_ms: SMOOTH_STEERING_PRESETS
                .get(smooth_idx)
                .map_or(0, |(v, _)| *v),
            even_pacing: is_checked(self.check_even_pacing),
            committed_rt_placed: is_checked(self.check_committed_rt_placed),
            record_priority: RecordPriorityMode::from_index(combo_get(self.combo_record_priority)),
            parachute_guard: is_checked(self.check_parachute_guard),
            crash_dump: CrashDumpMode::from_index(combo_get(self.combo_crash_dump)),
            safe_mode: is_checked(self.check_safe_mode),
        }
    }

    fn refresh_title_stats(&self) {
        let title_stats = stats::read_title_stats(&crash_diag::default_data_dir());
        let ver = version_string();
        if let Some(summary) = title_stats.format_summary() {
            set_text(
                self.label_status_version,
                &format!("Версия: {ver}   |   {summary}"),
            );
            set_text(
                self.label_title_stats,
                &format!("Статистика (7952987A): {summary}"),
            );
        } else {
            set_text(self.label_status_version, &format!("Версия: {ver}"));
            set_text(
                self.label_title_stats,
                "Статистика (7952987A): время в игре и достижения появятся после первого запуска.",
            );
        }
    }

    fn write_live_now(&mut self, hwnd: HWND, show_errors: bool) {
        let cfg = self.read_config();
        let dir = find_victory_exe(&self.launcher_dir)
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| self.launcher_dir.clone());
        match live::write_all(&dir, &cfg.to_live_settings()) {
            Ok(()) => self.refresh_status(Some(&format!(
                "Live: изменения применены в {}",
                live::live_file(&dir).display()
            ))),
            Err(e) => {
                if show_errors {
                    msg_box(hwnd, "Live-канал", &e, MB_OK | MB_ICONERROR);
                } else {
                    self.refresh_status(None);
                }
            }
        }
    }

    fn refresh_status(&mut self, banner: Option<&str>) {
        let cfg = self.read_config();
        let sl_path = if cfg.streamline_dir.is_empty() {
            self.launcher_dir.join("streamline")
        } else {
            PathBuf::from(&cfg.streamline_dir)
        };
        let sl = inspect_streamline(&sl_path);
        self.sl_ok = sl.ready_for_dlss();
        set_text(self.label_sl_status, &sl.summary());

        let main_line = if let Some(msg) = banner {
            msg.to_owned()
        } else {
            let game_status = match find_game_exe(Path::new(&cfg.game_dir)) {
                Some(p) => format!(
                    "Игра: {} (OK)",
                    p.file_name().unwrap_or_default().to_string_lossy()
                ),
                None => "Игра: не найдена (укажите папку с game_scarlett_master.exe)".to_owned(),
            };
            let runtime_status = match find_victory_exe(&self.launcher_dir) {
                Some(p) => format!(
                    "Рантайм: {}",
                    p.file_name().unwrap_or_default().to_string_lossy()
                ),
                None => "Рантайм: victory.exe не найден!".to_owned(),
            };
            format!("{game_status}   |   {runtime_status}")
        };
        set_text(self.label_status_main, &main_line);

        let rt = match (cfg.full_rt, cfg.hw_rt) {
            (true, true) => "Full RT+HWRT",
            (true, false) => "Full RT",
            (false, _) => "No RT",
        };
        let hdr_tag = if cfg.hdr { " | HDR" } else { "" };
        let upscaler = match cfg.fsr_upscale {
            FsrUpscaleMode::On => {
                format!("FSR: {}", cfg.dlss_mode.env_value().unwrap_or("quality"))
            }
            FsrUpscaleMode::Auto => format!(
                "DLSS/FSR: {}",
                cfg.dlss_mode.env_value().unwrap_or("quality")
            ),
            FsrUpscaleMode::Off => format!("DLSS: {}", cfg.dlss_mode.env_value().unwrap_or("off")),
        };
        let fg = cfg.framegen.short_label();
        let threads = detected_logical_threads();
        let (under, land, thin) = cpu_thread_budget(threads);
        let w5a = if cfg.host_float { "5A:Float" } else { "5A:Safe" };
        let w4 = cfg.wave4_enabled_count();
        let safe_tag = if cfg.safe_mode { " | SAFE" } else { "" };
        let hint = format!(
            "{}{}{} | {} | FG: {} | CPU {}T (U{}/L{}/T{}) | {} | Волна 4: {} вкл",
            rt, hdr_tag, safe_tag, upscaler, fg, threads, under, land, thin, w5a, w4
        );
        set_text(self.label_status_hint, &hint);
    }

    fn handle_command(&mut self, hwnd: HWND, id: i32, notify: u16) {
        if self.populating {
            return;
        }
        match id {
            ID_GAME_BROWSE => {
                let cur = get_text(self.edit_game);
                if let Some(dir) = pick_folder(
                    hwnd,
                    "Выберите папку с игрой (содержащую game_scarlett_master.exe)",
                    &cur,
                ) {
                    set_text(self.edit_game, &dir);
                    self.refresh_status(None);
                }
            }
            ID_SL_BROWSE => {
                let cur = get_text(self.edit_sl);
                if let Some(dir) = pick_folder(
                    hwnd,
                    "Выберите папку NVIDIA Streamline SDK (корень или bin\\x64 с sl.interposer.dll)",
                    &cur,
                ) {
                    let st = inspect_streamline(Path::new(&dir));
                    let chosen = st
                        .resolved_dir
                        .as_ref()
                        .map_or(dir, |p| p.to_string_lossy().into_owned());
                    set_text(self.edit_sl, &chosen);
                    if st.ready_for_dlss() && combo_get(self.combo_dlss) == DlssMode::Off.index() {
                        combo_set(self.combo_dlss, DlssMode::Quality.index());
                    }
                    self.refresh_status(None);
                }
            }
            ID_SL_DOWNLOAD => {
                open_url(hwnd, STREAMLINE_RELEASE_URL);
                self.refresh_status(Some(
                    "Открыта страница NVIDIA Streamline SDK (скачайте streamline-sdk-v2.14.16.zip и укажите bin\\x64).",
                ));
            }
            ID_CACHE_BROWSE => {
                let cur = get_text(self.edit_cache);
                if let Some(dir) =
                    pick_folder(hwnd, "Выберите папку для кеша шейдеров и образов", &cur)
                {
                    set_text(self.edit_cache, &dir);
                    self.refresh_status(None);
                }
            }
            ID_AFTERMATH_BROWSE => {
                let cur = get_text(self.edit_aftermath);
                if let Some(dir) = pick_folder(
                    hwnd,
                    "Выберите папку для дампов NVIDIA Aftermath (пусто = выкл)",
                    &cur,
                ) {
                    set_text(self.edit_aftermath, &dir);
                    self.refresh_status(None);
                }
            }
            ID_AFTERMATH_PATH_BROWSE => {
                let cur = get_text(self.edit_aftermath_path);
                if let Some(dir) = pick_folder(
                    hwnd,
                    "Выберите папку с GFSDK_Aftermath_Lib.x64.dll (пусто = рядом с exe)",
                    &cur,
                ) {
                    set_text(self.edit_aftermath_path, &dir);
                    self.refresh_status(None);
                }
            }
            ID_BTN_NV_SHOW => {
                let cfg = self.read_config();
                match runner::run_nv_profile(&cfg, &self.launcher_dir, NvProfileAction::Show) {
                    Ok(msg) => self.refresh_status(Some(&msg)),
                    Err(e) => {
                        msg_box(hwnd, "NVIDIA shader heap (nv-profile)", &e, MB_OK | MB_ICONERROR);
                    }
                }
            }
            ID_BTN_NV_1024 | ID_BTN_NV_2048 => {
                let mb = if id == ID_BTN_NV_1024 { 1024 } else { 2048 };
                let question = format!(
                    "Установить размер NVIDIA shader heap {mb} МБ (профиль «VIctory (shader heap)»)?\n\nЭто первый recommended fix для 0x887A0005 (Device Lost) на NVIDIA: 1024 МБ для 8–10 ГБ карт, 2048 МБ для 16 ГБ+.\n\nВНИМАНИЕ: нужен запуск от администратора (будет запрос UAC). Изменение обратимо кнопкой «Снять профиль»."
                );
                if msg_box(
                    hwnd,
                    "NVIDIA shader heap",
                    &question,
                    MB_YESNO | MB_ICONWARNING,
                ) == IDYES
                {
                    let cfg = self.read_config();
                    match runner::run_nv_profile(
                        &cfg,
                        &self.launcher_dir,
                        NvProfileAction::Apply(mb),
                    ) {
                        Ok(msg) => self.refresh_status(Some(&msg)),
                        Err(e) => {
                            msg_box(
                                hwnd,
                                "NVIDIA shader heap (nv-profile)",
                                &e,
                                MB_OK | MB_ICONERROR,
                            );
                        }
                    }
                }
            }
            ID_BTN_NV_REMOVE => {
                let question = "Снять профиль «VIctory (shader heap)» и вернуть драйверный дефолт (512 МБ)?\n\nВНИМАНИЕ: нужен запуск от администратора (будет запрос UAC).";
                if msg_box(
                    hwnd,
                    "NVIDIA shader heap",
                    question,
                    MB_YESNO | MB_ICONWARNING,
                ) == IDYES
                {
                    let cfg = self.read_config();
                    match runner::run_nv_profile(&cfg, &self.launcher_dir, NvProfileAction::Remove)
                    {
                        Ok(msg) => self.refresh_status(Some(&msg)),
                        Err(e) => {
                            msg_box(
                                hwnd,
                                "NVIDIA shader heap (nv-profile)",
                                &e,
                                MB_OK | MB_ICONERROR,
                            );
                        }
                    }
                }
            }
            ID_BTN_TDR_10 => {
                let question = "Установить таймаут GPU Windows (TdrDelay / TdrDdiDelay) на 10 секунд?\n\n\
                                Это защищает от ложных сбросов видеодрайвера (0x887A0005) на тяжёлых кадрах (по умолчанию в Windows 2 с).\n\n\
                                ВНИМАНИЕ: нужен запуск от администратора (UAC) и перезагрузка ПК для вступления в силу. Обратимо командой «victory.exe tdr --reset».";
                if msg_box(hwnd, "Таймаут GPU (TDR 10с)", question, MB_YESNO | MB_ICONWARNING)
                    == IDYES
                {
                    match runner::run_tdr_delay(&self.launcher_dir, 10) {
                        Ok(msg) => self.refresh_status(Some(&msg)),
                        Err(e) => {
                            msg_box(hwnd, "Таймаут GPU (TDR 10с)", &e, MB_OK | MB_ICONERROR);
                        }
                    }
                }
            }
            ID_BTN_PC_CHECK => {
                let cfg = self.read_config();
                let report = pc_check::run_pc_health_report(&cfg, &self.launcher_dir);
                let summary = report.status_summary();
                self.refresh_status(Some(&summary));
                let icon = match report.worst {
                    CheckStatus::Bad => MB_ICONERROR,
                    CheckStatus::Warn => MB_ICONWARNING,
                    CheckStatus::Ok | CheckStatus::Info => MB_ICONINFORMATION,
                };
                msg_box(hwnd, "Проверка ПК", &report.format_text(), MB_OK | icon);
            }
            ID_BTN_LIVE_DETAIL | ID_BTN_LIVE_APPLY => {
                self.write_live_now(hwnd, true);
            }
            ID_BTN_IMPORT_SAVES => {
                let dest = crash_diag::default_data_dir();
                let suggested = save_import::suggest_import_dir(&dest);
                let initial = suggested
                    .as_ref()
                    .map(|(p, _)| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let prompt = if let Some((ref dir, slots)) = suggested {
                    format!(
                        "Выберите папку сохранений (найдены сохранения: {} — {slots} слот.)",
                        dir.display()
                    )
                } else {
                    "Выберите папку data или 7952987A с сохранениями (larp / VODKA)".to_owned()
                };
                if let Some(picked) = pick_folder(hwnd, &prompt, &initial) {
                    let source = save_import::resolve_picked_data_dir(Path::new(&picked));
                    let question = format!(
                        "Импортировать сохранения из:\n{}\n\nв папку VIctory:\n{}\n\nТекущие сохранения VIctory (если есть) будут сохранены в резервную копию saves-backup-<время>.",
                        source.display(),
                        dest.display()
                    );
                    if msg_box(
                        hwnd,
                        "Импорт сохранений",
                        &question,
                        MB_YESNO | MB_ICONQUESTION,
                    ) == IDYES
                    {
                        match save_import::import_saves(&source, &dest) {
                            Ok(msg) => {
                                self.refresh_status(Some("Сохранения успешно импортированы."));
                                msg_box(
                                    hwnd,
                                    "Импорт сохранений",
                                    &msg,
                                    MB_OK | MB_ICONINFORMATION,
                                );
                            }
                            Err(e) => {
                                msg_box(hwnd, "Импорт сохранений", &e, MB_OK | MB_ICONERROR);
                            }
                        }
                    }
                }
            }
            ID_BTN_ZIP_LOGS => match runner::run_zip_logs(&self.launcher_dir) {
                Ok(msg) => self.refresh_status(Some(&msg)),
                Err(e) => {
                    msg_box(hwnd, "Логи", &e, MB_OK | MB_ICONERROR);
                }
            },
            ID_BTN_SAVE => {
                let cfg = self.read_config();
                match cfg.save_to(&self.config_path) {
                    Ok(()) => {
                        let msg = format!("Настройки сохранены в {}", self.config_path.display());
                        self.refresh_status(Some(&msg));
                    }
                    Err(e) => {
                        msg_box(hwnd, "Ошибка сохранения", &e, MB_OK | MB_ICONERROR);
                    }
                }
            }
            ID_BTN_RESET => {
                let cur_game = get_text(self.edit_game);
                let cur_sl = get_text(self.edit_sl);
                let mut defaults = LauncherConfig::with_autodetect(&self.launcher_dir);
                if !cur_game.trim().is_empty() {
                    defaults.game_dir = cur_game;
                }
                if !cur_sl.trim().is_empty() {
                    defaults.streamline_dir = cur_sl;
                }
                self.apply_config(&defaults);
                self.refresh_status(Some(
                    "Настройки сброшены к оптимальным параметрам Мега-пака (Волны 1–5A).",
                ));
            }
            ID_BTN_CHECK_DLSS => {
                let cfg = self.read_config();
                let _ = cfg.save_to(&self.config_path);
                match runner::run_upscaler_check(&cfg, &self.launcher_dir) {
                    Ok(msg) => self.refresh_status(Some(&msg)),
                    Err(e) => {
                        msg_box(hwnd, "Проверка DLSS", &e, MB_OK | MB_ICONERROR);
                    }
                }
            }
            ID_BTN_CLEAN_CACHE => {
                let cfg = self.read_config();
                match runner::run_caches_command(&cfg, &self.launcher_dir, false) {
                    Ok(report) if report.total_count == 0 => {
                        let msg = format!(
                            "Старых кэшей шейдеров не найдено (активный штамп: {}).",
                            report.current_stamp
                        );
                        self.refresh_status(Some(&msg));
                        msg_box(hwnd, "Очистка кэша", &msg, MB_OK | MB_ICONINFORMATION);
                    }
                    Ok(report) => {
                        let mb = report.total_bytes as f64 / (1024.0 * 1024.0);
                        let question = format!(
                            "Найдено устаревших папок/файлов кэша других сборок: {} шт. ({mb:.1} МБ).\n\nАктивный кэш ({}), пайплайны, пропатченные образы и сохранения НЕ затрагиваются.\n\nУдалить устаревшие кэши?",
                            report.total_count, report.current_stamp
                        );
                        if msg_box(hwnd, "Очистить старый кэш шейдеров", &question, MB_YESNO | MB_ICONINFORMATION) == IDYES {
                            match runner::run_caches_command(&cfg, &self.launcher_dir, true) {
                                Ok(done) => {
                                    let freed = done.deleted_bytes as f64 / (1024.0 * 1024.0);
                                    let msg = format!(
                                        "Удалено {} устаревших элементов кэша ({freed:.1} МБ освобождено).",
                                        done.deleted_count
                                    );
                                    self.refresh_status(Some(&msg));
                                }
                                Err(e) => {
                                    msg_box(hwnd, "Ошибка очистки кэша", &e, MB_OK | MB_ICONERROR);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        msg_box(hwnd, "Очистка кэша", &e, MB_OK | MB_ICONERROR);
                    }
                }
            }
            ID_BTN_LAUNCH => {
                let cfg = self.read_config();
                if let Err(e) = cfg.save_to(&self.config_path) {
                    msg_box(hwnd, "Ошибка сохранения", &e, MB_OK | MB_ICONWARNING);
                }
                let hw_facts = pc_check::query_hardware_facts();
                if let Some(pf_warn) = pc_check::check_pagefile_live(hw_facts.ram_gb).prelaunch_warning()
                    && msg_box(
                        hwnd,
                        "Предупреждение: файл подкачки Windows",
                        &pf_warn,
                        MB_YESNO | MB_ICONWARNING,
                    ) != IDYES
                {
                    return;
                }
                if !cfg.skip_nvprofile_prompt
                    && runner::check_nv_profile(&self.launcher_dir) == NvProfileCheck::NeedsSetup
                {
                    let rec_mb = pc_check::recommended_nv_heap_mb(hw_facts.vram_gb);
                    let nv_prompt = format!(
                        "Для видеокарты NVIDIA не увеличен размер shader heap (по умолчанию 512 МБ).\n\n\
                         Рекомендуется применить профиль «VIctory (shader heap) = {rec_mb} МБ» (первый fix от 0x887A0005).\n\n\
                         • «Да» — применить {rec_mb} МБ через запрос администратора (UAC) и запустить игру\n\
                         • «Нет» — запустить игру без изменения драйвера\n\
                         • «Отмена» — вернуться в лаунчер"
                    );
                    match msg_box(
                        hwnd,
                        "NVIDIA shader heap (nv-profile)",
                        &nv_prompt,
                        MB_YESNOCANCEL | MB_ICONWARNING,
                    ) {
                        IDYES => {
                            if let Err(e) = runner::run_nv_profile(
                                &cfg,
                                &self.launcher_dir,
                                NvProfileAction::Apply(rec_mb),
                            ) {
                                msg_box(
                                    hwnd,
                                    "NVIDIA shader heap (nv-profile)",
                                    &e,
                                    MB_OK | MB_ICONWARNING,
                                );
                            }
                        }
                        IDNO => {}
                        _ => return,
                    }
                }
                let wants_dlss = (cfg.dlss_mode.is_on() || cfg.dlss_rr)
                    && cfg.fsr_upscale != FsrUpscaleMode::On;
                let wants_dlss_fg = cfg.framegen.is_dlss();
                if wants_dlss || wants_dlss_fg {
                    let sl_path = if cfg.streamline_dir.is_empty() {
                        self.launcher_dir.join("streamline")
                    } else {
                        PathBuf::from(&cfg.streamline_dir)
                    };
                    let st = inspect_streamline(&sl_path);
                    let missing_dlss = wants_dlss
                        && cfg.fsr_upscale == FsrUpscaleMode::Off
                        && !st.ready_for_dlss();
                    let missing_fg = wants_dlss_fg && !st.ready_for_framegen();
                    if missing_dlss || missing_fg {
                        let answer = msg_box(
                            hwnd,
                            "NVIDIA Streamline SDK не найден",
                            "Включён DLSS или DLSS Frame Generation, но в указанной папке не найдены DLL NVIDIA Streamline (sl.interposer.dll, sl.dlss.dll, sl.dlss_g.dll).\n\nИгра всё равно сможет запуститься со штатным апскейлером (soft-fallback).\n\nНажмите «Да», чтобы запустить сейчас, или «Нет», чтобы указать папку Streamline SDK.",
                            MB_YESNO | MB_ICONWARNING,
                        );
                        if answer != IDYES {
                            return;
                        }
                    }
                }
                if wants_dlss_fg && hags_enabled() == Some(false) {
                    let answer = msg_box(
                        hwnd,
                        "HAGS отключён в Windows — Frame Generation не заработает",
                        "Включён DLSS Frame Generation, но в Windows отключено «Планирование графического процессора с аппаратным ускорением» (HAGS).\n\nNVIDIA Streamline автоматически отключит генератор кадров, пока HAGS не включён:\nПараметры Windows -> Система -> Дисплей -> Настройки графики -> включить HAGS -> перезагрузить ПК.\n\nНажмите «Да», чтобы запустить сейчас (только с DLSS без генератора кадров), или «Нет», чтобы вернуться.",
                        MB_YESNO | MB_ICONWARNING,
                    );
                    if answer != IDYES {
                        return;
                    }
                }
                if cfg.framegen.is_on() && !cfg.thin_lists {
                    msg_box(
                        hwnd,
                        "Frame Generation",
                        "Для Frame Generation рекомендуется оставить включённой асинхронную очередь (THIN=1 или ASYNC_SUBMIT=1). Лаунчер автоматически включит VICTORY_ASYNC_SUBMIT=1.",
                        MB_OK | MB_ICONINFORMATION,
                    );
                }
                let hwnd_raw = hwnd as usize;
                match runner::launch_game_watched(&cfg, &self.launcher_dir, move |diag| {
                    match diag {
                        Some(diag) => {
                            let boxed = Box::into_raw(Box::new(diag));
                            // SAFETY: `hwnd_raw` is the launcher's top-level window; if the window was
                            // already closed, `PostMessageW` returns 0 and we reclaim the boxed payload.
                            let posted = unsafe {
                                PostMessageW(hwnd_raw as HWND, WM_GAME_CRASH, 0, boxed as LPARAM)
                            };
                            if posted == 0 {
                                // SAFETY: message was not queued, so ownership never transferred.
                                unsafe { drop(Box::from_raw(boxed)) };
                            }
                        }
                        None => {
                            // SAFETY: notifies launcher to refresh playtime/achievements on clean exit.
                            unsafe {
                                PostMessageW(hwnd_raw as HWND, WM_GAME_EXIT, 0, 0);
                            }
                        }
                    }
                }) {
                    Ok(msg) => self.refresh_status(Some(&msg)),
                    Err(e) => {
                        msg_box(hwnd, "Ошибка запуска", &e, MB_OK | MB_ICONERROR);
                    }
                }
            }
            ID_GAME_EDIT | ID_SL_EDIT | ID_CACHE_EDIT | ID_AFTERMATH_EDIT
            | ID_AFTERMATH_PATH_EDIT | ID_LEAVE_OUT_EDIT | ID_HOST_RAM_FLOOR_EDIT
            | ID_WAIT_SPIN_EDIT | ID_HITCH_MS_EDIT | ID_STALL_S_EDIT
                if notify == EN_CHANGE as u16 =>
            {
                self.refresh_status(None);
            }
            ID_RES_COMBO if notify == CBN_SELCHANGE as u16 => {
                // #933: selecting 3440x1440 automatically enables Ultrawide (checkbox stays in sync).
                if ResolutionPreset::from_index(combo_get(self.combo_res))
                    == ResolutionPreset::R3440x1440
                {
                    set_checked(self.check_ultrawide, true);
                }
                self.refresh_status(None);
            }
            // Live combos write `live.toml` immediately so a running game picks them up in <=0.5 s.
            ID_MOTION_BLUR_SCALE_COMBO | ID_FOV_3P_FOOT_COMBO | ID_FOV_3P_VEH_COMBO
            | ID_FOV_1P_FOOT_COMBO | ID_FOV_1P_VEH_COMBO | ID_TEXTURE_DETAIL_COMBO
            | ID_DRAW_SCALE_COMBO | ID_CROWD_DENSITY_COMBO | ID_TRAFFIC_DENSITY_COMBO
            | ID_LIVE_FPS_COMBO | ID_SMOOTH_STEERING_COMBO | ID_PANEL_SCALE_COMBO
                if notify == CBN_SELCHANGE as u16 =>
            {
                self.write_live_now(hwnd, false);
            }
            ID_CONSOLE_COMBO | ID_DISPLAY_COMBO | ID_FPS_COMBO | ID_DLSS_COMBO
            | ID_DLSS_PRESET_COMBO | ID_FSR_UPSCALE_COMBO | ID_FRAMEGEN_COMBO
            | ID_DLSS_RR_PRESET_COMBO | ID_SHARPEN_COMBO | ID_SHARPEN_MODE_COMBO
            | ID_MIP_BIAS_COMBO | ID_REFLEX_COMBO | ID_AMBIENT_COMBO | ID_AMBIENT_AIR_COMBO
            | ID_CARDWIN_COMBO | ID_UPQ_COMBO | ID_LAZY_COMBO | ID_NARROW_UAV_COMBO
            | ID_PLACED_WAIT_COMBO | ID_RESIDENCY_COMBO | ID_GAME_LANGUAGE_COMBO
            | ID_AUDIO_BUFFER_MS_COMBO | ID_KEPT_MIPS_COMBO | ID_INFLATE_CACHE_COMBO
            | ID_DSTORAGE_CACHE_COMBO | ID_PRELOAD_THREADS_COMBO | ID_HOLD_PRIORITY_COMBO
            | ID_WARM_MANIFEST_COMBO | ID_SHADOW_REPLACE_COMBO | ID_CRASH_DUMP_COMBO
            | ID_DESCRIPTOR_STRIPES_COMBO | ID_RECORD_PRIORITY_COMBO | ID_MOUSE_CAMERA_COMBO
            | ID_AUTO_CENTER_COMBO | ID_ADS_SENS_COMBO | ID_EXPOSURE_COMBO | ID_DARK_TITLE_COMBO
            | ID_SKIP_BINK_COMBO | ID_MAP_MOUSE_COMBO | ID_PROMPTS_COMBO | ID_HDR_MAX_NITS_COMBO
            | ID_HDR_PAPER_WHITE_COMBO | ID_PERF_OVERLAY_COMBO | ID_OVERLAY_THEME_COMBO
            | ID_PIPELINE_BANNER_COMBO | ID_HUD_PLACEMENT_COMBO | ID_HUD_SCALE_COMBO
            | ID_DS_TRIGGERS_COMBO | ID_DS_TRIGGER_STRENGTH_COMBO | ID_DS_LIGHTBAR_COMBO
            | ID_DS_PLAYER_LEDS_COMBO | ID_DS_HAPTICS_COMBO | ID_DS_TOUCHPAD_COMBO
                if notify == CBN_SELCHANGE as u16 =>
            {
                self.refresh_status(None);
            }
            // Live checkboxes write `live.toml` immediately.
            ID_VIGNETTE_CHECK | ID_FILM_GRAIN_CHECK | ID_LENS_FLARES_CHECK
            | ID_MOTION_BLUR_CHECK => {
                self.write_live_now(hwnd, false);
            }
            ID_FIT_BARS_CHECK | ID_RAW_KEYS_CHECK | ID_DLSS_RR_CHECK | ID_DLSS_KEEP_SR_CHECK
            | ID_VSYNC_CHECK | ID_ULTRAWIDE_CHECK | ID_RT_CHECK | ID_HAIR_CHECK
            | ID_TEXGUARD_CHECK | ID_WEATHER_FIX_CHECK | ID_DOF_CHECK
            | ID_AIM_VIGNETTE_CHECK | ID_DARK_EDGES_CHECK | ID_HEAT_HAZE_CHECK
            | ID_WCNOBACK_CHECK | ID_EARLYDEPTH_CHECK | ID_THIN_CHECK
            | ID_ALLMIPS_CHECK | ID_ALIAS_VIEW_CHECK | ID_UNIFIED_BACK_CHECK | ID_BVH_STUB_CHECK
            | ID_RT_SKIP_CONST_GI_CHECK | ID_SKIP_DEFRAG_CHECK | ID_HOST_FLOAT_CHECK
            | ID_LDS_LOCKSTEP_CHECK | ID_MESH_ONE_DIM_CHECK | ID_MESH_EXACT_CHECK
            | ID_CULL_FIRST_CHECK | ID_DRIVER_CACHE_TRIM_CHECK | ID_HW_RT_CHECK
            | ID_W4_LAND_CAPTURE | ID_W4_PRESENT_ASIDE | ID_W4_GPU_DETILE | ID_W4_POOLED_BUFFERS
            | ID_W4_TEXTURE_PARTIAL | ID_W4_TABLE_DEDUPE | ID_W4_OCCLUSION_QUERIES
            | ID_W4_VIEW_REPOINT | ID_W4_WINDOWS_TILED | ID_W4_LAZY_TWINS | ID_AUDIO_ASYNC_CHECK
            | ID_DENORMALS_CHECK | ID_PROFLOG_CHECK | ID_STACKS_AT_KILL_CHECK
            | ID_TITLE_WATCHDOG_OFF_CHECK | ID_AGILITY_SYSTEM_CHECK | ID_BYTE_VIEWS_CHECK
            | ID_SKIP_NVPROFILE_PROMPT_CHECK | ID_SAFE_MODE_CHECK | ID_CVV_CHECK
            | ID_RESIDENCY_TIERS_CHECK | ID_AUDIO_LOCK_CHECK | ID_FG_PACE_CHECK
            | ID_COMMITTED_RT_PLACED_CHECK | ID_KEEP_DRAWN_CHECK | ID_QUAD_WAIT_CHECK
            | ID_QUAD_PREWARM_CHECK | ID_LOOP_REPORT_CHECK | ID_STATE_POOL_CHECK
            | ID_SKIP_UNTOUCHED_CHECK | ID_VIEW_MIRROR_CHECK | ID_RELEASE_HELD_CHECK
            | ID_EVEN_PACING_CHECK | ID_PARACHUTE_GUARD_CHECK
            | ID_FIRST_PERSON_CHECK | ID_KEYBOARD_DRIVING_CHECK | ID_LMB_MELEE_CHECK
            | ID_NO_TEARING_CHECK | ID_SKIP_INTRO_CHECK | ID_NO_ADVISOR_CHECK | ID_NO_MODS_CHECK
            | ID_MAP_WHEEL_INVERT_CHECK | ID_FLIGHT_MOUSE_CHECK | ID_MOUSE_RAW_THREAD_CHECK
            | ID_KEEP_TURN_LIMIT_CHECK | ID_NATIVE_ACTIONS_CHECK | ID_MENU_MOUSE_CHECK
            | ID_HIDE_PAD_CURSOR_CHECK | ID_HDR_CHECK =>
            {
                self.refresh_status(None);
            }
            _ => {}
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_GAME_EXIT => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWL_USERDATA) } as *mut AppState;
            if !ptr.is_null() {
                let state = unsafe { &mut *ptr };
                state.refresh_title_stats();
            }
            0
        }
        WM_GAME_CRASH => {
            if lparam != 0 {
                // SAFETY: `lparam` was created by `Box::into_raw(Box::new(diag))` in `ID_BTN_LAUNCH`.
                let diag = unsafe { Box::from_raw(lparam as *mut CrashDiagnosis) };
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWL_USERDATA) } as *mut AppState;
                if !ptr.is_null() {
                    let state = unsafe { &mut *ptr };
                    state.refresh_title_stats();
                    state.refresh_status(Some(&diag.status_line()));
                    let body = format!(
                        "{}\n\nОткрыть папку с логами и собрать zip-архив для диагностики?",
                        diag.summary
                    );
                    if msg_box(
                        hwnd,
                        "Диагностика завершения игры",
                        &body,
                        MB_YESNO | MB_ICONERROR,
                    ) == IDYES
                    {
                        match runner::run_zip_logs(&state.launcher_dir) {
                            Ok(msg) => state.refresh_status(Some(&msg)),
                            Err(e) => {
                                msg_box(hwnd, "Сбор логов", &e, MB_OK | MB_ICONWARNING);
                            }
                        }
                        if diag.logs_dir.exists() {
                            open_url(hwnd, &diag.logs_dir.to_string_lossy());
                        }
                    }
                }
            }
            0
        }
        WM_COMMAND => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWL_USERDATA) } as *mut AppState;
            if !ptr.is_null() {
                let id = (wparam & 0xFFFF) as i32;
                let notify = ((wparam >> 16) & 0xFFFF) as u16;
                unsafe { (*ptr).handle_command(hwnd, id, notify) };
            }
            0
        }
        WM_NOTIFY => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWL_USERDATA) } as *mut AppState;
            if !ptr.is_null() && lparam != 0 {
                // SAFETY: `lparam` points to an `NMHDR` for `WM_NOTIFY`.
                let hdr = unsafe { &*(lparam as *const NMHDR) };
                if hdr.idFrom == ID_TAB_MAIN as usize && hdr.code == TCN_SELCHANGE {
                    let sel = unsafe { SendMessageW((*ptr).tab_ctrl, TCM_GETCURSEL, 0, 0) };
                    if sel >= 0 {
                        unsafe { (*ptr).switch_tab(hwnd, sel as usize) };
                    }
                }
            }
            0
        }
        WM_CTLCOLORSTATIC => {
            let hdc = wparam as windows_sys::Win32::Graphics::Gdi::HDC;
            let ctrl = lparam as HWND;
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWL_USERDATA) } as *const AppState;
            unsafe {
                SetBkMode(hdc, TRANSPARENT as i32);
                if !ptr.is_null() && ctrl == (*ptr).label_sl_status {
                    let color: COLORREF = if (*ptr).sl_ok {
                        0x0000_7828 // dark green (BGR)
                    } else {
                        0x001E_489B // muted amber/brown (BGR)
                    };
                    SetTextColor(hdc, color);
                }
                let bg = if !ptr.is_null() && (*ptr).is_tab_page_ctrl(ctrl) {
                    COLOR_WINDOW
                } else {
                    COLOR_BTNFACE
                };
                GetSysColorBrush(bg) as LRESULT
            }
        }
        WM_CLOSE => {
            // Auto-save settings on exit so user changes are never lost.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWL_USERDATA) } as *const AppState;
            if !ptr.is_null() {
                let state = unsafe { &*ptr };
                let cfg = state.read_config();
                let _ = cfg.save_to(&state.config_path);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_DESTROY => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWL_USERDATA) } as *mut AppState;
            if !ptr.is_null() {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWL_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                }
            }
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub fn run() {
    let launcher_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let config_path = launcher_dir.join(CONFIG_FILE_NAME);
    let (initial_cfg, loaded_from_file) =
        LauncherConfig::load_or_default(&config_path, &launcher_dir);

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES | ICC_TAB_CLASSES,
        };
        InitCommonControlsEx(&icc);
    }

    let dpi = get_dpi();
    let inst = unsafe { GetModuleHandleW(null()) };
    let class_name = wide("VIctoryLauncherWindow");
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        hInstance: inst,
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        hbrBackground: unsafe { GetSysColorBrush(COLOR_BTNFACE) },
        lpszClassName: class_name.as_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    unsafe { RegisterClassExW(&wc) };

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE;
    let ex_style = WS_EX_CONTROLPARENT;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: s(820, dpi),
        bottom: s(840, dpi),
    };
    unsafe { AdjustWindowRectEx(&mut rect, style, 0, ex_style) };
    let win_w = rect.right - rect.left;
    let win_h = rect.bottom - rect.top;
    let scr_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let scr_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let pos_x = ((scr_w - win_w) / 2).max(20);
    let pos_y = ((scr_h - win_h) / 2).max(10);

    let title = wide(&format!(
        "VIctory Launcher — Мега-пак + VODKA (Win10/11, DLSS/RR/FG, AMD FSR, HWRT) · {}",
        version_string()
    ));
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            pos_x,
            pos_y,
            win_w,
            win_h,
            null_mut(),
            null_mut(),
            inst,
            null(),
        )
    };
    if hwnd.is_null() {
        return;
    }

    let font_normal = make_font(9, false, dpi);
    let font_bold = make_font(9, true, dpi);
    let font_launch = make_font(10, true, dpi);
    let combo_style = CBS_DROPDOWNLIST as u32 | WS_VSCROLL | WS_TABSTOP;

    // Always-visible Group 1: Paths & Streamline SDK
    create_ctrl(hwnd, inst, "BUTTON", "Пути и NVIDIA Streamline SDK", 0, BS_GROUPBOX as u32, 12, 8, 796, 144, 0, font_bold, dpi);
    create_ctrl(hwnd, inst, "STATIC", "Папка игры:", 0, SS_LEFT, 24, 33, 122, 20, 0, font_normal, dpi);
    let edit_game = create_ctrl(hwnd, inst, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 150, 30, 546, 24, ID_GAME_EDIT, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 702, 30, 94, 24, ID_GAME_BROWSE, font_normal, dpi);

    create_ctrl(hwnd, inst, "STATIC", "Streamline SDK:", 0, SS_LEFT, 24, 62, 122, 20, 0, font_normal, dpi);
    let edit_sl = create_ctrl(hwnd, inst, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 150, 59, 446, 24, ID_SL_EDIT, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 602, 59, 94, 24, ID_SL_BROWSE, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Скачать SDK", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 702, 59, 94, 24, ID_SL_DOWNLOAD, font_normal, dpi);
    let label_sl_status = create_ctrl(hwnd, inst, "STATIC", "", 0, SS_LEFT, 150, 86, 646, 18, ID_SL_STATUS, font_normal, dpi);

    create_ctrl(hwnd, inst, "STATIC", "Папка кеша:", 0, SS_LEFT, 24, 113, 122, 20, 0, font_normal, dpi);
    let edit_cache = create_ctrl(hwnd, inst, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 150, 110, 546, 24, ID_CACHE_EDIT, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 702, 110, 94, 24, ID_CACHE_BROWSE, font_normal, dpi);

    // Native 8-tab control (`SysTabControl32`), placed behind page controls in Z-order
    let tab_ctrl = create_ctrl(
        hwnd,
        inst,
        "SysTabControl32",
        "",
        0,
        WS_TABSTOP,
        12,
        158,
        796,
        538,
        ID_TAB_MAIN,
        font_bold,
        dpi,
    );
    tab_insert(tab_ctrl, 0, " Графика ");
    tab_insert(tab_ctrl, 1, " Оптимизации ");
    tab_insert(tab_ctrl, 2, " Волна 4 и звук ");
    tab_insert(tab_ctrl, 3, " Диагностика и ПК ");
    tab_insert(tab_ctrl, 4, " VRAM и кэш ");
    tab_insert(tab_ctrl, 5, " Произв. и Live ");
    tab_insert(tab_ctrl, 6, " Управление ");
    tab_insert(tab_ctrl, 7, " DualSense / HDR / F9 ");
    unsafe {
        SendMessageW(tab_ctrl, TCM_SETCURSEL, 0, 0);
    }

    let mut page0: Vec<HWND> = Vec::new();
    let mut page1: Vec<HWND> = Vec::new();
    let mut page2: Vec<HWND> = Vec::new();
    let mut page3: Vec<HWND> = Vec::new();
    let mut page4: Vec<HWND> = Vec::new();
    let mut page5: Vec<HWND> = Vec::new();
    let mut page6: Vec<HWND> = Vec::new();
    let mut page7: Vec<HWND> = Vec::new();

    macro_rules! pctrl {
        ($page:expr, $cls:expr, $txt:expr, $ex:expr, $st:expr, $x:expr, $y:expr, $w:expr, $h:expr, $id:expr, $font:expr) => {{
            let ctrl = create_ctrl(hwnd, inst, $cls, $txt, $ex, $st, $x, $y, $w, $h, $id, $font, dpi);
            $page.push(ctrl);
            ctrl
        }};
    }

    // ==================== TAB 0: Graphics, Upscalers, RR & Post-FX ====================
    pctrl!(page0, "BUTTON", "Дисплей, DLSS / Ray Recon / AMD FSR, Frame Gen и резкость", 0, BS_GROUPBOX as u32, 24, 194, 772, 282, 0, font_bold);

    pctrl!(page0, "STATIC", "Профиль консоли:", 0, SS_LEFT, 36, 219, 114, 20, 0, font_normal);
    let combo_console = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 154, 216, 224, 160, ID_CONSOLE_COMBO, font_normal);
    combo_add(combo_console, &ConsoleProfile::ALL.map(ConsoleProfile::label));

    pctrl!(page0, "STATIC", "Разрешение:", 0, SS_LEFT, 396, 219, 110, 20, 0, font_normal);
    let combo_res = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 510, 216, 274, 180, ID_RES_COMBO, font_normal);
    combo_add(combo_res, &ResolutionPreset::ALL.map(ResolutionPreset::label));

    pctrl!(page0, "STATIC", "Режим окна:", 0, SS_LEFT, 36, 247, 114, 20, 0, font_normal);
    let combo_display = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 154, 244, 224, 160, ID_DISPLAY_COMBO, font_normal);
    combo_add(combo_display, &DisplayMode::ALL.map(DisplayMode::label));

    pctrl!(page0, "STATIC", "Лимит FPS:", 0, SS_LEFT, 396, 247, 110, 20, 0, font_normal);
    let combo_fps = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 510, 244, 274, 180, ID_FPS_COMBO, font_normal);
    combo_add(combo_fps, &FpsCap::ALL.map(FpsCap::label));

    pctrl!(page0, "STATIC", "DLSS / Масштаб:", 0, SS_LEFT, 36, 275, 114, 20, 0, font_normal);
    let combo_dlss = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 154, 272, 224, 200, ID_DLSS_COMBO, font_normal);
    combo_add(combo_dlss, &DlssMode::ALL.map(DlssMode::label));

    pctrl!(page0, "STATIC", "Пресет DLSS:", 0, SS_LEFT, 396, 275, 110, 20, 0, font_normal);
    let combo_dlss_preset = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 510, 272, 274, 180, ID_DLSS_PRESET_COMBO, font_normal);
    combo_add(combo_dlss_preset, &DlssPreset::ALL.map(DlssPreset::label));

    pctrl!(page0, "STATIC", "AMD FSR 3.1/4:", 0, SS_LEFT, 36, 303, 114, 20, 0, font_normal);
    let combo_fsr_upscale = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 154, 300, 224, 160, ID_FSR_UPSCALE_COMBO, font_normal);
    combo_add(combo_fsr_upscale, &FsrUpscaleMode::ALL.map(FsrUpscaleMode::label));

    pctrl!(page0, "STATIC", "Frame Gen:", 0, SS_LEFT, 396, 303, 110, 20, 0, font_normal);
    let combo_framegen = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 510, 300, 274, 220, ID_FRAMEGEN_COMBO, font_normal);
    combo_add(combo_framegen, &FrameGenMode::ALL.map(FrameGenMode::label));

    let check_dlss_rr = pctrl!(page0, "BUTTON", "DLSS Ray Recon (RR)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 331, 168, 22, ID_DLSS_RR_CHECK, font_normal);
    pctrl!(page0, "STATIC", "Пресет RR:", 0, SS_LEFT, 212, 334, 72, 20, 0, font_normal);
    let combo_dlss_rr_preset = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 286, 330, 146, 160, ID_DLSS_RR_PRESET_COMBO, font_normal);
    combo_add(combo_dlss_rr_preset, &DlssRrPreset::ALL.map(DlssRrPreset::label));
    let check_dlss_keep_sr = pctrl!(page0, "BUTTON", "Оставлять DLSS SR fallback (катсцены без хитча)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 444, 331, 340, 22, ID_DLSS_KEEP_SR_CHECK, font_normal);

    pctrl!(page0, "STATIC", "Резкость:", 0, SS_LEFT, 36, 362, 74, 20, 0, font_normal);
    let combo_sharpen = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 112, 359, 134, 180, ID_SHARPEN_COMBO, font_normal);
    let sharp_labels: Vec<&str> = SHARPEN_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_sharpen, &sharp_labels);
    let combo_sharpen_mode = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 252, 359, 126, 120, ID_SHARPEN_MODE_COMBO, font_normal);
    combo_add(combo_sharpen_mode, &SharpenMode::ALL.map(SharpenMode::label));

    pctrl!(page0, "STATIC", "MIP LOD Bias:", 0, SS_LEFT, 396, 362, 110, 20, 0, font_normal);
    let combo_mip_bias = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 510, 359, 274, 140, ID_MIP_BIAS_COMBO, font_normal);
    combo_add(combo_mip_bias, &MipBiasMode::ALL.map(MipBiasMode::label));

    pctrl!(page0, "STATIC", "NVIDIA Reflex:", 0, SS_LEFT, 36, 391, 114, 20, 0, font_normal);
    let combo_reflex = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 154, 388, 224, 140, ID_REFLEX_COMBO, font_normal);
    combo_add(combo_reflex, &ReflexMode::ALL.map(ReflexMode::label));
    let check_vsync = pctrl!(page0, "BUTTON", "VSync (с проверкой DLSS-G)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 396, 390, 194, 22, ID_VSYNC_CHECK, font_normal);
    let check_ultrawide = pctrl!(page0, "BUTTON", "Ultrawide (VI-UW)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 598, 390, 186, 22, ID_ULTRAWIDE_CHECK, font_normal);

    let check_fit_bars = pctrl!(page0, "BUTTON", "Поля (letterbox, FIT_BARS)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 419, 210, 22, ID_FIT_BARS_CHECK, font_normal);
    let check_raw_keys = pctrl!(page0, "BUTTON", "Raw Input клав. (RAW_KEYS)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 254, 419, 212, 22, ID_RAW_KEYS_CHECK, font_normal);
    let hags_text = match hags_enabled() {
        Some(true) => "HAGS: ВКЛ (DLSS FG готов)",
        Some(false) => "HAGS: ВЫКЛ (нужен DLSS FG)",
        None => "HAGS: по умолч. Windows",
    };
    pctrl!(page0, "STATIC", hags_text, 0, SS_LEFT, 474, 422, 310, 18, 0, font_normal);
    pctrl!(page0, "STATIC", "HDR-безопасная резкость RCAS/CAS, MIP Bias и standalone Reflex работают без перекомпиляции шейдеров.", 0, SS_LEFT, 36, 449, 748, 18, 0, font_normal);

    pctrl!(page0, "BUTTON", "Трассировка лучей, пост-эффекты и поле зрения (FOV 16:9, live)", 0, BS_GROUPBOX as u32, 24, 482, 772, 206, 0, font_bold);
    let check_rt = pctrl!(page0, "BUTTON", "Полный Ray Tracing", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 502, 158, 22, ID_RT_CHECK, font_normal);
    let check_hair = pctrl!(page0, "BUTTON", "Волосы (HAIR=1)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 200, 502, 140, 22, ID_HAIR_CHECK, font_normal);
    let check_texguard = pctrl!(page0, "BUTTON", "Перехеш текстур (-CPU)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 348, 502, 188, 22, ID_TEXGUARD_CHECK, font_normal);
    let check_weather_fix = pctrl!(page0, "BUTTON", "Фикс динам. погоды (11 хуков)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 542, 502, 242, 22, ID_WEATHER_FIX_CHECK, font_normal);

    pctrl!(page0, "STATIC", "Освещение Ambient:", 0, SS_LEFT, 36, 533, 118, 20, 0, font_normal);
    let combo_ambient = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 156, 530, 222, 150, ID_AMBIENT_COMBO, font_normal);
    let amb_labels: Vec<&str> = AMBIENT_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_ambient, &amb_labels);

    pctrl!(page0, "STATIC", "Ambient Air:", 0, SS_LEFT, 396, 533, 110, 20, 0, font_normal);
    let combo_ambient_air = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 510, 530, 274, 150, ID_AMBIENT_AIR_COMBO, font_normal);
    let air_labels: Vec<&str> = AMBIENT_AIR_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_ambient_air, &air_labels);

    let check_dof = pctrl!(page0, "BUTTON", "Глубина резкости (DoF)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 560, 186, 22, ID_DOF_CHECK, font_normal);
    let check_vignette = pctrl!(page0, "BUTTON", "Виньетка (live)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 228, 560, 172, 22, ID_VIGNETTE_CHECK, font_normal);
    let check_aim_vignette = pctrl!(page0, "BUTTON", "Виньетка прицела/скорости", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 408, 560, 196, 22, ID_AIM_VIGNETTE_CHECK, font_normal);
    let check_dark_edges = pctrl!(page0, "BUTTON", "Тёмные края", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 612, 560, 172, 22, ID_DARK_EDGES_CHECK, font_normal);

    let check_film_grain = pctrl!(page0, "BUTTON", "Зернистость (Film Grain, live)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 587, 234, 22, ID_FILM_GRAIN_CHECK, font_normal);
    let check_lens_flares = pctrl!(page0, "BUTTON", "Блики линз (Lens Flares, live)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 278, 587, 238, 22, ID_LENS_FLARES_CHECK, font_normal);
    let check_heat_haze = pctrl!(page0, "BUTTON", "Марево (Heat Haze)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 524, 587, 260, 22, ID_HEAT_HAZE_CHECK, font_normal);

    let check_motion_blur = pctrl!(page0, "BUTTON", "Motion Blur (тайтл, live)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 617, 220, 22, ID_MOTION_BLUR_CHECK, font_normal);
    pctrl!(page0, "STATIC", "Сила Motion Blur:", 0, SS_LEFT, 396, 619, 114, 20, 0, font_normal);
    let combo_motion_blur_scale = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 512, 616, 272, 160, ID_MOTION_BLUR_SCALE_COMBO, font_normal);
    let mbs_labels: Vec<&str> = MOTION_BLUR_SCALE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_motion_blur_scale, &mbs_labels);

    let fov_labels: Vec<&str> = FOV_PRESETS.iter().map(|(_, l)| *l).collect();
    pctrl!(page0, "STATIC", "FOV 3P пеш.:", 0, SS_LEFT, 36, 651, 82, 20, 0, font_normal);
    let combo_fov_3p_foot = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 120, 648, 96, 200, ID_FOV_3P_FOOT_COMBO, font_normal);
    combo_add(combo_fov_3p_foot, &fov_labels);

    pctrl!(page0, "STATIC", "FOV 3P авто:", 0, SS_LEFT, 224, 651, 86, 20, 0, font_normal);
    let combo_fov_3p_veh = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 312, 648, 96, 200, ID_FOV_3P_VEH_COMBO, font_normal);
    combo_add(combo_fov_3p_veh, &fov_labels);

    pctrl!(page0, "STATIC", "FOV 1P пеш.:", 0, SS_LEFT, 416, 651, 82, 20, 0, font_normal);
    let combo_fov_1p_foot = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 500, 648, 96, 200, ID_FOV_1P_FOOT_COMBO, font_normal);
    combo_add(combo_fov_1p_foot, &fov_labels);

    pctrl!(page0, "STATIC", "FOV 1P авто:", 0, SS_LEFT, 604, 651, 86, 20, 0, font_normal);
    let combo_fov_1p_veh = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 692, 648, 92, 200, ID_FOV_1P_VEH_COMBO, font_normal);
    combo_add(combo_fov_1p_veh, &fov_labels);

    // ==================== TAB 1: Optimizations (Waves 1-5A + VODKA Core) ====================
    pctrl!(page1, "BUTTON", "Ядро GPU, память, барьеры и No-RT ускорители", 0, BS_GROUPBOX as u32, 24, 194, 772, 218, 0, font_bold);
    let check_wcnoback = pctrl!(page1, "BUTTON", "WC No-Back (>=1 МБ GPU)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 218, 198, 22, ID_WCNOBACK_CHECK, font_normal);
    let check_earlydepth = pctrl!(page1, "BUTTON", "Early Depth-Stencil", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 242, 218, 152, 22, ID_EARLYDEPTH_CHECK, font_normal);
    let check_thin = pctrl!(page1, "BUTTON", "Асинхр. списки (THIN=1)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 402, 218, 184, 22, ID_THIN_CHECK, font_normal);
    let check_allmips = pctrl!(page1, "BUTTON", "Все мипы (24–32 ГБ)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 594, 218, 190, 22, ID_ALLMIPS_CHECK, font_normal);

    let check_alias_view = pctrl!(page1, "BUTTON", "Alias View (-3.8 мс, Dev10)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 246, 238, 22, ID_ALIAS_VIEW_CHECK, font_normal);
    let check_unified_back = pctrl!(page1, "BUTTON", "Unified Back (No-RT, -5..8%)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 282, 246, 238, 22, ID_UNIFIED_BACK_CHECK, font_normal);
    let check_bvh_stub = pctrl!(page1, "BUTTON", "BVH Stub (No-RT, -350 disp.)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 528, 246, 256, 22, ID_BVH_STUB_CHECK, font_normal);

    let check_rt_skip_const_gi = pctrl!(page1, "BUTTON", "Skip Const GI (No-RT, +GPU)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 274, 238, 22, ID_RT_SKIP_CONST_GI_CHECK, font_normal);
    let check_skip_defrag = pctrl!(page1, "BUTTON", "Пропустить DefragHeap + Heat Haze (-15 мс GPU)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 282, 274, 502, 22, ID_SKIP_DEFRAG_CHECK, font_normal);

    pctrl!(page1, "STATIC", "Окна в VRAM:", 0, SS_LEFT, 36, 309, 114, 20, 0, font_normal);
    let combo_cardwin = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 154, 306, 224, 180, ID_CARDWIN_COMBO, font_normal);
    let cw_labels: Vec<&str> = CARD_WINDOWS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_cardwin, &cw_labels);

    pctrl!(page1, "STATIC", "Placed Wait:", 0, SS_LEFT, 396, 309, 110, 20, 0, font_normal);
    let combo_placed_wait = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 510, 306, 274, 160, ID_PLACED_WAIT_COMBO, font_normal);
    combo_add(combo_placed_wait, &PlacedWaitMode::ALL.map(PlacedWaitMode::label));

    pctrl!(page1, "STATIC", "Narrow UAV Buf:", 0, SS_LEFT, 36, 341, 114, 20, 0, font_normal);
    let combo_narrow_uav = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 154, 338, 224, 150, ID_NARROW_UAV_COMBO, font_normal);
    combo_add(combo_narrow_uav, &NarrowUavBufMode::ALL.map(NarrowUavBufMode::label));

    pctrl!(page1, "STATIC", "Copy Queue DMA:", 0, SS_LEFT, 396, 341, 110, 20, 0, font_normal);
    let combo_upq = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 510, 338, 274, 160, ID_UPQ_COMBO, font_normal);
    let upq_labels: Vec<&str> = UPLOAD_QUEUE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_upq, &upq_labels);

    pctrl!(page1, "STATIC", "Ленивое сравн.:", 0, SS_LEFT, 36, 373, 114, 20, 0, font_normal);
    let combo_lazy = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 154, 370, 224, 160, ID_LAZY_COMBO, font_normal);
    let lazy_labels: Vec<&str> = LAZY_COMPARE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_lazy, &lazy_labels);

    pctrl!(page1, "STATIC", "Residency Prio:", 0, SS_LEFT, 396, 373, 110, 20, 0, font_normal);
    let combo_residency = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 510, 370, 274, 160, ID_RESIDENCY_COMBO, font_normal);
    combo_add(combo_residency, &ResidencyPriorityMode::ALL.map(ResidencyPriorityMode::label));

    pctrl!(page1, "BUTTON", "Шейдерный компилятор (Волна 5A) и оптимизации VODKA", 0, BS_GROUPBOX as u32, 24, 418, 772, 140, 0, font_bold);
    let check_host_float = pctrl!(page1, "BUTTON", "Wave 5A Host Float (NVIDIA, быстрее DXIL)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 442, 356, 22, ID_HOST_FLOAT_CHECK, font_normal);
    let check_lds_lockstep = pctrl!(page1, "BUTTON", "LDS Lockstep Wave64 (точные барьеры LDS)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 404, 442, 380, 22, ID_LDS_LOCKSTEP_CHECK, font_normal);
    let check_mesh_one_dim = pctrl!(page1, "BUTTON", "Mesh 1D Clamp (VICTORY_MESH_ONE_DIM)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 470, 356, 22, ID_MESH_ONE_DIM_CHECK, font_normal);
    let check_mesh_exact = pctrl!(page1, "BUTTON", "Mesh Exact Counts (VICTORY_MESH_EXACT)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 404, 470, 380, 22, ID_MESH_EXACT_CHECK, font_normal);
    let check_cull_first = pctrl!(page1, "BUTTON", "Cull-First синхр. PSO (без мигания деревьев)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 498, 356, 22, ID_CULL_FIRST_CHECK, font_normal);
    let check_driver_cache_trim = pctrl!(page1, "BUTTON", "Трим NVIDIA DXCache из ОЗУ (-2..3 ГБ RAM)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 404, 498, 380, 22, ID_DRIVER_CACHE_TRIM_CHECK, font_normal);
    pctrl!(page1, "STATIC", "Быстрый откат при артефактах: снимите Host Float, Mesh Exact, Alias View или Placed Wait -> Выкл.", 0, SS_LEFT, 36, 528, 748, 18, 0, font_normal);

    pctrl!(page1, "BUTTON", "Аппаратный Ray Tracing (C2 HWRT — DXR 1.1 Inline RayQuery)", 0, BS_GROUPBOX as u32, 24, 564, 772, 84, 0, font_bold);
    let check_hw_rt = pctrl!(page1, "BUTTON", "Аппаратный RayQuery DXR 1.1 (VICTORY_HW_RT=1, нужен Full RT; с фиксами VODKA LiveSlab/TLAS)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 588, 748, 22, ID_HW_RT_CHECK, font_normal);
    pctrl!(page1, "STATIC", "Опционально (по умолчанию выкл). Перекомпилирует только RT-шейдеры; на GPU без Tier 1.1 откатится в софт.", 0, SS_LEFT, 36, 616, 748, 18, 0, font_normal);

    // ==================== TAB 2: Wave 4 Experimental, Audio & Language ====================
    pctrl!(page2, "BUTTON", "Экспериментальные opt-in оптимизации Волны 4 (по умолчанию выкл — включайте по одной)", 0, BS_GROUPBOX as u32, 24, 194, 772, 178, 0, font_bold);
    let check_land_capture = pctrl!(page2, "BUTTON", "Land Capture — 1 проход copy-back на GPU", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 218, 366, 22, ID_W4_LAND_CAPTURE, font_normal);
    let check_present_aside = pctrl!(page2, "BUTTON", "Present Aside — отдельный поток Present (FG)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 246, 366, 22, ID_W4_PRESENT_ASIDE, font_normal);
    let check_gpu_detile = pctrl!(page2, "BUTTON", "GPU Detile — детайлинг текстур на GPU", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 274, 366, 22, ID_W4_GPU_DETILE, font_normal);
    let check_pooled_buffers = pctrl!(page2, "BUTTON", "Pooled Buffers — пул буферов D3D12", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 302, 366, 22, ID_W4_POOLED_BUFFERS, font_normal);
    let check_texture_partial = pctrl!(page2, "BUTTON", "Partial Texture Update — только грязные тайлы", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 330, 366, 22, ID_W4_TEXTURE_PARTIAL, font_normal);

    let check_table_dedupe = pctrl!(page2, "BUTTON", "Table Dedupe — экономия дескрипторов", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 218, 370, 22, ID_W4_TABLE_DEDUPE, font_normal);
    let check_occlusion_queries = pctrl!(page2, "BUTTON", "GPU Occlusion Queries — отсечение невидимого", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 246, 370, 22, ID_W4_OCCLUSION_QUERIES, font_normal);
    let check_view_repoint = pctrl!(page2, "BUTTON", "View Repoint — перепривязка orphaned-слотов", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 274, 370, 22, ID_W4_VIEW_REPOINT, font_normal);
    let check_windows_tiled = pctrl!(page2, "BUTTON", "Tiled VRAM Windows — меньше пиков VRAM", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 302, 370, 22, ID_W4_WINDOWS_TILED, font_normal);
    let check_lazy_twins = pctrl!(page2, "BUTTON", "Lazy Twins — экономия VRAM на алиасах", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 330, 370, 22, ID_W4_LAZY_TWINS, font_normal);

    pctrl!(page2, "BUTTON", "Язык игры и звук (лечение треска VODKA / GIMZZY)", 0, BS_GROUPBOX as u32, 24, 378, 772, 130, 0, font_bold);
    pctrl!(page2, "STATIC", "Язык игры:", 0, SS_LEFT, 36, 405, 114, 20, 0, font_normal);
    let combo_game_language = pctrl!(page2, "COMBOBOX", "", 0, combo_style, 154, 402, 224, 240, ID_GAME_LANGUAGE_COMBO, font_normal);
    let lang_labels: Vec<&str> = GAME_LANGUAGE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_game_language, &lang_labels);

    pctrl!(page2, "STATIC", "Буфер XMA (мс):", 0, SS_LEFT, 396, 405, 110, 20, 0, font_normal);
    let combo_audio_buffer_ms = pctrl!(page2, "COMBOBOX", "", 0, combo_style, 510, 402, 274, 180, ID_AUDIO_BUFFER_MS_COMBO, font_normal);
    let abuf_labels: Vec<&str> = AUDIO_BUFFER_MS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_audio_buffer_ms, &abuf_labels);

    let check_audio_async = pctrl!(page2, "BUTTON", "Асинхр. Opus и DSP-свёртка (VICTORY_AUDIO_ASYNC)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 438, 366, 22, ID_AUDIO_ASYNC_CHECK, font_normal);
    let check_denormals = pctrl!(page2, "BUTTON", "MXCSR FTZ+DAZ без денормалов (VICTORY_DENORMALS)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 438, 370, 22, ID_DENORMALS_CHECK, font_normal);
    pctrl!(page2, "STATIC", "2-поточный XMA декодер (TIME_CRITICAL + MMCSS Pro Audio), 60 мс предбуфер и FTZ+DAZ устраняют треск звука.", 0, SS_LEFT, 36, 472, 748, 18, 0, font_normal);

    pctrl!(page2, "BUTTON", "Логирование и произвольные переменные среды", 0, BS_GROUPBOX as u32, 24, 514, 772, 136, 0, font_bold);
    let check_proflog = pctrl!(page2, "BUTTON", "Профиль-лог INFO (писать last-run-prof-rt.log + учёт VRAM)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 538, 560, 22, ID_PROFLOG_CHECK, font_normal);
    pctrl!(page2, "STATIC", "Доп. переменные:", 0, SS_LEFT, 36, 575, 114, 20, 0, font_normal);
    let edit_extra = pctrl!(page2, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 154, 572, 630, 24, ID_EXTRA_EDIT, font_normal);
    pctrl!(page2, "STATIC", "Пример: AMBIENT=constant:0.7; TEXSPK_PASS_MS=4; VICTORY_HOST_FLOAT=0 (переопределяет всё выше)", 0, SS_LEFT, 154, 604, 630, 18, 0, font_normal);

    // ==================== TAB 3: Diagnostics & PC Health ====================
    pctrl!(page3, "BUTTON", "Диагностика, watchdog зависаний и хитч-логгер", 0, BS_GROUPBOX as u32, 24, 194, 772, 238, 0, font_bold);
    let check_stacks_at_kill = pctrl!(page3, "BUTTON", "Стеки потоков при watchdog-kill (N8)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 218, 366, 22, ID_STACKS_AT_KILL_CHECK, font_normal);
    let check_title_watchdog_off = pctrl!(page3, "BUTTON", "Отключить watchdog тайтла (N9)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 218, 370, 22, ID_TITLE_WATCHDOG_OFF_CHECK, font_normal);
    let check_agility_system = pctrl!(page3, "BUTTON", "Системный Agility runtime (N10)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 246, 366, 22, ID_AGILITY_SYSTEM_CHECK, font_normal);
    let check_byte_views = pctrl!(page3, "BUTTON", "Байтовые offset-вьюхи (N2, Device15)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 246, 370, 22, ID_BYTE_VIEWS_CHECK, font_normal);

    pctrl!(page3, "STATIC", "Хитч-логгер, мс:", 0, SS_LEFT, 36, 279, 114, 20, 0, font_normal);
    let edit_hitch_ms = pctrl!(page3, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | ES_NUMBER as u32 | WS_TABSTOP, 154, 276, 68, 24, ID_HITCH_MS_EDIT, font_normal);
    pctrl!(page3, "STATIC", "0=выкл (деф. 65)", 0, SS_LEFT, 228, 279, 160, 18, 0, font_normal);

    pctrl!(page3, "STATIC", "Stall watchdog, с:", 0, SS_LEFT, 414, 279, 112, 20, 0, font_normal);
    let edit_stall_s = pctrl!(page3, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | ES_NUMBER as u32 | WS_TABSTOP, 530, 276, 68, 24, ID_STALL_S_EDIT, font_normal);
    pctrl!(page3, "STATIC", "0=выкл (деф. 20, stalls.log)", 0, SS_LEFT, 604, 279, 180, 18, 0, font_normal);

    pctrl!(page3, "STATIC", "Aftermath дампы:", 0, SS_LEFT, 36, 311, 114, 20, 0, font_normal);
    let edit_aftermath = pctrl!(page3, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 154, 308, 522, 24, ID_AFTERMATH_EDIT, font_normal);
    pctrl!(page3, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 682, 308, 102, 24, ID_AFTERMATH_BROWSE, font_normal);

    pctrl!(page3, "STATIC", "Aftermath DLL:", 0, SS_LEFT, 36, 343, 114, 20, 0, font_normal);
    let edit_aftermath_path = pctrl!(page3, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 154, 340, 522, 24, ID_AFTERMATH_PATH_EDIT, font_normal);
    pctrl!(page3, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 682, 340, 102, 24, ID_AFTERMATH_PATH_BROWSE, font_normal);

    pctrl!(page3, "STATIC", "Пропуск шейдеров:", 0, SS_LEFT, 36, 375, 114, 20, 0, font_normal);
    let edit_leave_out = pctrl!(page3, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 154, 372, 630, 24, ID_LEAVE_OUT_EDIT, font_normal);
    pctrl!(page3, "STATIC", "N9: реальное зависание не прервётся. N10: на Win10 отключит SM 6.6. N11: 16-hex хэши через запятую.", 0, SS_LEFT, 36, 404, 748, 18, 0, font_normal);

    pctrl!(page3, "BUTTON", "NVIDIA shader heap (nv-profile), TDR и проверка здоровья ПК", 0, BS_GROUPBOX as u32, 24, 438, 772, 126, 0, font_bold);
    pctrl!(page3, "BUTTON", "Показать heap", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP | WS_GROUP, 36, 462, 118, 28, ID_BTN_NV_SHOW, font_normal);
    pctrl!(page3, "BUTTON", "1024 МБ", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 160, 462, 86, 28, ID_BTN_NV_1024, font_normal);
    pctrl!(page3, "BUTTON", "2048 МБ", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 252, 462, 86, 28, ID_BTN_NV_2048, font_normal);
    pctrl!(page3, "BUTTON", "Снять профиль", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 344, 462, 122, 28, ID_BTN_NV_REMOVE, font_normal);
    pctrl!(page3, "BUTTON", "TDR 10с", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 472, 462, 110, 28, ID_BTN_TDR_10, font_normal);
    pctrl!(page3, "BUTTON", "Проверить ПК", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 588, 462, 196, 28, ID_BTN_PC_CHECK, font_bold);
    let check_skip_nvprofile_prompt = pctrl!(page3, "BUTTON", "Не напоминать об увеличении NVIDIA shader heap при нажатии «Запустить игру»", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 498, 748, 22, ID_SKIP_NVPROFILE_PROMPT_CHECK, font_normal);
    pctrl!(page3, "STATIC", "«Проверить ПК» проверяет GPU/драйвер, CPU AVX2, Pagefile, HAGS, TDR, nv-profile, файлы игры и оверлеи.", 0, SS_LEFT, 36, 528, 748, 18, 0, font_normal);

    pctrl!(page3, "BUTTON", "Дампы краша, безопасный режим и диагностика раунда 2", 0, BS_GROUPBOX as u32, 24, 570, 772, 118, 0, font_bold);
    pctrl!(page3, "STATIC", "Дамп краша:", 0, SS_LEFT, 36, 596, 114, 20, 0, font_normal);
    let combo_crash_dump = pctrl!(page3, "COMBOBOX", "", 0, combo_style, 154, 593, 224, 150, ID_CRASH_DUMP_COMBO, font_normal);
    combo_add(combo_crash_dump, &CrashDumpMode::ALL.map(CrashDumpMode::label));
    let check_safe_mode = pctrl!(page3, "BUTTON", "Безопасный режим (--safe)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 594, 370, 22, ID_SAFE_MODE_CHECK, font_normal);
    let check_loop_report = pctrl!(page3, "BUTTON", "Loop report-буфер циклов (diagnostics)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 625, 356, 22, ID_LOOP_REPORT_CHECK, font_normal);
    pctrl!(page3, "STATIC", "Shadow policy:", 0, SS_LEFT, 414, 628, 94, 20, 0, font_normal);
    let combo_shadow_replace = pctrl!(page3, "COMBOBOX", "", 0, combo_style, 512, 625, 272, 180, ID_SHADOW_REPLACE_COMBO, font_normal);
    combo_add(combo_shadow_replace, &NvidiaShadowReplace::ALL.map(NvidiaShadowReplace::label));
    pctrl!(page3, "STATIC", "Дампы пишутся в 7952987A\\crash-*.dmp (до 3 шт.). --safe временно отключает FG/HWRT/моды для диагностики.", 0, SS_LEFT, 36, 658, 748, 18, 0, font_normal);

    // ==================== TAB 4: VRAM, Memory, DirectStorage & Pipeline Cache ====================
    pctrl!(page4, "BUTTON", "VRAM, память и DirectStorage кэш", 0, BS_GROUPBOX as u32, 24, 194, 772, 264, 0, font_bold);
    let check_cvv = pctrl!(page4, "BUTTON", "CPU-Visible VRAM (N1, со след. старта)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 218, 366, 22, ID_CVV_CHECK, font_normal);
    let check_residency_tiers = pctrl!(page4, "BUTTON", "4 тира residency-приоритетов (N3)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 218, 370, 22, ID_RESIDENCY_TIERS_CHECK, font_normal);
    let check_audio_lock = pctrl!(page4, "BUTTON", "VirtualLock аудио-страниц (N22)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 246, 366, 22, ID_AUDIO_LOCK_CHECK, font_normal);
    let check_fg_pace = pctrl!(page4, "BUTTON", "FG-пейсинг от готовности GPU (N23)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 246, 370, 22, ID_FG_PACE_CHECK, font_normal);
    let check_committed_rt_placed = pctrl!(page4, "BUTTON", "NVIDIA Placed RT (3× экономия VRAM, VICTORY_COMMITTED_RT_PLACED, #3285)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 274, 748, 22, ID_COMMITTED_RT_PLACED_CHECK, font_normal);

    pctrl!(page4, "STATIC", "Пол RAM, МБ:", 0, SS_LEFT, 36, 307, 114, 20, 0, font_normal);
    let edit_host_ram_floor = pctrl!(page4, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | ES_NUMBER as u32 | WS_TABSTOP, 154, 304, 80, 24, ID_HOST_RAM_FLOOR_EDIT, font_normal);
    pctrl!(page4, "STATIC", "0 = выкл (деф. 768)", 0, SS_LEFT, 242, 307, 146, 18, 0, font_normal);

    pctrl!(page4, "STATIC", "Кэш mip'ов:", 0, SS_LEFT, 414, 307, 94, 20, 0, font_normal);
    let combo_kept_mips = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 512, 304, 272, 200, ID_KEPT_MIPS_COMBO, font_normal);
    let kept_labels: Vec<&str> = KEPT_MIPS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_kept_mips, &kept_labels);

    pctrl!(page4, "STATIC", "Детализация:", 0, SS_LEFT, 36, 339, 114, 20, 0, font_normal);
    let combo_texture_detail = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 154, 336, 224, 150, ID_TEXTURE_DETAIL_COMBO, font_normal);
    let detail_labels: Vec<&str> = TEXTURE_DETAIL_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_texture_detail, &detail_labels);

    pctrl!(page4, "STATIC", "RAM zlib кэш:", 0, SS_LEFT, 414, 339, 94, 20, 0, font_normal);
    let combo_inflate_cache = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 512, 336, 272, 180, ID_INFLATE_CACHE_COMBO, font_normal);
    let inflate_labels: Vec<&str> = INFLATE_CACHE_MB_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_inflate_cache, &inflate_labels);

    pctrl!(page4, "STATIC", "Disk BCPack:", 0, SS_LEFT, 36, 371, 114, 20, 0, font_normal);
    let combo_dstorage_cache = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 154, 368, 224, 180, ID_DSTORAGE_CACHE_COMBO, font_normal);
    let dstore_labels: Vec<&str> = DSTORAGE_CACHE_GB_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_dstorage_cache, &dstore_labels);
    pctrl!(page4, "STATIC", "По умолчанию 0 (выкл); хранит декодированные текстуры на SSD", 0, SS_LEFT, 396, 371, 388, 18, 0, font_normal);

    pctrl!(page4, "STATIC", "CVV (N1): NVIDIA + ReBAR (>256 МБ BAR) на Win10. RAM zlib кэш: 16-шардовый CLOCK-кэш в ОЗУ.", 0, SS_LEFT, 36, 404, 748, 18, 0, font_normal);
    pctrl!(page4, "STATIC", "Кэш mip'ов (N5): «Off» откатывает трим; «0» отключает кэш. Детализация (N6) применяется сразу в live.toml.", 0, SS_LEFT, 36, 426, 748, 18, 0, font_normal);

    pctrl!(page4, "BUTTON", "Кэш пайплайнов (N18–N21)", 0, BS_GROUPBOX as u32, 24, 466, 772, 144, 0, font_bold);
    let check_keep_drawn = pctrl!(page4, "BUTTON", "Hot-PSO residency drawn-pipelines (N19)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 490, 366, 22, ID_KEEP_DRAWN_CHECK, font_normal);
    let check_quad_wait = pctrl!(page4, "BUTTON", "Ждать quad-mask варианты (N20)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 490, 370, 22, ID_QUAD_WAIT_CHECK, font_normal);
    let check_quad_prewarm = pctrl!(page4, "BUTTON", "Прогрев quad-вариантов (N20, opt-in)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 520, 366, 22, ID_QUAD_PREWARM_CHECK, font_normal);

    pctrl!(page4, "STATIC", "Preload threads:", 0, SS_LEFT, 414, 523, 96, 20, 0, font_normal);
    let combo_preload_threads = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 512, 520, 272, 220, ID_PRELOAD_THREADS_COMBO, font_normal);
    let preload_labels: Vec<&str> = PRELOAD_THREADS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_preload_threads, &preload_labels);

    pctrl!(page4, "STATIC", "Warm-манифест:", 0, SS_LEFT, 36, 555, 114, 20, 0, font_normal);
    let combo_warm_manifest = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 154, 552, 224, 150, ID_WARM_MANIFEST_COMBO, font_normal);
    combo_add(combo_warm_manifest, &WarmManifestMode::ALL.map(WarmManifestMode::label));

    pctrl!(page4, "STATIC", "Hold prio:", 0, SS_LEFT, 414, 555, 96, 20, 0, font_normal);
    let combo_hold_priority = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 512, 552, 272, 150, ID_HOLD_PRIORITY_COMBO, font_normal);
    combo_add(combo_hold_priority, &PipelineHoldPriority::ALL.map(PipelineHoldPriority::label));

    // ==================== TAB 5: Performance & Live World Sliders ====================
    pctrl!(page5, "BUTTON", "Производительность, фреймпейсинг и защиты (дефолты как в рантайме)", 0, BS_GROUPBOX as u32, 24, 194, 772, 252, 0, font_bold);
    let check_state_pool = pctrl!(page5, "BUTTON", "Пул draw::State (A5, снять = откат)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 218, 366, 22, ID_STATE_POOL_CHECK, font_normal);
    let check_skip_untouched = pctrl!(page5, "BUTTON", "Пропуск пустых title-списков (A8, opt-in)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 218, 370, 22, ID_SKIP_UNTOUCHED_CHECK, font_normal);
    pctrl!(page5, "STATIC", "A8: включать только после A/B на риге — пропуск нетронутых списков меняет поведение submit.", 0, SS_LEFT, 36, 244, 748, 18, 0, font_normal);

    let check_view_mirror = pctrl!(page5, "BUTTON", "Зеркало null_kind дескрипторов (A6.1)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 268, 366, 22, ID_VIEW_MIRROR_CHECK, font_normal);
    let check_release_held = pctrl!(page5, "BUTTON", "Гигиена COM-reaper (A4, байт-бюджет)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 268, 370, 22, ID_RELEASE_HELD_CHECK, font_normal);

    pctrl!(page5, "STATIC", "Шарды локов Made:", 0, SS_LEFT, 36, 301, 114, 20, 0, font_normal);
    let combo_descriptor_stripes = pctrl!(page5, "COMBOBOX", "", 0, combo_style, 154, 298, 224, 150, ID_DESCRIPTOR_STRIPES_COMBO, font_normal);
    let stripes_labels: Vec<&str> = DESCRIPTOR_STRIPES_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_descriptor_stripes, &stripes_labels);
    pctrl!(page5, "STATIC", "B7: применяется с рестарта; mode 2 +1 МБ/хип", 0, SS_LEFT, 396, 301, 388, 18, 0, font_normal);

    pctrl!(page5, "STATIC", "Спин wait, мкс:", 0, SS_LEFT, 36, 333, 114, 20, 0, font_normal);
    let edit_wait_spin = pctrl!(page5, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | ES_NUMBER as u32 | WS_TABSTOP, 154, 330, 80, 24, ID_WAIT_SPIN_EDIT, font_normal);
    pctrl!(page5, "STATIC", "0 = выкл, макс. 200", 0, SS_LEFT, 242, 333, 154, 18, 0, font_normal);
    pctrl!(page5, "STATIC", "Приоритет записи CL:", 0, SS_LEFT, 404, 333, 126, 20, 0, font_normal);
    let combo_record_priority = pctrl!(page5, "COMBOBOX", "", 0, combo_style, 534, 330, 250, 150, ID_RECORD_PRIORITY_COMBO, font_normal);
    combo_add(combo_record_priority, &RecordPriorityMode::ALL.map(RecordPriorityMode::label));

    let check_even_pacing = pctrl!(page5, "BUTTON", "Ровный фреймпейсинг (Even Pacing)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 364, 366, 22, ID_EVEN_PACING_CHECK, font_normal);
    let check_parachute_guard = pctrl!(page5, "BUTTON", "Защита парашюта (1.0.2.1)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 364, 370, 22, ID_PARACHUTE_GUARD_CHECK, font_normal);

    pctrl!(page5, "STATIC", "Приоритет записи CL (Высокий) даёт +FPS на 8C CPU; Even Pacing выравнивает интервалы кадров.", 0, SS_LEFT, 36, 394, 748, 18, 0, font_normal);
    pctrl!(page5, "STATIC", "WAIT_SPIN_US может воровать CPU у workers на 8C/16T — включайте только после A/B.", 0, SS_LEFT, 36, 416, 748, 18, 0, font_normal);

    pctrl!(page5, "BUTTON", "Живые слайдеры мира и FPS (SettingsManager + population + live.toml)", 0, BS_GROUPBOX as u32, 24, 454, 772, 196, 0, font_bold);
    pctrl!(page5, "STATIC", "Дальность прор.:", 0, SS_LEFT, 36, 483, 114, 20, 0, font_normal);
    let combo_draw_scale = pctrl!(page5, "COMBOBOX", "", 0, combo_style, 154, 480, 224, 220, ID_DRAW_SCALE_COMBO, font_normal);
    let draw_labels: Vec<&str> = DRAW_SCALE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_draw_scale, &draw_labels);

    pctrl!(page5, "STATIC", "Лимит FPS (live):", 0, SS_LEFT, 396, 483, 112, 20, 0, font_normal);
    let combo_live_fps = pctrl!(page5, "COMBOBOX", "", 0, combo_style, 512, 480, 272, 180, ID_LIVE_FPS_COMBO, font_normal);
    let live_fps_labels: Vec<&str> = LIVE_FRAME_RATE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_live_fps, &live_fps_labels);

    pctrl!(page5, "STATIC", "Плотность толпы:", 0, SS_LEFT, 36, 517, 114, 20, 0, font_normal);
    let combo_crowd_density = pctrl!(page5, "COMBOBOX", "", 0, combo_style, 154, 514, 224, 200, ID_CROWD_DENSITY_COMBO, font_normal);
    let density_labels: Vec<&str> = DENSITY_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_crowd_density, &density_labels);

    pctrl!(page5, "STATIC", "Плотность трафика:", 0, SS_LEFT, 396, 517, 112, 20, 0, font_normal);
    let combo_traffic_density = pctrl!(page5, "COMBOBOX", "", 0, combo_style, 512, 514, 272, 200, ID_TRAFFIC_DENSITY_COMBO, font_normal);
    combo_add(combo_traffic_density, &density_labels);

    pctrl!(page5, "BUTTON", "Применить все живые настройки в работающей игре (live.toml)", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 36, 556, 430, 30, ID_BTN_LIVE_APPLY, font_bold);
    pctrl!(page5, "STATIC", "Изменение live-контролов (FOV, пост-эффекты, F9 масштаб, руление, мир, FPS) сразу пишет live.toml.", 0, SS_LEFT, 36, 596, 748, 18, 0, font_normal);
    pctrl!(page5, "STATIC", "Игра применяет изменения каждые 0.5 с без перезапуска (для билда 1.0.2.1; 0% пересборки кэша).", 0, SS_LEFT, 36, 618, 748, 18, 0, font_normal);

    // ==================== TAB 6: Controls, Native Actions & Save Import ====================
    pctrl!(page6, "BUTTON", "Камера, сырая мышь, транспорт и Native RAGE Actions", 0, BS_GROUPBOX as u32, 24, 194, 772, 238, 0, font_bold);
    pctrl!(page6, "STATIC", "Камера мыши:", 0, SS_LEFT, 36, 219, 114, 20, 0, font_normal);
    let combo_mouse_camera = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 154, 216, 224, 160, ID_MOUSE_CAMERA_COMBO, font_normal);
    combo_add(combo_mouse_camera, &MouseCameraMode::ALL.map(MouseCameraMode::label));
    pctrl!(page6, "STATIC", "Авто-центр камеры:", 0, SS_LEFT, 396, 219, 116, 20, 0, font_normal);
    let combo_auto_center = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 516, 216, 268, 160, ID_AUTO_CENTER_COMBO, font_normal);
    combo_add(combo_auto_center, &VehicleAutoCenter::ALL.map(VehicleAutoCenter::label));

    pctrl!(page6, "STATIC", "Мышь на карте:", 0, SS_LEFT, 36, 249, 114, 20, 0, font_normal);
    let combo_map_mouse = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 154, 246, 224, 160, ID_MAP_MOUSE_COMBO, font_normal);
    combo_add(combo_map_mouse, &MapMouseMode::ALL.map(MapMouseMode::label));
    pctrl!(page6, "STATIC", "Чувств. в прицеле:", 0, SS_LEFT, 396, 249, 116, 20, 0, font_normal);
    let combo_ads_sens = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 516, 246, 268, 160, ID_ADS_SENS_COMBO, font_normal);
    let ads_labels: Vec<&str> = ADS_SENS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_ads_sens, &ads_labels);

    pctrl!(page6, "STATIC", "Плавное руление (клав.):", 0, SS_LEFT, 36, 279, 148, 20, 0, font_normal);
    let combo_smooth_steering = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 188, 276, 190, 160, ID_SMOOTH_STEERING_COMBO, font_normal);
    let smooth_labels: Vec<&str> = SMOOTH_STEERING_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_smooth_steering, &smooth_labels);
    pctrl!(page6, "STATIC", "Экспоненциальное сглаживание A/D в транспорте (live)", 0, SS_LEFT, 396, 279, 388, 18, 0, font_normal);

    let check_first_person = pctrl!(page6, "BUTTON", "От первого лица (F7)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 307, 178, 22, ID_FIRST_PERSON_CHECK, font_normal);
    let check_keyboard_driving = pctrl!(page6, "BUTTON", "Вождение W/S + Space/Ctrl", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 222, 307, 204, 22, ID_KEYBOARD_DRIVING_CHECK, font_normal);
    let check_lmb_melee = pctrl!(page6, "BUTTON", "ЛКМ = удар (без оружия)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 434, 307, 184, 22, ID_LMB_MELEE_CHECK, font_normal);
    let check_flight_mouse = pctrl!(page6, "BUTTON", "Полёт мышью", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 624, 307, 160, 22, ID_FLIGHT_MOUSE_CHECK, font_normal);

    let check_map_wheel_invert = pctrl!(page6, "BUTTON", "Инверсия колеса карты", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 333, 178, 22, ID_MAP_WHEEL_INVERT_CHECK, font_normal);
    let check_mouse_raw_thread = pctrl!(page6, "BUTTON", "Выдел. Raw Mouse поток", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 222, 333, 204, 22, ID_MOUSE_RAW_THREAD_CHECK, font_normal);
    let check_keep_turn_limit = pctrl!(page6, "BUTTON", "Оставить лимит 330°/с", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 434, 333, 184, 22, ID_KEEP_TURN_LIMIT_CHECK, font_normal);
    let check_hide_pad_cursor = pctrl!(page6, "BUTTON", "Скрывать курсор (пад)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 624, 333, 160, 22, ID_HIDE_PAD_CURSOR_CHECK, font_normal);

    let check_native_actions = pctrl!(page6, "BUTTON", "Native RAGE Actions (Колесо/H/G/X/Ctrl/ПКМ авто, opt-in)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 359, 412, 22, ID_NATIVE_ACTIONS_CHECK, font_normal);
    let check_menu_mouse = pctrl!(page6, "BUTTON", "Мышь в меню (hover-to-select, opt-in)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 456, 359, 328, 22, ID_MENU_MOUSE_CHECK, font_normal);

    pctrl!(page6, "STATIC", "Клавиши в игре: F5 пешком · F6 курсор · F7 1-е лицо · F8 авто-центр · F9 оверлей · [ / ] чувств. прицела.", 0, SS_LEFT, 36, 387, 748, 18, 0, font_normal);
    pctrl!(page6, "STATIC", "Хуки геймплея ставятся только для билда 1.0.2.1 (хеш сверяется); снятие 330°/с улучшает DLSS/FG при поворотах.", 0, SS_LEFT, 36, 407, 748, 18, 0, font_normal);

    pctrl!(page6, "BUTTON", "Картинка, окно, ролики и живые иконки кнопок", 0, BS_GROUPBOX as u32, 24, 438, 772, 114, 0, font_bold);
    pctrl!(page6, "STATIC", "Яркость:", 0, SS_LEFT, 36, 463, 114, 20, 0, font_normal);
    let combo_exposure = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 154, 460, 224, 180, ID_EXPOSURE_COMBO, font_normal);
    let exposure_labels: Vec<&str> = EXPOSURE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_exposure, &exposure_labels);
    let check_no_tearing = pctrl!(page6, "BUTTON", "Без разрывов (no tearing)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 396, 462, 388, 22, ID_NO_TEARING_CHECK, font_normal);

    pctrl!(page6, "STATIC", "Заголовок окна:", 0, SS_LEFT, 36, 493, 114, 20, 0, font_normal);
    let combo_dark_title = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 154, 490, 224, 160, ID_DARK_TITLE_COMBO, font_normal);
    combo_add(combo_dark_title, &DarkTitle::ALL.map(DarkTitle::label));
    let check_skip_intro = pctrl!(page6, "BUTTON", "Пропустить интро (сразу в меню)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 396, 492, 388, 22, ID_SKIP_INTRO_CHECK, font_normal);

    pctrl!(page6, "STATIC", "Ролики Bink:", 0, SS_LEFT, 36, 523, 114, 20, 0, font_normal);
    let combo_skip_bink = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 154, 520, 224, 160, ID_SKIP_BINK_COMBO, font_normal);
    combo_add(combo_skip_bink, &SkipBink::ALL.map(SkipBink::label));
    pctrl!(page6, "STATIC", "Иконки кнопок:", 0, SS_LEFT, 396, 523, 116, 20, 0, font_normal);
    let combo_prompts = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 516, 520, 268, 200, ID_PROMPTS_COMBO, font_normal);
    combo_add(combo_prompts, &PromptsMode::ALL.map(PromptsMode::label));

    pctrl!(page6, "BUTTON", "Запуск, импорт сохранений, статистика и диагностика", 0, BS_GROUPBOX as u32, 24, 558, 772, 130, 0, font_bold);
    let check_no_advisor = pctrl!(page6, "BUTTON", "Без советника при старте (XMP/EXPO, heap)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 580, 366, 22, ID_NO_ADVISOR_CHECK, font_normal);
    let check_no_mods = pctrl!(page6, "BUTTON", "Не загружать сторонние DLL (моды)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 414, 580, 370, 22, ID_NO_MODS_CHECK, font_normal);
    pctrl!(page6, "BUTTON", "Применить live.toml", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 36, 608, 218, 28, ID_BTN_LIVE_DETAIL, font_normal);
    pctrl!(page6, "BUTTON", "Собрать логи (zip)", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 264, 608, 218, 28, ID_BTN_ZIP_LOGS, font_normal);
    pctrl!(page6, "BUTTON", "Импорт сохранений...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 492, 608, 292, 28, ID_BTN_IMPORT_SAVES, font_bold);
    pctrl!(page6, "STATIC", "Импорт проверяет целостность контейнеров SARC*/Player до переноса и создаёт резервную копию.", 0, SS_LEFT, 36, 642, 748, 18, 0, font_normal);
    let label_title_stats = pctrl!(page6, "STATIC", "", 0, SS_LEFT, 36, 663, 748, 18, ID_LABEL_TITLE_STATS, font_bold);

    // ==================== TAB 7: DualSense / HDR / HUD / F9 Overlay ====================
    pctrl!(page7, "BUTTON", "HDR10 вывод (T-HDR)", 0, BS_GROUPBOX as u32, 24, 194, 772, 102, 0, font_bold);
    let check_hdr = pctrl!(page7, "BUTTON", "Включить HDR10 вывод (VICTORY_HDR=1; multi-monitor + HDR10 метаданные + FSR FG PQ)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 217, 748, 22, ID_HDR_CHECK, font_normal);
    pctrl!(page7, "STATIC", "Пик HDR (нит):", 0, SS_LEFT, 36, 249, 114, 20, 0, font_normal);
    let combo_hdr_max_nits = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 154, 246, 224, 220, ID_HDR_MAX_NITS_COMBO, font_normal);
    let hdr_nits_labels: Vec<&str> = HDR_MAX_NITS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_hdr_max_nits, &hdr_nits_labels);
    pctrl!(page7, "STATIC", "Яркость UI (нит):", 0, SS_LEFT, 396, 249, 116, 20, 0, font_normal);
    let combo_hdr_paper_white = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 516, 246, 268, 220, ID_HDR_PAPER_WHITE_COMBO, font_normal);
    let hdr_pw_labels: Vec<&str> = HDR_PAPER_WHITE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_hdr_paper_white, &hdr_pw_labels);
    pctrl!(page7, "STATIC", "«Авто» берёт пик из EDID и 150 нит для UI; без HDR в Windows откатится в SDR.", 0, SS_LEFT, 36, 274, 748, 16, 0, font_normal);

    pctrl!(page7, "BUTTON", "Оверлей производительности F9 и баннер компиляции (VODKA)", 0, BS_GROUPBOX as u32, 24, 302, 772, 110, 0, font_bold);
    pctrl!(page7, "STATIC", "Оверлей F9:", 0, SS_LEFT, 36, 329, 114, 20, 0, font_normal);
    let combo_perf_overlay = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 154, 326, 224, 150, ID_PERF_OVERLAY_COMBO, font_normal);
    combo_add(combo_perf_overlay, &PerfOverlayMode::ALL.map(PerfOverlayMode::label));
    pctrl!(page7, "STATIC", "Тема оверлея:", 0, SS_LEFT, 396, 329, 116, 20, 0, font_normal);
    let combo_overlay_theme = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 516, 326, 268, 180, ID_OVERLAY_THEME_COMBO, font_normal);
    combo_add(combo_overlay_theme, &OverlayTheme::ALL.map(OverlayTheme::label));
    pctrl!(page7, "STATIC", "Баннер PSO:", 0, SS_LEFT, 36, 361, 114, 20, 0, font_normal);
    let combo_pipeline_banner = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 154, 358, 224, 150, ID_PIPELINE_BANNER_COMBO, font_normal);
    combo_add(combo_pipeline_banner, &PipelineBannerMode::ALL.map(PipelineBannerMode::label));
    pctrl!(page7, "STATIC", "Масштаб F9 (live):", 0, SS_LEFT, 396, 361, 116, 20, 0, font_normal);
    let combo_panel_scale = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 516, 358, 268, 180, ID_PANEL_SCALE_COMBO, font_normal);
    let panel_scale_labels: Vec<&str> = PANEL_SCALE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_panel_scale, &panel_scale_labels);
    pctrl!(page7, "STATIC", "F9 в игре: Выкл -> Компакт (FPS/FG/1% low) -> Полный (график/VRAM/CPU); масштаб применяется в live.toml.", 0, SS_LEFT, 36, 389, 748, 16, 0, font_normal);

    pctrl!(page7, "BUTTON", "Радар и HUD для Ultrawide (T-HUD, при выкл. VI-Ultrawide)", 0, BS_GROUPBOX as u32, 24, 418, 772, 76, 0, font_bold);
    pctrl!(page7, "STATIC", "Позиция радара:", 0, SS_LEFT, 36, 445, 114, 20, 0, font_normal);
    let combo_hud_placement = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 154, 442, 224, 140, ID_HUD_PLACEMENT_COMBO, font_normal);
    combo_add(combo_hud_placement, &HudPlacement::ALL.map(HudPlacement::label));
    pctrl!(page7, "STATIC", "Масштаб радара:", 0, SS_LEFT, 396, 445, 116, 20, 0, font_normal);
    let combo_hud_scale = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 516, 442, 268, 200, ID_HUD_SCALE_COMBO, font_normal);
    let hud_scale_labels: Vec<&str> = HUD_SCALE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_hud_scale, &hud_scale_labels);
    pctrl!(page7, "STATIC", "Опционально для 21:9 / 32:9 (автоматически уступает встроенному VI-Ultrawide, если тот включён).", 0, SS_LEFT, 36, 472, 748, 16, 0, font_normal);

    pctrl!(page7, "BUTTON", "PlayStation DualSense — триггеры, Haptics, тачпад и подсветка (T-DUALSENSE)", 0, BS_GROUPBOX as u32, 24, 500, 772, 174, 0, font_bold);
    pctrl!(page7, "STATIC", "Адапт. триггеры:", 0, SS_LEFT, 36, 527, 114, 20, 0, font_normal);
    let combo_ds_triggers = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 154, 524, 224, 150, ID_DS_TRIGGERS_COMBO, font_normal);
    combo_add(combo_ds_triggers, &DsTriggersMode::ALL.map(DsTriggersMode::label));
    pctrl!(page7, "STATIC", "Сила триггеров:", 0, SS_LEFT, 396, 527, 116, 20, 0, font_normal);
    let combo_ds_trigger_strength = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 516, 524, 268, 160, ID_DS_TRIGGER_STRENGTH_COMBO, font_normal);
    combo_add(combo_ds_trigger_strength, &DsTriggerStrength::ALL.map(DsTriggerStrength::label));

    pctrl!(page7, "STATIC", "Светодиод:", 0, SS_LEFT, 36, 559, 114, 20, 0, font_normal);
    let combo_ds_lightbar = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 154, 556, 224, 220, ID_DS_LIGHTBAR_COMBO, font_normal);
    combo_add(combo_ds_lightbar, &DsLightbarMode::ALL.map(DsLightbarMode::label));
    pctrl!(page7, "STATIC", "Индикатор LED:", 0, SS_LEFT, 396, 559, 116, 20, 0, font_normal);
    let combo_ds_player_leds = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 516, 556, 268, 200, ID_DS_PLAYER_LEDS_COMBO, font_normal);
    combo_add(combo_ds_player_leds, &DsPlayerLedsMode::ALL.map(DsPlayerLedsMode::label));

    pctrl!(page7, "STATIC", "Haptics (USB):", 0, SS_LEFT, 36, 591, 114, 20, 0, font_normal);
    let combo_ds_haptics = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 154, 588, 224, 150, ID_DS_HAPTICS_COMBO, font_normal);
    combo_add(combo_ds_haptics, &DsHapticsMode::ALL.map(DsHapticsMode::label));
    pctrl!(page7, "STATIC", "Тачпад:", 0, SS_LEFT, 396, 591, 116, 20, 0, font_normal);
    let combo_ds_touchpad = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 516, 588, 268, 160, ID_DS_TOUCHPAD_COMBO, font_normal);
    combo_add(combo_ds_touchpad, &DsTouchpadMode::ALL.map(DsTouchpadMode::label));

    pctrl!(page7, "STATIC", "DualSense (USB+BT без SDL3, с MAC-дедупликацией и rumble_motors=0xF). Haptics требует USB.", 0, SS_LEFT, 36, 622, 748, 18, 0, font_normal);
    pctrl!(page7, "STATIC", "Живое переключение кнопок KBM <-> PS5 <-> Xbox <-> Nintendo: выберите в «Иконки кнопок» на вкладке «Управление».", 0, SS_LEFT, 36, 644, 748, 18, 0, font_normal);

    // Push `tab_ctrl` to bottom of Z-order so page controls always paint cleanly on top.
    unsafe {
        SetWindowPos(
            tab_ctrl,
            HWND_BOTTOM,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }

    // Always-visible Action bar
    create_ctrl(hwnd, inst, "BUTTON", "ЗАПУСТИТЬ ИГРУ", 0, BS_DEFPUSHBUTTON as u32 | WS_TABSTOP, 12, 704, 218, 38, ID_BTN_LAUNCH, font_launch, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Сохранить", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 238, 707, 108, 32, ID_BTN_SAVE, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Проверить DLSS", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 354, 707, 140, 32, ID_BTN_CHECK_DLSS, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Очистить старый кэш", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 502, 707, 174, 32, ID_BTN_CLEAN_CACHE, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Сброс", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 684, 707, 124, 32, ID_BTN_RESET, font_normal, dpi);

    // Always-visible Status panel
    create_ctrl(hwnd, inst, "BUTTON", "Состояние", 0, BS_GROUPBOX as u32, 12, 750, 796, 82, 0, font_bold, dpi);
    let label_status_main = create_ctrl(hwnd, inst, "STATIC", "", 0, SS_LEFT, 24, 770, 772, 20, ID_STATUS_MAIN, font_bold, dpi);
    let label_status_hint = create_ctrl(hwnd, inst, "STATIC", "", 0, SS_LEFT, 24, 792, 772, 18, ID_STATUS_HINT, font_normal, dpi);
    let label_status_version = create_ctrl(hwnd, inst, "STATIC", "", 0, SS_LEFT, 24, 811, 772, 16, ID_STATUS_VERSION, font_normal, dpi);

    let mut state = Box::new(AppState {
        launcher_dir,
        config_path,
        font_normal,
        font_bold,
        font_launch,
        tab_ctrl,
        tab_pages: [page0, page1, page2, page3, page4, page5, page6, page7],
        active_tab: 0,
        edit_game,
        edit_sl,
        label_sl_status,
        edit_cache,
        combo_console,
        combo_res,
        combo_display,
        combo_fps,
        combo_dlss,
        combo_dlss_preset,
        combo_fsr_upscale,
        combo_framegen,
        check_dlss_rr,
        combo_dlss_rr_preset,
        check_dlss_keep_sr,
        combo_sharpen,
        combo_sharpen_mode,
        combo_mip_bias,
        combo_reflex,
        check_vsync,
        check_ultrawide,
        check_fit_bars,
        check_raw_keys,
        check_rt,
        check_hair,
        check_texguard,
        check_weather_fix,
        combo_ambient,
        combo_ambient_air,
        check_dof,
        check_vignette,
        check_aim_vignette,
        check_dark_edges,
        check_heat_haze,
        check_motion_blur,
        combo_motion_blur_scale,
        check_film_grain,
        check_lens_flares,
        combo_fov_3p_foot,
        combo_fov_3p_veh,
        combo_fov_1p_foot,
        combo_fov_1p_veh,
        check_wcnoback,
        check_earlydepth,
        check_thin,
        check_allmips,
        check_alias_view,
        check_unified_back,
        check_bvh_stub,
        check_rt_skip_const_gi,
        check_skip_defrag,
        combo_cardwin,
        combo_placed_wait,
        combo_narrow_uav,
        combo_upq,
        combo_lazy,
        combo_residency,
        check_host_float,
        check_lds_lockstep,
        check_mesh_one_dim,
        check_mesh_exact,
        check_cull_first,
        check_driver_cache_trim,
        check_hw_rt,
        check_land_capture,
        check_present_aside,
        check_gpu_detile,
        check_pooled_buffers,
        check_texture_partial,
        check_table_dedupe,
        check_occlusion_queries,
        check_view_repoint,
        check_windows_tiled,
        check_lazy_twins,
        combo_game_language,
        check_audio_async,
        combo_audio_buffer_ms,
        check_denormals,
        check_proflog,
        edit_extra,
        check_stacks_at_kill,
        check_title_watchdog_off,
        check_agility_system,
        check_byte_views,
        edit_hitch_ms,
        edit_stall_s,
        edit_aftermath,
        edit_aftermath_path,
        edit_leave_out,
        check_skip_nvprofile_prompt,
        check_loop_report,
        combo_shadow_replace,
        combo_crash_dump,
        check_safe_mode,
        check_cvv,
        check_residency_tiers,
        check_audio_lock,
        check_fg_pace,
        check_committed_rt_placed,
        edit_host_ram_floor,
        combo_kept_mips,
        combo_texture_detail,
        combo_inflate_cache,
        combo_dstorage_cache,
        check_keep_drawn,
        check_quad_wait,
        check_quad_prewarm,
        combo_preload_threads,
        combo_hold_priority,
        combo_warm_manifest,
        check_state_pool,
        check_skip_untouched,
        check_view_mirror,
        check_release_held,
        combo_descriptor_stripes,
        edit_wait_spin,
        combo_record_priority,
        check_even_pacing,
        check_parachute_guard,
        combo_draw_scale,
        combo_crowd_density,
        combo_traffic_density,
        combo_live_fps,
        combo_mouse_camera,
        check_first_person,
        check_keyboard_driving,
        combo_auto_center,
        combo_smooth_steering,
        check_lmb_melee,
        combo_ads_sens,
        combo_map_mouse,
        check_map_wheel_invert,
        check_flight_mouse,
        check_mouse_raw_thread,
        check_keep_turn_limit,
        check_native_actions,
        check_menu_mouse,
        check_hide_pad_cursor,
        combo_prompts,
        combo_exposure,
        check_no_tearing,
        combo_dark_title,
        check_skip_intro,
        combo_skip_bink,
        check_no_advisor,
        check_no_mods,
        label_title_stats,
        check_hdr,
        combo_hdr_max_nits,
        combo_hdr_paper_white,
        combo_perf_overlay,
        combo_overlay_theme,
        combo_pipeline_banner,
        combo_panel_scale,
        combo_hud_placement,
        combo_hud_scale,
        combo_ds_triggers,
        combo_ds_trigger_strength,
        combo_ds_lightbar,
        combo_ds_player_leds,
        combo_ds_haptics,
        combo_ds_touchpad,
        label_status_main,
        label_status_hint,
        label_status_version,
        populating: false,
        sl_ok: false,
    });
    state.apply_config(&initial_cfg);
    state.refresh_title_stats();
    state.switch_tab(hwnd, 0);
    if loaded_from_file {
        let msg = format!(
            "Загружены сохранённые настройки ({}).",
            state.config_path.display()
        );
        state.refresh_status(Some(&msg));
    }

    let state_ptr = Box::into_raw(state);
    unsafe { SetWindowLongPtrW(hwnd, GWL_USERDATA, state_ptr as isize) };

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }
        if unsafe { IsDialogMessageW(hwnd, &msg) } == 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
