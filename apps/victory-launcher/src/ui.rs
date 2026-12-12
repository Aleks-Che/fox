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
    GetWindowTextLengthW, GetWindowTextW, HWND_BOTTOM, IDC_ARROW, IDYES, IsDialogMessageW,
    LoadCursorW, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_YESNO, MSG,
    MessageBoxW, PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW,
    SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SendMessageW, SetWindowLongPtrW,
    SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLORSTATIC, WM_DESTROY, WM_NOTIFY, WM_SETFONT, WNDCLASSEXW,
    WS_CAPTION, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_CLIENTEDGE, WS_EX_CONTROLPARENT, WS_GROUP,
    WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

const SS_LEFT: u32 = 0;

use crate::config::{
    ADS_SENS_PRESETS, AMBIENT_AIR_PRESETS, AMBIENT_PRESETS, CARD_WINDOWS_PRESETS, CONFIG_FILE_NAME,
    ConsoleProfile, DEFAULT_HOST_RAM_FLOOR_MB, DESCRIPTOR_STRIPES_PRESETS, DarkTitle, DisplayMode,
    DlssMode, DlssPreset, DsHapticsMode, DsLightbarMode, DsPlayerLedsMode, DsTouchpadMode,
    DsTriggerStrength, DsTriggersMode, EXPOSURE_PRESETS, FpsCap, FrameGenMode, FsrUpscaleMode,
    HDR_MAX_NITS_PRESETS, HDR_PAPER_WHITE_PRESETS, HUD_SCALE_PRESETS, HudPlacement,
    KEPT_MIPS_PRESETS, LAZY_COMPARE_PRESETS, LauncherConfig, MAX_WAIT_SPIN_US, MapMouseMode,
    MouseCameraMode, NarrowUavBufMode, NvidiaShadowReplace, PRELOAD_THREADS_PRESETS,
    PipelineHoldPriority, PlacedWaitMode, PromptsMode, ResidencyPriorityMode, ResolutionPreset,
    STREAMLINE_RELEASE_URL, SkipBink, TEXTURE_DETAIL_PRESETS, UPLOAD_QUEUE_PRESETS,
    VehicleAutoCenter, WarmManifestMode, cpu_thread_budget, detected_logical_threads,
    find_game_exe, find_victory_exe, hags_enabled, inspect_streamline,
};
use crate::live;
use crate::runner::{self, NvProfileAction};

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

const ID_RT_CHECK: i32 = 301;
const ID_HAIR_CHECK: i32 = 302;
const ID_TEXGUARD_CHECK: i32 = 303;
const ID_AMBIENT_COMBO: i32 = 304;
const ID_AMBIENT_AIR_COMBO: i32 = 305;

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

// Tab 2: Wave 4 Experimental & Diagnostics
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
const ID_PROFLOG_CHECK: i32 = 406;
const ID_EXTRA_EDIT: i32 = 407;

// Tab 3: LARP Diagnostics (plan N2, N7-N11, N17)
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

// Tab 5: LARP Performance (overlap round 2: A4, A5, A6.1, A8, B7)
const ID_STATE_POOL_CHECK: i32 = 901;
const ID_SKIP_UNTOUCHED_CHECK: i32 = 902;
const ID_VIEW_MIRROR_CHECK: i32 = 903;
const ID_RELEASE_HELD_CHECK: i32 = 904;
const ID_DESCRIPTOR_STRIPES_COMBO: i32 = 905;
const ID_WAIT_SPIN_EDIT: i32 = 906;

// Tab 6: convenience round 3 (input / display / UX)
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

// Tab 7: DualSense / HDR / HUD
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
    check_fit_bars: HWND,
    check_raw_keys: HWND,
    check_rt: HWND,
    check_hair: HWND,
    check_texguard: HWND,
    combo_ambient: HWND,
    combo_ambient_air: HWND,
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
    check_proflog: HWND,
    edit_extra: HWND,
    // Tab 3: LARP diagnostics
    check_stacks_at_kill: HWND,
    check_title_watchdog_off: HWND,
    check_agility_system: HWND,
    check_byte_views: HWND,
    edit_aftermath: HWND,
    edit_aftermath_path: HWND,
    edit_leave_out: HWND,
    check_loop_report: HWND,
    combo_shadow_replace: HWND,
    // Tab 4: LARP VRAM / memory & pipeline cache
    check_cvv: HWND,
    check_residency_tiers: HWND,
    check_audio_lock: HWND,
    check_fg_pace: HWND,
    edit_host_ram_floor: HWND,
    combo_kept_mips: HWND,
    combo_texture_detail: HWND,
    check_keep_drawn: HWND,
    check_quad_wait: HWND,
    check_quad_prewarm: HWND,
    combo_preload_threads: HWND,
    combo_hold_priority: HWND,
    combo_warm_manifest: HWND,
    // Tab 5: LARP performance (overlap round 2)
    check_state_pool: HWND,
    check_skip_untouched: HWND,
    check_view_mirror: HWND,
    check_release_held: HWND,
    combo_descriptor_stripes: HWND,
    edit_wait_spin: HWND,
    // Tab 6: convenience round 3 (input / display / UX)
    combo_mouse_camera: HWND,
    check_first_person: HWND,
    check_keyboard_driving: HWND,
    combo_auto_center: HWND,
    check_lmb_melee: HWND,
    combo_ads_sens: HWND,
    combo_map_mouse: HWND,
    check_map_wheel_invert: HWND,
    check_flight_mouse: HWND,
    combo_prompts: HWND,
    combo_exposure: HWND,
    check_no_tearing: HWND,
    combo_dark_title: HWND,
    check_skip_intro: HWND,
    combo_skip_bink: HWND,
    check_no_advisor: HWND,
    check_no_mods: HWND,
    // Tab 7: DualSense / HDR / HUD
    check_hdr: HWND,
    combo_hdr_max_nits: HWND,
    combo_hdr_paper_white: HWND,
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
        set_checked(self.check_fit_bars, cfg.fit_bars);
        set_checked(self.check_raw_keys, cfg.raw_keys);
        set_checked(self.check_rt, cfg.full_rt);
        set_checked(self.check_hair, cfg.hair);
        set_checked(self.check_texguard, cfg.texture_guard_strict);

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
        set_checked(self.check_proflog, cfg.profile_log);
        set_text(self.edit_extra, &cfg.extra_env);

        // Tab 3: LARP diagnostics
        set_checked(self.check_stacks_at_kill, cfg.stacks_at_kill);
        set_checked(self.check_title_watchdog_off, cfg.title_watchdog_off);
        set_checked(self.check_agility_system, cfg.agility_system);
        set_checked(self.check_byte_views, cfg.byte_views);
        set_text(self.edit_aftermath, &cfg.aftermath_dir);
        set_text(self.edit_aftermath_path, &cfg.aftermath_path);
        set_text(self.edit_leave_out, &cfg.leave_out);
        set_checked(self.check_loop_report, cfg.loop_report);
        combo_set(self.combo_shadow_replace, cfg.nvidia_shadow_replace.index());

        // Tab 4: LARP VRAM / memory & pipeline cache
        set_checked(self.check_cvv, cfg.cvv);
        set_checked(self.check_residency_tiers, cfg.residency_tiers);
        set_checked(self.check_audio_lock, cfg.audio_lock);
        set_checked(self.check_fg_pace, cfg.fg_pace_made);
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

        // Tab 5: LARP performance (overlap round 2)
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

        // Tab 6: convenience round 3
        combo_set(self.combo_mouse_camera, cfg.mouse_camera.index());
        set_checked(self.check_first_person, cfg.first_person);
        set_checked(self.check_keyboard_driving, cfg.keyboard_driving);
        combo_set(self.combo_auto_center, cfg.vehicle_auto_center.index());
        set_checked(self.check_lmb_melee, cfg.lmb_melee);
        combo_set(
            self.combo_ads_sens,
            (cfg.ads_sens as usize).min(ADS_SENS_PRESETS.len() - 1),
        );
        combo_set(self.combo_map_mouse, cfg.map_mouse.index());
        set_checked(self.check_map_wheel_invert, cfg.map_wheel_invert);
        set_checked(self.check_flight_mouse, cfg.flight_mouse);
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

        // Tab 7: DualSense / HDR / HUD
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
        let cw_idx = combo_get(self.combo_cardwin);
        let upq_idx = combo_get(self.combo_upq);
        let lazy_idx = combo_get(self.combo_lazy);
        let kept_idx = combo_get(self.combo_kept_mips);
        let detail_idx = combo_get(self.combo_texture_detail);
        let preload_idx = combo_get(self.combo_preload_threads);
        let stripes_idx = combo_get(self.combo_descriptor_stripes);
        let hdr_nits_idx = combo_get(self.combo_hdr_max_nits);
        let hdr_pw_idx = combo_get(self.combo_hdr_paper_white);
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
        let hint = format!(
            "{}{} | {} | FG: {} | CPU {}T (U{}/L{}/T{}) | {} | Волна 4: {} вкл",
            rt, hdr_tag, upscaler, fg, threads, under, land, thin, w5a, w4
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
            ID_BTN_LIVE_DETAIL => {
                let cfg = self.read_config();
                let dir = find_victory_exe(&self.launcher_dir)
                    .and_then(|p| p.parent().map(Path::to_path_buf))
                    .unwrap_or_else(|| self.launcher_dir.clone());
                match live::write_texture_detail(&dir, cfg.texture_detail) {
                    Ok(()) => self.refresh_status(Some(&format!(
                        "Live: детализация текстур {} записана в {}",
                        cfg.texture_detail,
                        live::live_file(&dir).display()
                    ))),
                    Err(e) => {
                        msg_box(hwnd, "Live-канал", &e, MB_OK | MB_ICONERROR);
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
                let wants_dlss = cfg.dlss_mode.is_on() && cfg.fsr_upscale != FsrUpscaleMode::On;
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
                match runner::launch_game(&cfg, &self.launcher_dir) {
                    Ok(msg) => self.refresh_status(Some(&msg)),
                    Err(e) => {
                        msg_box(hwnd, "Ошибка запуска", &e, MB_OK | MB_ICONERROR);
                    }
                }
            }
            ID_GAME_EDIT | ID_SL_EDIT | ID_CACHE_EDIT | ID_AFTERMATH_EDIT
            | ID_AFTERMATH_PATH_EDIT | ID_LEAVE_OUT_EDIT | ID_HOST_RAM_FLOOR_EDIT
            | ID_WAIT_SPIN_EDIT
                if notify == EN_CHANGE as u16 =>
            {
                self.refresh_status(None);
            }
            ID_CONSOLE_COMBO | ID_RES_COMBO | ID_DISPLAY_COMBO | ID_FPS_COMBO | ID_DLSS_COMBO
            | ID_DLSS_PRESET_COMBO | ID_FSR_UPSCALE_COMBO | ID_FRAMEGEN_COMBO
            | ID_AMBIENT_COMBO | ID_AMBIENT_AIR_COMBO | ID_CARDWIN_COMBO | ID_UPQ_COMBO
            | ID_LAZY_COMBO | ID_NARROW_UAV_COMBO | ID_PLACED_WAIT_COMBO | ID_RESIDENCY_COMBO
            | ID_KEPT_MIPS_COMBO | ID_TEXTURE_DETAIL_COMBO | ID_PRELOAD_THREADS_COMBO
            | ID_HOLD_PRIORITY_COMBO | ID_WARM_MANIFEST_COMBO | ID_SHADOW_REPLACE_COMBO
            | ID_DESCRIPTOR_STRIPES_COMBO | ID_MOUSE_CAMERA_COMBO | ID_AUTO_CENTER_COMBO
            | ID_ADS_SENS_COMBO | ID_EXPOSURE_COMBO | ID_DARK_TITLE_COMBO | ID_SKIP_BINK_COMBO
            | ID_MAP_MOUSE_COMBO | ID_PROMPTS_COMBO | ID_HDR_MAX_NITS_COMBO
            | ID_HDR_PAPER_WHITE_COMBO | ID_HUD_PLACEMENT_COMBO | ID_HUD_SCALE_COMBO
            | ID_DS_TRIGGERS_COMBO | ID_DS_TRIGGER_STRENGTH_COMBO | ID_DS_LIGHTBAR_COMBO
            | ID_DS_PLAYER_LEDS_COMBO | ID_DS_HAPTICS_COMBO | ID_DS_TOUCHPAD_COMBO
                if notify == CBN_SELCHANGE as u16 =>
            {
                self.refresh_status(None);
            }
            ID_FIT_BARS_CHECK | ID_RAW_KEYS_CHECK | ID_RT_CHECK | ID_HAIR_CHECK
            | ID_TEXGUARD_CHECK | ID_WCNOBACK_CHECK | ID_EARLYDEPTH_CHECK | ID_THIN_CHECK
            | ID_ALLMIPS_CHECK | ID_ALIAS_VIEW_CHECK | ID_UNIFIED_BACK_CHECK | ID_BVH_STUB_CHECK
            | ID_RT_SKIP_CONST_GI_CHECK | ID_SKIP_DEFRAG_CHECK | ID_HOST_FLOAT_CHECK
            | ID_LDS_LOCKSTEP_CHECK | ID_MESH_ONE_DIM_CHECK | ID_HW_RT_CHECK | ID_W4_LAND_CAPTURE
            | ID_W4_PRESENT_ASIDE | ID_W4_GPU_DETILE | ID_W4_POOLED_BUFFERS
            | ID_W4_TEXTURE_PARTIAL | ID_W4_TABLE_DEDUPE | ID_W4_OCCLUSION_QUERIES
            | ID_W4_VIEW_REPOINT | ID_W4_WINDOWS_TILED | ID_W4_LAZY_TWINS | ID_PROFLOG_CHECK
            | ID_STACKS_AT_KILL_CHECK | ID_TITLE_WATCHDOG_OFF_CHECK | ID_AGILITY_SYSTEM_CHECK
            | ID_BYTE_VIEWS_CHECK | ID_CVV_CHECK | ID_RESIDENCY_TIERS_CHECK | ID_AUDIO_LOCK_CHECK
            | ID_FG_PACE_CHECK | ID_KEEP_DRAWN_CHECK | ID_QUAD_WAIT_CHECK | ID_QUAD_PREWARM_CHECK
            | ID_LOOP_REPORT_CHECK | ID_STATE_POOL_CHECK | ID_SKIP_UNTOUCHED_CHECK
            | ID_VIEW_MIRROR_CHECK | ID_RELEASE_HELD_CHECK | ID_FIRST_PERSON_CHECK
            | ID_KEYBOARD_DRIVING_CHECK | ID_LMB_MELEE_CHECK | ID_NO_TEARING_CHECK
            | ID_SKIP_INTRO_CHECK | ID_NO_ADVISOR_CHECK | ID_NO_MODS_CHECK
            | ID_MAP_WHEEL_INVERT_CHECK | ID_FLIGHT_MOUSE_CHECK | ID_HDR_CHECK =>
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
        right: s(780, dpi),
        bottom: s(776, dpi),
    };
    unsafe { AdjustWindowRectEx(&mut rect, style, 0, ex_style) };
    let win_w = rect.right - rect.left;
    let win_h = rect.bottom - rect.top;
    let scr_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let scr_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let pos_x = ((scr_w - win_w) / 2).max(20);
    let pos_y = ((scr_h - win_h) / 2).max(10);

    let title = wide(&format!(
        "VIctory Launcher — Мега-пак Волны 1–5A (Win10/11, DLSS / AMD FSR) · {}",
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
    create_ctrl(hwnd, inst, "BUTTON", "Пути и NVIDIA Streamline SDK", 0, BS_GROUPBOX as u32, 12, 10, 756, 148, 0, font_bold, dpi);
    create_ctrl(hwnd, inst, "STATIC", "Папка игры:", 0, SS_LEFT, 24, 35, 122, 20, 0, font_normal, dpi);
    let edit_game = create_ctrl(hwnd, inst, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 150, 32, 506, 24, ID_GAME_EDIT, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 662, 32, 94, 24, ID_GAME_BROWSE, font_normal, dpi);

    create_ctrl(hwnd, inst, "STATIC", "Streamline SDK:", 0, SS_LEFT, 24, 65, 122, 20, 0, font_normal, dpi);
    let edit_sl = create_ctrl(hwnd, inst, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 150, 62, 406, 24, ID_SL_EDIT, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 562, 62, 94, 24, ID_SL_BROWSE, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Скачать SDK", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 662, 62, 94, 24, ID_SL_DOWNLOAD, font_normal, dpi);
    let label_sl_status = create_ctrl(hwnd, inst, "STATIC", "", 0, SS_LEFT, 150, 90, 606, 18, ID_SL_STATUS, font_normal, dpi);

    create_ctrl(hwnd, inst, "STATIC", "Папка кеша:", 0, SS_LEFT, 24, 117, 122, 20, 0, font_normal, dpi);
    let edit_cache = create_ctrl(hwnd, inst, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 150, 114, 506, 24, ID_CACHE_EDIT, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 662, 114, 94, 24, ID_CACHE_BROWSE, font_normal, dpi);

    // Native 8-tab control (`SysTabControl32`), placed behind page controls in Z-order
    let tab_ctrl = create_ctrl(
        hwnd,
        inst,
        "SysTabControl32",
        "",
        0,
        WS_TABSTOP,
        12,
        166,
        756,
        462,
        ID_TAB_MAIN,
        font_bold,
        dpi,
    );
    tab_insert(tab_ctrl, 0, "  Графика и апскейлеры  ");
    tab_insert(tab_ctrl, 1, "  Оптимизации (Волны 1–5A)  ");
    tab_insert(tab_ctrl, 2, "  Волна 4 и логи  ");
    tab_insert(tab_ctrl, 3, "  Диагностика (LARP)  ");
    tab_insert(tab_ctrl, 4, "  VRAM и кэш (LARP)  ");
    tab_insert(tab_ctrl, 5, "  Производительность (LARP)  ");
    tab_insert(tab_ctrl, 6, "  Удобства (раунд 3)  ");
    tab_insert(tab_ctrl, 7, "  DualSense / HDR / HUD  ");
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

    // ==================== TAB 0: Graphics, Upscalers & Visuals ====================
    pctrl!(page0, "BUTTON", "Дисплей, DLSS / AMD FSR и Frame Generation", 0, BS_GROUPBOX as u32, 24, 202, 732, 222, 0, font_bold);

    pctrl!(page0, "STATIC", "Профиль консоли:", 0, SS_LEFT, 36, 229, 116, 20, 0, font_normal);
    let combo_console = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 156, 226, 212, 160, ID_CONSOLE_COMBO, font_normal);
    combo_add(combo_console, &ConsoleProfile::ALL.map(ConsoleProfile::label));

    pctrl!(page0, "STATIC", "Разрешение:", 0, SS_LEFT, 384, 229, 114, 20, 0, font_normal);
    let combo_res = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 502, 226, 242, 180, ID_RES_COMBO, font_normal);
    combo_add(combo_res, &ResolutionPreset::ALL.map(ResolutionPreset::label));

    pctrl!(page0, "STATIC", "Режим окна:", 0, SS_LEFT, 36, 261, 116, 20, 0, font_normal);
    let combo_display = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 156, 258, 212, 160, ID_DISPLAY_COMBO, font_normal);
    combo_add(combo_display, &DisplayMode::ALL.map(DisplayMode::label));

    pctrl!(page0, "STATIC", "Лимит FPS:", 0, SS_LEFT, 384, 261, 114, 20, 0, font_normal);
    let combo_fps = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 502, 258, 242, 180, ID_FPS_COMBO, font_normal);
    combo_add(combo_fps, &FpsCap::ALL.map(FpsCap::label));

    pctrl!(page0, "STATIC", "DLSS / Масштаб:", 0, SS_LEFT, 36, 293, 116, 20, 0, font_normal);
    let combo_dlss = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 156, 290, 212, 200, ID_DLSS_COMBO, font_normal);
    combo_add(combo_dlss, &DlssMode::ALL.map(DlssMode::label));

    pctrl!(page0, "STATIC", "Пресет DLSS:", 0, SS_LEFT, 384, 293, 114, 20, 0, font_normal);
    let combo_dlss_preset = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 502, 290, 242, 180, ID_DLSS_PRESET_COMBO, font_normal);
    combo_add(combo_dlss_preset, &DlssPreset::ALL.map(DlssPreset::label));

    pctrl!(page0, "STATIC", "AMD FSR 3.1/4:", 0, SS_LEFT, 36, 325, 116, 20, 0, font_normal);
    let combo_fsr_upscale = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 156, 322, 256, 160, ID_FSR_UPSCALE_COMBO, font_normal);
    combo_add(combo_fsr_upscale, &FsrUpscaleMode::ALL.map(FsrUpscaleMode::label));
    pctrl!(page0, "STATIC", "Масштаб FSR задаётся полем «DLSS / Масштаб»", 0, SS_LEFT, 422, 326, 322, 20, 0, font_normal);

    pctrl!(page0, "STATIC", "Frame Generation:", 0, SS_LEFT, 36, 357, 116, 20, 0, font_normal);
    let combo_framegen = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 156, 354, 324, 220, ID_FRAMEGEN_COMBO, font_normal);
    combo_add(combo_framegen, &FrameGenMode::ALL.map(FrameGenMode::label));
    let hags_text = match hags_enabled() {
        Some(true) => "HAGS ВКЛ — DLSS FG готов к работе",
        Some(false) => "HAGS ВЫКЛ (нужен DLSS FG; FSR3 без HAGS)",
        None => "DLSS FG требует HAGS; FSR 3 — любая GPU",
    };
    pctrl!(page0, "STATIC", hags_text, 0, SS_LEFT, 490, 358, 254, 20, 0, font_normal);

    let check_fit_bars = pctrl!(page0, "BUTTON", "Поля (letterbox) вместо растягивания (FIT_BARS)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 390, 350, 22, ID_FIT_BARS_CHECK, font_normal);
    let check_raw_keys = pctrl!(page0, "BUTTON", "Raw Input клавиатуры (VICTORY_RAW_KEYS)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 396, 390, 348, 22, ID_RAW_KEYS_CHECK, font_normal);

    pctrl!(page0, "BUTTON", "Трассировка лучей и качество картинки", 0, BS_GROUPBOX as u32, 24, 432, 732, 104, 0, font_bold);
    let check_rt = pctrl!(page0, "BUTTON", "Полный Ray Tracing (BVH Builder)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 456, 244, 22, ID_RT_CHECK, font_normal);
    let check_hair = pctrl!(page0, "BUTTON", "Волосы (VICTORY_HAIR=1)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 288, 456, 194, 22, ID_HAIR_CHECK, font_normal);
    let check_texguard = pctrl!(page0, "BUTTON", "Перехеш текстур каждый кадр (-CPU)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 490, 456, 254, 22, ID_TEXGUARD_CHECK, font_normal);

    pctrl!(page0, "STATIC", "Освещение Ambient:", 0, SS_LEFT, 36, 495, 116, 20, 0, font_normal);
    let combo_ambient = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 156, 492, 212, 150, ID_AMBIENT_COMBO, font_normal);
    let amb_labels: Vec<&str> = AMBIENT_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_ambient, &amb_labels);

    pctrl!(page0, "STATIC", "Ambient Air:", 0, SS_LEFT, 384, 495, 114, 20, 0, font_normal);
    let combo_ambient_air = pctrl!(page0, "COMBOBOX", "", 0, combo_style, 502, 492, 242, 150, ID_AMBIENT_AIR_COMBO, font_normal);
    let air_labels: Vec<&str> = AMBIENT_AIR_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_ambient_air, &air_labels);

    // ==================== TAB 1: Optimizations (Waves 1-5A) ====================
    pctrl!(page1, "BUTTON", "Ядро GPU, память, барьеры и No-RT ускорители", 0, BS_GROUPBOX as u32, 24, 202, 732, 222, 0, font_bold);
    let check_wcnoback = pctrl!(page1, "BUTTON", "WC No-Back (>=1 МБ GPU)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 226, 194, 22, ID_WCNOBACK_CHECK, font_normal);
    let check_earlydepth = pctrl!(page1, "BUTTON", "Early Depth-Stencil", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 236, 226, 146, 22, ID_EARLYDEPTH_CHECK, font_normal);
    let check_thin = pctrl!(page1, "BUTTON", "Асинхр. списки (THIN=1)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 388, 226, 170, 22, ID_THIN_CHECK, font_normal);
    let check_allmips = pctrl!(page1, "BUTTON", "Все мипы (24–32 ГБ)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 564, 226, 180, 22, ID_ALLMIPS_CHECK, font_normal);

    let check_alias_view = pctrl!(page1, "BUTTON", "Alias View (-3.8 мс, Dev10)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 254, 224, 22, ID_ALIAS_VIEW_CHECK, font_normal);
    let check_unified_back = pctrl!(page1, "BUTTON", "Unified Back (No-RT, -5..8%)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 266, 254, 224, 22, ID_UNIFIED_BACK_CHECK, font_normal);
    let check_bvh_stub = pctrl!(page1, "BUTTON", "BVH Stub (No-RT, -350 disp.)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 496, 254, 248, 22, ID_BVH_STUB_CHECK, font_normal);

    let check_rt_skip_const_gi = pctrl!(page1, "BUTTON", "Skip Const GI (No-RT, +GPU)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 282, 224, 22, ID_RT_SKIP_CONST_GI_CHECK, font_normal);
    let check_skip_defrag = pctrl!(page1, "BUTTON", "Пропустить DefragHeap + Heat Haze (-15 мс GPU)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 266, 282, 478, 22, ID_SKIP_DEFRAG_CHECK, font_normal);

    pctrl!(page1, "STATIC", "Окна в VRAM:", 0, SS_LEFT, 36, 319, 116, 20, 0, font_normal);
    let combo_cardwin = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 156, 316, 218, 180, ID_CARDWIN_COMBO, font_normal);
    let cw_labels: Vec<&str> = CARD_WINDOWS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_cardwin, &cw_labels);

    pctrl!(page1, "STATIC", "Placed Wait:", 0, SS_LEFT, 386, 319, 112, 20, 0, font_normal);
    let combo_placed_wait = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 502, 316, 242, 160, ID_PLACED_WAIT_COMBO, font_normal);
    combo_add(combo_placed_wait, &PlacedWaitMode::ALL.map(PlacedWaitMode::label));

    pctrl!(page1, "STATIC", "Narrow UAV Buf:", 0, SS_LEFT, 36, 351, 116, 20, 0, font_normal);
    let combo_narrow_uav = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 156, 348, 218, 150, ID_NARROW_UAV_COMBO, font_normal);
    combo_add(combo_narrow_uav, &NarrowUavBufMode::ALL.map(NarrowUavBufMode::label));

    pctrl!(page1, "STATIC", "Copy Queue DMA:", 0, SS_LEFT, 386, 351, 112, 20, 0, font_normal);
    let combo_upq = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 502, 348, 242, 160, ID_UPQ_COMBO, font_normal);
    let upq_labels: Vec<&str> = UPLOAD_QUEUE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_upq, &upq_labels);

    pctrl!(page1, "STATIC", "Ленивое сравн.:", 0, SS_LEFT, 36, 383, 116, 20, 0, font_normal);
    let combo_lazy = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 156, 380, 218, 160, ID_LAZY_COMBO, font_normal);
    let lazy_labels: Vec<&str> = LAZY_COMPARE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_lazy, &lazy_labels);

    pctrl!(page1, "STATIC", "Residency Prio:", 0, SS_LEFT, 386, 383, 112, 20, 0, font_normal);
    let combo_residency = pctrl!(page1, "COMBOBOX", "", 0, combo_style, 502, 380, 242, 160, ID_RESIDENCY_COMBO, font_normal);
    combo_add(combo_residency, &ResidencyPriorityMode::ALL.map(ResidencyPriorityMode::label));

    pctrl!(page1, "BUTTON", "Шейдерный компилятор (Волна 5A) и геометрия", 0, BS_GROUPBOX as u32, 24, 432, 732, 104, 0, font_bold);
    let check_host_float = pctrl!(page1, "BUTTON", "Wave 5A Host Float (NVIDIA, быстрее DXIL)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 456, 336, 22, ID_HOST_FLOAT_CHECK, font_normal);
    let check_lds_lockstep = pctrl!(page1, "BUTTON", "LDS Lockstep Wave64 (точные барьеры LDS)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 386, 456, 358, 22, ID_LDS_LOCKSTEP_CHECK, font_normal);
    let check_mesh_one_dim = pctrl!(page1, "BUTTON", "Mesh 1D Clamp (VICTORY_MESH_ONE_DIM)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 484, 336, 22, ID_MESH_ONE_DIM_CHECK, font_normal);
    pctrl!(page1, "STATIC", "Изменение Host Float / LDS Lockstep перегреет кэш шейдеров", 0, SS_LEFT, 386, 487, 358, 18, 0, font_normal);
    pctrl!(page1, "STATIC", "Быстрый откат при артефактах: снимите Host Float, Alias View, Unified Back или Placed Wait -> Выкл", 0, SS_LEFT, 36, 511, 708, 18, 0, font_normal);

    pctrl!(page1, "BUTTON", "Аппаратный Ray Tracing (C2 HWRT — DXR 1.1 Inline RayQuery)", 0, BS_GROUPBOX as u32, 24, 544, 732, 76, 0, font_bold);
    let check_hw_rt = pctrl!(page1, "BUTTON", "Аппаратный RayQuery DXR 1.1 (VICTORY_HW_RT=1, нужен Full RT)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 568, 708, 22, ID_HW_RT_CHECK, font_normal);
    pctrl!(page1, "STATIC", "Опционально (по умолчанию выкл). Перекомпилирует только RT-шейдеры; на GPU без Tier 1.1 откатится в софт.", 0, SS_LEFT, 36, 594, 708, 18, 0, font_normal);

    // ==================== TAB 2: Wave 4 Experimental & Diagnostics ====================
    pctrl!(page2, "BUTTON", "Экспериментальные opt-in оптимизации Волны 4 (по умолчанию выкл — включайте по одной)", 0, BS_GROUPBOX as u32, 24, 202, 732, 190, 0, font_bold);
    let check_land_capture = pctrl!(page2, "BUTTON", "Land Capture — 1 проход copy-back на GPU", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 228, 346, 22, ID_W4_LAND_CAPTURE, font_normal);
    let check_present_aside = pctrl!(page2, "BUTTON", "Present Aside — отдельный поток Present (FG)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 258, 346, 22, ID_W4_PRESENT_ASIDE, font_normal);
    let check_gpu_detile = pctrl!(page2, "BUTTON", "GPU Detile — детайлинг текстур на GPU", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 288, 346, 22, ID_W4_GPU_DETILE, font_normal);
    let check_pooled_buffers = pctrl!(page2, "BUTTON", "Pooled Buffers — пул буферов D3D12", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 318, 346, 22, ID_W4_POOLED_BUFFERS, font_normal);
    let check_texture_partial = pctrl!(page2, "BUTTON", "Partial Texture Update — только грязные тайлы", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 348, 346, 22, ID_W4_TEXTURE_PARTIAL, font_normal);

    let check_table_dedupe = pctrl!(page2, "BUTTON", "Table Dedupe — экономия дескрипторов", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 228, 350, 22, ID_W4_TABLE_DEDUPE, font_normal);
    let check_occlusion_queries = pctrl!(page2, "BUTTON", "GPU Occlusion Queries — отсечение невидимого", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 258, 350, 22, ID_W4_OCCLUSION_QUERIES, font_normal);
    let check_view_repoint = pctrl!(page2, "BUTTON", "View Repoint — перепривязка orphaned-слотов", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 288, 350, 22, ID_W4_VIEW_REPOINT, font_normal);
    let check_windows_tiled = pctrl!(page2, "BUTTON", "Tiled VRAM Windows — меньше пиков VRAM", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 318, 350, 22, ID_W4_WINDOWS_TILED, font_normal);
    let check_lazy_twins = pctrl!(page2, "BUTTON", "Lazy Twins — экономия VRAM на алиасах", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 348, 350, 22, ID_W4_LAZY_TWINS, font_normal);

    pctrl!(page2, "BUTTON", "Логирование и произвольные переменные среды", 0, BS_GROUPBOX as u32, 24, 400, 732, 136, 0, font_bold);
    let check_proflog = pctrl!(page2, "BUTTON", "Профиль-лог INFO (писать last-run-prof-rt.log + учёт VRAM)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 424, 520, 22, ID_PROFLOG_CHECK, font_normal);
    pctrl!(page2, "STATIC", "Доп. переменные:", 0, SS_LEFT, 36, 461, 116, 20, 0, font_normal);
    let edit_extra = pctrl!(page2, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 156, 458, 588, 24, ID_EXTRA_EDIT, font_normal);
    pctrl!(page2, "STATIC", "Пример: AMBIENT=constant:0.7; TEXSPK_PASS_MS=4; VICTORY_HOST_FLOAT=0 (переопределяет всё выше)", 0, SS_LEFT, 156, 490, 588, 18, 0, font_normal);

    // ==================== TAB 3: LARP Diagnostics (N2, N7-N11, N17) ====================
    pctrl!(page3, "BUTTON", "Диагностика LARP (N2, N7–N11) — по умолчанию всё как раньше", 0, BS_GROUPBOX as u32, 24, 202, 732, 222, 0, font_bold);
    let check_stacks_at_kill = pctrl!(page3, "BUTTON", "Стеки потоков при watchdog-kill (N8)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 228, 346, 22, ID_STACKS_AT_KILL_CHECK, font_normal);
    let check_title_watchdog_off = pctrl!(page3, "BUTTON", "Отключить watchdog тайтла (N9)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 228, 350, 22, ID_TITLE_WATCHDOG_OFF_CHECK, font_normal);
    let check_agility_system = pctrl!(page3, "BUTTON", "Системный Agility runtime (N10)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 258, 346, 22, ID_AGILITY_SYSTEM_CHECK, font_normal);
    let check_byte_views = pctrl!(page3, "BUTTON", "Байтовые offset-вьюхи (N2, Device15)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 258, 350, 22, ID_BYTE_VIEWS_CHECK, font_normal);
    pctrl!(page3, "STATIC", "N9: реальное зависание останется зависанием. N10: SM 6.6 на Win10 перестаёт работать.", 0, SS_LEFT, 36, 286, 708, 18, 0, font_normal);

    pctrl!(page3, "STATIC", "Aftermath дампы:", 0, SS_LEFT, 36, 316, 116, 20, 0, font_normal);
    let edit_aftermath = pctrl!(page3, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 156, 312, 480, 24, ID_AFTERMATH_EDIT, font_normal);
    pctrl!(page3, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 642, 312, 102, 24, ID_AFTERMATH_BROWSE, font_normal);

    pctrl!(page3, "STATIC", "Aftermath DLL:", 0, SS_LEFT, 36, 348, 116, 20, 0, font_normal);
    let edit_aftermath_path = pctrl!(page3, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 156, 344, 480, 24, ID_AFTERMATH_PATH_EDIT, font_normal);
    pctrl!(page3, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 642, 344, 102, 24, ID_AFTERMATH_PATH_BROWSE, font_normal);

    pctrl!(page3, "STATIC", "Пропуск шейдеров:", 0, SS_LEFT, 36, 380, 116, 20, 0, font_normal);
    let edit_leave_out = pctrl!(page3, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 156, 376, 588, 24, ID_LEAVE_OUT_EDIT, font_normal);
    pctrl!(page3, "STATIC", "N11: хэши 16-hex через запятую. N7: пусто = выкл; DLL ищется в «Aftermath DLL» или рядом с exe.", 0, SS_LEFT, 36, 404, 708, 16, 0, font_normal);

    pctrl!(page3, "BUTTON", "NVIDIA shader heap (nv-profile, N17)", 0, BS_GROUPBOX as u32, 24, 432, 732, 104, 0, font_bold);
    pctrl!(page3, "BUTTON", "Показать текущий", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP | WS_GROUP, 36, 456, 160, 28, ID_BTN_NV_SHOW, font_normal);
    pctrl!(page3, "BUTTON", "Применить 1024 МБ", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 204, 456, 180, 28, ID_BTN_NV_1024, font_normal);
    pctrl!(page3, "BUTTON", "Применить 2048 МБ", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 392, 456, 180, 28, ID_BTN_NV_2048, font_normal);
    pctrl!(page3, "BUTTON", "Снять профиль", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 580, 456, 164, 28, ID_BTN_NV_REMOVE, font_normal);
    pctrl!(page3, "STATIC", "Первый fix для 0x887A0005 на NVIDIA. «Показать» — без Admin; применить/снять — нужен Admin (UAC).", 0, SS_LEFT, 36, 492, 708, 18, 0, font_normal);

    pctrl!(page3, "BUTTON", "Диагностика раунда 2 (loop report, тени Blackwell)", 0, BS_GROUPBOX as u32, 24, 544, 732, 76, 0, font_bold);
    let check_loop_report = pctrl!(page3, "BUTTON", "Loop report-буфер циклов (diagnostics)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 570, 346, 22, ID_LOOP_REPORT_CHECK, font_normal);
    pctrl!(page3, "STATIC", "Shadow policy:", 0, SS_LEFT, 394, 573, 100, 20, 0, font_normal);
    let combo_shadow_replace = pctrl!(page3, "COMBOBOX", "", 0, combo_style, 502, 570, 242, 180, ID_SHADOW_REPLACE_COMBO, font_normal);
    combo_add(combo_shadow_replace, &NvidiaShadowReplace::ALL.map(NvidiaShadowReplace::label));
    pctrl!(page3, "STATIC", "LOOP_REPORT: только diagnostics-сборки. SHADOW_REPLACE (B12): эффект требует замера на RTX 5090.", 0, SS_LEFT, 36, 598, 708, 16, 0, font_normal);

    // ==================== TAB 4: LARP VRAM / memory & pipeline cache ====================
    pctrl!(page4, "BUTTON", "VRAM и память (N1, N3–N6, N22, N23)", 0, BS_GROUPBOX as u32, 24, 202, 732, 196, 0, font_bold);
    let check_cvv = pctrl!(page4, "BUTTON", "CPU-Visible VRAM (N1, со след. старта)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 228, 346, 22, ID_CVV_CHECK, font_normal);
    let check_residency_tiers = pctrl!(page4, "BUTTON", "4 тира residency-приоритетов (N3)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 228, 350, 22, ID_RESIDENCY_TIERS_CHECK, font_normal);
    let check_audio_lock = pctrl!(page4, "BUTTON", "VirtualLock аудио-страниц (N22)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 258, 346, 22, ID_AUDIO_LOCK_CHECK, font_normal);
    let check_fg_pace = pctrl!(page4, "BUTTON", "FG-пейсинг от готовности GPU (N23)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 258, 350, 22, ID_FG_PACE_CHECK, font_normal);

    pctrl!(page4, "STATIC", "Пол RAM, МБ:", 0, SS_LEFT, 36, 295, 116, 20, 0, font_normal);
    let edit_host_ram_floor = pctrl!(page4, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | ES_NUMBER as u32 | WS_TABSTOP, 156, 292, 80, 24, ID_HOST_RAM_FLOOR_EDIT, font_normal);
    pctrl!(page4, "STATIC", "0 = выкл (деф. 768)", 0, SS_LEFT, 244, 295, 140, 18, 0, font_normal);

    pctrl!(page4, "STATIC", "Кэш mip'ов:", 0, SS_LEFT, 394, 295, 100, 20, 0, font_normal);
    let combo_kept_mips = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 502, 292, 242, 200, ID_KEPT_MIPS_COMBO, font_normal);
    let kept_labels: Vec<&str> = KEPT_MIPS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_kept_mips, &kept_labels);

    pctrl!(page4, "STATIC", "Детализация:", 0, SS_LEFT, 36, 327, 116, 20, 0, font_normal);
    let combo_texture_detail = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 156, 324, 218, 150, ID_TEXTURE_DETAIL_COMBO, font_normal);
    let detail_labels: Vec<&str> = TEXTURE_DETAIL_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_texture_detail, &detail_labels);
    pctrl!(page4, "STATIC", "N6: картинка грубее на всех дистанциях", 0, SS_LEFT, 386, 327, 358, 18, 0, font_normal);

    pctrl!(page4, "STATIC", "CVV (N1): только NVIDIA + ReBAR (>256 МБ BAR) без GPU-Upload-heap; применяется со следующего старта.", 0, SS_LEFT, 36, 358, 708, 18, 0, font_normal);
    pctrl!(page4, "STATIC", "Кэш mip'ов (N5) — агрессивный клапан: «Off» полностью откатывает трим; «0» отключает кэш.", 0, SS_LEFT, 36, 378, 708, 18, 0, font_normal);

    pctrl!(page4, "BUTTON", "Кэш пайплайнов (N18–N21)", 0, BS_GROUPBOX as u32, 24, 406, 732, 130, 0, font_bold);
    let check_keep_drawn = pctrl!(page4, "BUTTON", "Hot-PSO residency drawn-pipelines (N19)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 430, 346, 22, ID_KEEP_DRAWN_CHECK, font_normal);
    let check_quad_wait = pctrl!(page4, "BUTTON", "Ждать quad-mask варианты (N20)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 430, 350, 22, ID_QUAD_WAIT_CHECK, font_normal);
    let check_quad_prewarm = pctrl!(page4, "BUTTON", "Прогрев quad-вариантов (N20, opt-in)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 460, 346, 22, ID_QUAD_PREWARM_CHECK, font_normal);

    pctrl!(page4, "STATIC", "Preload threads:", 0, SS_LEFT, 394, 463, 100, 20, 0, font_normal);
    let combo_preload_threads = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 502, 460, 242, 220, ID_PRELOAD_THREADS_COMBO, font_normal);
    let preload_labels: Vec<&str> = PRELOAD_THREADS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_preload_threads, &preload_labels);

    pctrl!(page4, "STATIC", "Warm-манифест:", 0, SS_LEFT, 36, 495, 116, 20, 0, font_normal);
    let combo_warm_manifest = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 156, 492, 218, 150, ID_WARM_MANIFEST_COMBO, font_normal);
    combo_add(combo_warm_manifest, &WarmManifestMode::ALL.map(WarmManifestMode::label));

    pctrl!(page4, "STATIC", "Hold prio:", 0, SS_LEFT, 386, 495, 100, 20, 0, font_normal);
    let combo_hold_priority = pctrl!(page4, "COMBOBOX", "", 0, combo_style, 502, 492, 242, 150, ID_HOLD_PRIORITY_COMBO, font_normal);
    combo_add(combo_hold_priority, &PipelineHoldPriority::ALL.map(PipelineHoldPriority::label));

    // ==================== TAB 5: LARP Performance (overlap round 2) ====================
    pctrl!(page5, "BUTTON", "Производительность раунда 2 (A4–A8, B7) — дефолты как в рантайме", 0, BS_GROUPBOX as u32, 24, 202, 732, 214, 0, font_bold);
    let check_state_pool = pctrl!(page5, "BUTTON", "Пул draw::State (A5, снять = откат)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 228, 346, 22, ID_STATE_POOL_CHECK, font_normal);
    let check_skip_untouched = pctrl!(page5, "BUTTON", "Пропуск пустых title-списков (A8, opt-in)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 228, 350, 22, ID_SKIP_UNTOUCHED_CHECK, font_normal);
    pctrl!(page5, "STATIC", "A8: включать только после A/B на риге — пропуск нетронутых списков меняет поведение submit.", 0, SS_LEFT, 36, 256, 708, 18, 0, font_normal);

    let check_view_mirror = pctrl!(page5, "BUTTON", "Зеркало null_kind дескрипторов (A6.1)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 284, 346, 22, ID_VIEW_MIRROR_CHECK, font_normal);
    let check_release_held = pctrl!(page5, "BUTTON", "Гигиена COM-reaper (A4, байт-бюджет)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 394, 284, 350, 22, ID_RELEASE_HELD_CHECK, font_normal);

    pctrl!(page5, "STATIC", "Шарды локов Made:", 0, SS_LEFT, 36, 321, 116, 20, 0, font_normal);
    let combo_descriptor_stripes = pctrl!(page5, "COMBOBOX", "", 0, combo_style, 156, 318, 218, 150, ID_DESCRIPTOR_STRIPES_COMBO, font_normal);
    let stripes_labels: Vec<&str> = DESCRIPTOR_STRIPES_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_descriptor_stripes, &stripes_labels);
    pctrl!(page5, "STATIC", "B7: применяется с рестарта; mode 2 +1 МБ/хип", 0, SS_LEFT, 386, 321, 358, 18, 0, font_normal);

    pctrl!(page5, "STATIC", "Спин wait, мкс:", 0, SS_LEFT, 36, 353, 116, 20, 0, font_normal);
    let edit_wait_spin = pctrl!(page5, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | ES_NUMBER as u32 | WS_TABSTOP, 156, 350, 80, 24, ID_WAIT_SPIN_EDIT, font_normal);
    pctrl!(page5, "STATIC", "0 = выкл (деф.), макс. 200", 0, SS_LEFT, 244, 353, 140, 18, 0, font_normal);
    pctrl!(page5, "STATIC", "WAIT_SPIN_US может воровать CPU у workers на 8C/16T — включайте только после A/B. 0 = хуки не ставятся.", 0, SS_LEFT, 36, 382, 708, 18, 0, font_normal);

    // ==================== TAB 6: Convenience round 3 ====================
    pctrl!(page6, "BUTTON", "Камера, управление и ввод", 0, BS_GROUPBOX as u32, 24, 200, 732, 166, 0, font_bold);
    pctrl!(page6, "STATIC", "Камера мыши:", 0, SS_LEFT, 36, 225, 116, 20, 0, font_normal);
    let combo_mouse_camera = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 156, 222, 218, 160, ID_MOUSE_CAMERA_COMBO, font_normal);
    combo_add(combo_mouse_camera, &MouseCameraMode::ALL.map(MouseCameraMode::label));
    pctrl!(page6, "STATIC", "Авто-центр камеры:", 0, SS_LEFT, 386, 225, 122, 20, 0, font_normal);
    let combo_auto_center = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 512, 222, 232, 160, ID_AUTO_CENTER_COMBO, font_normal);
    combo_add(combo_auto_center, &VehicleAutoCenter::ALL.map(VehicleAutoCenter::label));

    pctrl!(page6, "STATIC", "Мышь на карте:", 0, SS_LEFT, 36, 257, 116, 20, 0, font_normal);
    let combo_map_mouse = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 156, 254, 218, 160, ID_MAP_MOUSE_COMBO, font_normal);
    combo_add(combo_map_mouse, &MapMouseMode::ALL.map(MapMouseMode::label));
    pctrl!(page6, "STATIC", "Чувств. в прицеле:", 0, SS_LEFT, 386, 257, 122, 20, 0, font_normal);
    let combo_ads_sens = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 512, 254, 232, 160, ID_ADS_SENS_COMBO, font_normal);
    let ads_labels: Vec<&str> = ADS_SENS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_ads_sens, &ads_labels);

    let check_first_person = pctrl!(page6, "BUTTON", "Вид от первого лица (F7)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 286, 228, 22, ID_FIRST_PERSON_CHECK, font_normal);
    let check_keyboard_driving = pctrl!(page6, "BUTTON", "Вождение с клавиатуры (W/S)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 270, 286, 254, 22, ID_KEYBOARD_DRIVING_CHECK, font_normal);
    let check_lmb_melee = pctrl!(page6, "BUTTON", "ЛКМ = удар (без оружия)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 530, 286, 214, 22, ID_LMB_MELEE_CHECK, font_normal);

    let check_map_wheel_invert = pctrl!(page6, "BUTTON", "Инверсия колеса на карте", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 36, 314, 256, 22, ID_MAP_WHEEL_INVERT_CHECK, font_normal);
    let check_flight_mouse = pctrl!(page6, "BUTTON", "Управление полётом мышью (VICTORY_FLIGHT_MOUSE)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 298, 314, 446, 22, ID_FLIGHT_MOUSE_CHECK, font_normal);
    pctrl!(page6, "STATIC", "Хуки геймплея ставятся только для билда 1.0.2.1 (хеш сверяется); на другом билде они сами отключаются.", 0, SS_LEFT, 36, 342, 708, 16, 0, font_normal);

    pctrl!(page6, "BUTTON", "Картинка, окно, ролики и иконки кнопок", 0, BS_GROUPBOX as u32, 24, 374, 732, 122, 0, font_bold);
    pctrl!(page6, "STATIC", "Яркость:", 0, SS_LEFT, 36, 401, 116, 20, 0, font_normal);
    let combo_exposure = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 156, 398, 218, 180, ID_EXPOSURE_COMBO, font_normal);
    let exposure_labels: Vec<&str> = EXPOSURE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_exposure, &exposure_labels);
    let check_no_tearing = pctrl!(page6, "BUTTON", "Без разрывов (vsync, без tearing)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 386, 400, 358, 22, ID_NO_TEARING_CHECK, font_normal);

    pctrl!(page6, "STATIC", "Заголовок окна:", 0, SS_LEFT, 36, 433, 116, 20, 0, font_normal);
    let combo_dark_title = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 156, 430, 218, 160, ID_DARK_TITLE_COMBO, font_normal);
    combo_add(combo_dark_title, &DarkTitle::ALL.map(DarkTitle::label));
    let check_skip_intro = pctrl!(page6, "BUTTON", "Пропустить интро (сразу в меню)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 386, 432, 358, 22, ID_SKIP_INTRO_CHECK, font_normal);

    pctrl!(page6, "STATIC", "Ролики Bink:", 0, SS_LEFT, 36, 465, 116, 20, 0, font_normal);
    let combo_skip_bink = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 156, 462, 218, 160, ID_SKIP_BINK_COMBO, font_normal);
    combo_add(combo_skip_bink, &SkipBink::ALL.map(SkipBink::label));
    pctrl!(page6, "STATIC", "Иконки кнопок:", 0, SS_LEFT, 386, 465, 122, 20, 0, font_normal);
    let combo_prompts = pctrl!(page6, "COMBOBOX", "", 0, combo_style, 512, 462, 232, 180, ID_PROMPTS_COMBO, font_normal);
    combo_add(combo_prompts, &PromptsMode::ALL.map(PromptsMode::label));

    pctrl!(page6, "BUTTON", "Запуск и диагностика", 0, BS_GROUPBOX as u32, 24, 504, 732, 116, 0, font_bold);
    let check_no_advisor = pctrl!(page6, "BUTTON", "Без советника при старте (XMP/EXPO, heap)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 528, 340, 22, ID_NO_ADVISOR_CHECK, font_normal);
    let check_no_mods = pctrl!(page6, "BUTTON", "Не загружать сторонние DLL (моды)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 386, 528, 358, 22, ID_NO_MODS_CHECK, font_normal);
    pctrl!(page6, "BUTTON", "Применить детализацию текстур в игре (live)", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 36, 558, 330, 28, ID_BTN_LIVE_DETAIL, font_normal);
    pctrl!(page6, "BUTTON", "Собрать логи (zip)", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 386, 558, 200, 28, ID_BTN_ZIP_LOGS, font_normal);
    pctrl!(page6, "STATIC", "Live: игра читает live.toml рядом с victory.exe раз в 0.5 с; уровень берётся с вкладки «VRAM и кэш».", 0, SS_LEFT, 36, 594, 708, 18, 0, font_normal);

    // ==================== TAB 7: DualSense / HDR / HUD ====================
    pctrl!(page7, "BUTTON", "HDR10 вывод (T-HDR)", 0, BS_GROUPBOX as u32, 24, 202, 732, 114, 0, font_bold);
    let check_hdr = pctrl!(page7, "BUTTON", "Включить HDR10 вывод (VICTORY_HDR=1, требуется включённый HDR в Windows)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 36, 226, 708, 22, ID_HDR_CHECK, font_normal);
    pctrl!(page7, "STATIC", "Пик HDR (нит):", 0, SS_LEFT, 36, 261, 116, 20, 0, font_normal);
    let combo_hdr_max_nits = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 156, 258, 218, 220, ID_HDR_MAX_NITS_COMBO, font_normal);
    let hdr_nits_labels: Vec<&str> = HDR_MAX_NITS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_hdr_max_nits, &hdr_nits_labels);
    pctrl!(page7, "STATIC", "Яркость UI (нит):", 0, SS_LEFT, 386, 261, 122, 20, 0, font_normal);
    let combo_hdr_paper_white = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 512, 258, 232, 220, ID_HDR_PAPER_WHITE_COMBO, font_normal);
    let hdr_pw_labels: Vec<&str> = HDR_PAPER_WHITE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_hdr_paper_white, &hdr_pw_labels);
    pctrl!(page7, "STATIC", "По умолчанию выкл. «Авто» берёт пик из EDID монитора и 150 нит для UI; без HDR в Windows откатится в SDR.", 0, SS_LEFT, 36, 290, 708, 18, 0, font_normal);

    pctrl!(page7, "BUTTON", "Радар и HUD для Ultrawide (T-HUD)", 0, BS_GROUPBOX as u32, 24, 324, 732, 84, 0, font_bold);
    pctrl!(page7, "STATIC", "Позиция радара:", 0, SS_LEFT, 36, 353, 116, 20, 0, font_normal);
    let combo_hud_placement = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 156, 350, 218, 140, ID_HUD_PLACEMENT_COMBO, font_normal);
    combo_add(combo_hud_placement, &HudPlacement::ALL.map(HudPlacement::label));
    pctrl!(page7, "STATIC", "Масштаб радара:", 0, SS_LEFT, 386, 353, 122, 20, 0, font_normal);
    let combo_hud_scale = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 512, 350, 232, 200, ID_HUD_SCALE_COMBO, font_normal);
    let hud_scale_labels: Vec<&str> = HUD_SCALE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_hud_scale, &hud_scale_labels);
    pctrl!(page7, "STATIC", "Опционально для 21:9 / 32:9 (VICTORY_HUD_PLACEMENT, VICTORY_HUD_SCALE). По умолчанию не задаётся.", 0, SS_LEFT, 36, 382, 708, 18, 0, font_normal);

    pctrl!(page7, "BUTTON", "PlayStation DualSense — триггеры, Haptics, тачпад и подсветка (T-DUALSENSE)", 0, BS_GROUPBOX as u32, 24, 416, 732, 202, 0, font_bold);
    pctrl!(page7, "STATIC", "Адапт. триггеры:", 0, SS_LEFT, 36, 447, 116, 20, 0, font_normal);
    let combo_ds_triggers = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 156, 444, 218, 150, ID_DS_TRIGGERS_COMBO, font_normal);
    combo_add(combo_ds_triggers, &DsTriggersMode::ALL.map(DsTriggersMode::label));
    pctrl!(page7, "STATIC", "Сила триггеров:", 0, SS_LEFT, 386, 447, 122, 20, 0, font_normal);
    let combo_ds_trigger_strength = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 512, 444, 232, 160, ID_DS_TRIGGER_STRENGTH_COMBO, font_normal);
    combo_add(combo_ds_trigger_strength, &DsTriggerStrength::ALL.map(DsTriggerStrength::label));

    pctrl!(page7, "STATIC", "Светодиод:", 0, SS_LEFT, 36, 481, 116, 20, 0, font_normal);
    let combo_ds_lightbar = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 156, 478, 218, 220, ID_DS_LIGHTBAR_COMBO, font_normal);
    combo_add(combo_ds_lightbar, &DsLightbarMode::ALL.map(DsLightbarMode::label));
    pctrl!(page7, "STATIC", "Индикатор LED:", 0, SS_LEFT, 386, 481, 122, 20, 0, font_normal);
    let combo_ds_player_leds = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 512, 478, 232, 200, ID_DS_PLAYER_LEDS_COMBO, font_normal);
    combo_add(combo_ds_player_leds, &DsPlayerLedsMode::ALL.map(DsPlayerLedsMode::label));

    pctrl!(page7, "STATIC", "Haptics (USB):", 0, SS_LEFT, 36, 515, 116, 20, 0, font_normal);
    let combo_ds_haptics = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 156, 512, 218, 150, ID_DS_HAPTICS_COMBO, font_normal);
    combo_add(combo_ds_haptics, &DsHapticsMode::ALL.map(DsHapticsMode::label));
    pctrl!(page7, "STATIC", "Тачпад:", 0, SS_LEFT, 386, 515, 122, 20, 0, font_normal);
    let combo_ds_touchpad = pctrl!(page7, "COMBOBOX", "", 0, combo_style, 512, 512, 232, 160, ID_DS_TOUCHPAD_COMBO, font_normal);
    combo_add(combo_ds_touchpad, &DsTouchpadMode::ALL.map(DsTouchpadMode::label));

    pctrl!(page7, "STATIC", "Все функции DualSense строго opt-in (по умолчанию выкл). Триггеры/динамическая подсветка — для билда 1.0.2.1.", 0, SS_LEFT, 36, 548, 708, 18, 0, font_normal);
    pctrl!(page7, "STATIC", "Haptics (WASAPI) требует USB-подключение DualSense; тачпад (map/on/split) работает по USB и Bluetooth.", 0, SS_LEFT, 36, 570, 708, 18, 0, font_normal);
    pctrl!(page7, "STATIC", "Для кнопок PlayStation выберите «PlayStation» или «Авто» в «Иконки кнопок» на вкладке «Удобства (раунд 3)».", 0, SS_LEFT, 36, 592, 708, 18, 0, font_normal);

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
    create_ctrl(hwnd, inst, "BUTTON", "ЗАПУСТИТЬ ИГРУ", 0, BS_DEFPUSHBUTTON as u32 | WS_TABSTOP, 12, 638, 206, 40, ID_BTN_LAUNCH, font_launch, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Сохранить", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 226, 642, 104, 32, ID_BTN_SAVE, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Проверить DLSS", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 338, 642, 134, 32, ID_BTN_CHECK_DLSS, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Очистить старый кэш", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 480, 642, 166, 32, ID_BTN_CLEAN_CACHE, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Сброс", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 654, 642, 114, 32, ID_BTN_RESET, font_normal, dpi);

    // Always-visible Status panel
    create_ctrl(hwnd, inst, "BUTTON", "Состояние", 0, BS_GROUPBOX as u32, 12, 688, 756, 84, 0, font_bold, dpi);
    let label_status_main = create_ctrl(hwnd, inst, "STATIC", "", 0, SS_LEFT, 24, 708, 732, 20, ID_STATUS_MAIN, font_bold, dpi);
    let label_status_hint = create_ctrl(hwnd, inst, "STATIC", "", 0, SS_LEFT, 24, 732, 732, 20, ID_STATUS_HINT, font_normal, dpi);
    let label_status_version = create_ctrl(hwnd, inst, "STATIC", "", 0, SS_LEFT, 24, 752, 732, 16, ID_STATUS_VERSION, font_normal, dpi);
    set_text(label_status_version, &format!("Версия: {}", version_string()));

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
        check_fit_bars,
        check_raw_keys,
        check_rt,
        check_hair,
        check_texguard,
        combo_ambient,
        combo_ambient_air,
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
        check_proflog,
        edit_extra,
        check_stacks_at_kill,
        check_title_watchdog_off,
        check_agility_system,
        check_byte_views,
        edit_aftermath,
        edit_aftermath_path,
        edit_leave_out,
        check_loop_report,
        combo_shadow_replace,
        check_cvv,
        check_residency_tiers,
        check_audio_lock,
        check_fg_pace,
        edit_host_ram_floor,
        combo_kept_mips,
        combo_texture_detail,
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
        combo_mouse_camera,
        check_first_person,
        check_keyboard_driving,
        combo_auto_center,
        check_lmb_melee,
        combo_ads_sens,
        combo_map_mouse,
        check_map_wheel_invert,
        check_flight_mouse,
        combo_prompts,
        combo_exposure,
        check_no_tearing,
        combo_dark_title,
        check_skip_intro,
        combo_skip_bink,
        check_no_advisor,
        check_no_mods,
        check_hdr,
        combo_hdr_max_nits,
        combo_hdr_paper_white,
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
        populating: false,
        sl_ok: false,
    });
    state.apply_config(&initial_cfg);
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
