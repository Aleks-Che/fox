//! Native Windows GUI for `victory-launcher.exe`.

#![cfg(windows)]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, COLOR_BTNFACE, CreateFontW, DEFAULT_CHARSET, DeleteObject, FW_BOLD,
    FW_NORMAL, GetDeviceCaps, GetDC, GetSysColorBrush, HFONT, LOGPIXELSY, OUT_DEFAULT_PRECIS,
    ReleaseDC, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_GROUPBOX,
    BS_PUSHBUTTON, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBN_SELCHANGE, CBS_DROPDOWNLIST,
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DispatchMessageW, EN_CHANGE,
    ES_AUTOHSCROLL, GWL_USERDATA, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, IDC_ARROW, IDYES, IsDialogMessageW, LoadCursorW,
    MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_YESNO, MSG, MessageBoxW,
    PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNORMAL, SendMessageW,
    SetWindowLongPtrW, SetWindowTextW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE,
    WM_COMMAND, WM_CTLCOLORSTATIC, WM_DESTROY, WM_SETFONT, WNDCLASSEXW, WS_CAPTION, WS_CHILD,
    WS_EX_CLIENTEDGE, WS_EX_CONTROLPARENT, WS_GROUP, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

const SS_LEFT: u32 = 0;

use crate::config::{
    AMBIENT_AIR_PRESETS, AMBIENT_PRESETS, CARD_WINDOWS_PRESETS, CONFIG_FILE_NAME, ConsoleProfile,
    DisplayMode, DlssMode, DlssPreset, FpsCap, FrameGenMode, LAZY_COMPARE_PRESETS, LauncherConfig,
    ResolutionPreset, STREAMLINE_RELEASE_URL, UPLOAD_QUEUE_PRESETS, find_game_exe,
    find_victory_exe, hags_enabled, inspect_streamline,
};
use crate::runner;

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

const ID_CONSOLE_COMBO: i32 = 201;
const ID_RES_COMBO: i32 = 202;
const ID_DISPLAY_COMBO: i32 = 203;
const ID_FPS_COMBO: i32 = 204;
const ID_DLSS_COMBO: i32 = 205;
const ID_DLSS_PRESET_COMBO: i32 = 206;
const ID_FRAMEGEN_COMBO: i32 = 207;

const ID_RT_CHECK: i32 = 301;
const ID_HAIR_CHECK: i32 = 302;
const ID_TEXGUARD_CHECK: i32 = 303;
const ID_AMBIENT_COMBO: i32 = 304;
const ID_AMBIENT_AIR_COMBO: i32 = 305;

const ID_WCNOBACK_CHECK: i32 = 401;
const ID_EARLYDEPTH_CHECK: i32 = 402;
const ID_THIN_CHECK: i32 = 403;
const ID_ALLMIPS_CHECK: i32 = 404;
const ID_CARDWIN_COMBO: i32 = 405;
const ID_PROFLOG_CHECK: i32 = 406;
const ID_EXTRA_EDIT: i32 = 407;
const ID_UPQ_COMBO: i32 = 408;
const ID_LAZY_COMBO: i32 = 409;
const ID_SKIP_DEFRAG_CHECK: i32 = 410;

const ID_BTN_LAUNCH: i32 = 501;
const ID_BTN_SAVE: i32 = 502;
const ID_BTN_CHECK_DLSS: i32 = 503;
const ID_BTN_RESET: i32 = 505;

const ID_STATUS_MAIN: i32 = 601;
const ID_STATUS_HINT: i32 = 602;

struct AppState {
    launcher_dir: PathBuf,
    config_path: PathBuf,
    font_normal: HFONT,
    font_bold: HFONT,
    font_launch: HFONT,
    edit_game: HWND,
    edit_sl: HWND,
    label_sl_status: HWND,
    edit_cache: HWND,
    combo_console: HWND,
    combo_res: HWND,
    combo_display: HWND,
    combo_fps: HWND,
    combo_dlss: HWND,
    combo_dlss_preset: HWND,
    combo_framegen: HWND,
    check_rt: HWND,
    check_hair: HWND,
    check_texguard: HWND,
    combo_ambient: HWND,
    combo_ambient_air: HWND,
    check_wcnoback: HWND,
    check_earlydepth: HWND,
    check_thin: HWND,
    check_allmips: HWND,
    combo_cardwin: HWND,
    combo_upq: HWND,
    combo_lazy: HWND,
    check_skip_defrag: HWND,
    check_proflog: HWND,
    edit_extra: HWND,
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
            if bold { FW_BOLD as i32 } else { FW_NORMAL as i32 },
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
            WS_CHILD | WS_VISIBLE | style,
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
    fn apply_config(&mut self, cfg: &LauncherConfig) {
        self.populating = true;
        set_text(self.edit_game, &cfg.game_dir);
        set_text(self.edit_sl, &cfg.streamline_dir);
        set_text(self.edit_cache, &cfg.cache_dir);
        combo_set(self.combo_console, cfg.console.index());
        combo_set(self.combo_res, cfg.resolution.index());
        combo_set(self.combo_display, cfg.display_mode.index());
        combo_set(self.combo_fps, cfg.fps_cap.index());
        combo_set(self.combo_dlss, cfg.dlss_mode.index());
        combo_set(self.combo_dlss_preset, cfg.dlss_preset.index());
        combo_set(self.combo_framegen, cfg.framegen.index());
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

        set_checked(self.check_wcnoback, cfg.wc_no_back);
        set_checked(self.check_earlydepth, cfg.early_depth);
        set_checked(self.check_thin, cfg.thin_lists);
        set_checked(self.check_allmips, cfg.all_mips);
        let cw_idx = CARD_WINDOWS_PRESETS
            .iter()
            .position(|(v, _)| *v == cfg.card_windows_mb)
            .unwrap_or(2);
        combo_set(self.combo_cardwin, cw_idx);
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
        set_checked(self.check_skip_defrag, cfg.skip_defrag_haze);
        set_checked(self.check_proflog, cfg.profile_log);
        set_text(self.edit_extra, &cfg.extra_env);
        self.populating = false;
        self.refresh_status(None);
    }

    fn read_config(&self) -> LauncherConfig {
        let amb_idx = combo_get(self.combo_ambient);
        let air_idx = combo_get(self.combo_ambient_air);
        let cw_idx = combo_get(self.combo_cardwin);
        let upq_idx = combo_get(self.combo_upq);
        let lazy_idx = combo_get(self.combo_lazy);
        LauncherConfig {
            game_dir: get_text(self.edit_game).trim().to_owned(),
            streamline_dir: get_text(self.edit_sl).trim().to_owned(),
            cache_dir: get_text(self.edit_cache).trim().to_owned(),
            console: ConsoleProfile::from_index(combo_get(self.combo_console)),
            resolution: ResolutionPreset::from_index(combo_get(self.combo_res)),
            display_mode: DisplayMode::from_index(combo_get(self.combo_display)),
            dlss_mode: DlssMode::from_index(combo_get(self.combo_dlss)),
            dlss_preset: DlssPreset::from_index(combo_get(self.combo_dlss_preset)),
            framegen: FrameGenMode::from_index(combo_get(self.combo_framegen)),
            fps_cap: FpsCap::from_index(combo_get(self.combo_fps)),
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
            profile_log: is_checked(self.check_proflog),
            extra_env: get_text(self.edit_extra).trim().to_owned(),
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

        let rt = if cfg.full_rt { "Full RT" } else { "No RT" };
        let dlss = cfg.dlss_mode.env_value().unwrap_or("off");
        let fg = cfg.framegen.frames_multiplier().map_or("off", |m| match m {
            "2" => "2x",
            "3" => "3x",
            "4" => "4x",
            _ => "on",
        });
        let hint = format!(
            "Конфиг: {}   |   {} | DLSS: {} | FG: {} | Прогрев шейдеров: авто перед запуском",
            self.config_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            rt,
            dlss,
            fg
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
                if let Some(dir) = pick_folder(hwnd, "Выберите папку для кеша шейдеров и образов", &cur) {
                    set_text(self.edit_cache, &dir);
                    self.refresh_status(None);
                }
            }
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
                self.refresh_status(Some("Настройки сброшены к оптимальным параметрам Пакетов F + G + H."));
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
            ID_BTN_LAUNCH => {
                let cfg = self.read_config();
                if let Err(e) = cfg.save_to(&self.config_path) {
                    msg_box(hwnd, "Ошибка сохранения", &e, MB_OK | MB_ICONWARNING);
                }
                // Warn clearly if DLSS or FrameGen is enabled but Streamline DLLs are missing.
                if cfg.dlss_mode.is_on() || cfg.framegen.is_on() {
                    let sl_path = if cfg.streamline_dir.is_empty() {
                        self.launcher_dir.join("streamline")
                    } else {
                        PathBuf::from(&cfg.streamline_dir)
                    };
                    let st = inspect_streamline(&sl_path);
                    let missing_dlss = cfg.dlss_mode.is_on() && !st.ready_for_dlss();
                    let missing_fg = cfg.framegen.is_on() && !st.ready_for_framegen();
                    if missing_dlss || missing_fg {
                        let answer = msg_box(
                            hwnd,
                            "NVIDIA Streamline SDK не найден",
                            "Включён DLSS или Frame Generation, но в указанной папке не найдены DLL NVIDIA Streamline (sl.interposer.dll, sl.dlss.dll, sl.dlss_g.dll).\n\nИгра всё равно сможет запуститься со штатным апскейлером (soft-fallback).\n\nНажмите «Да», чтобы запустить сейчас, или «Нет», чтобы указать папку Streamline SDK.",
                            MB_YESNO | MB_ICONWARNING,
                        );
                        if answer != IDYES {
                            return;
                        }
                    }
                }
                if cfg.framegen.is_on() && hags_enabled() == Some(false) {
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
                        "Для DLSS Frame Generation рекомендуется оставить включённой асинхронную очередь (THIN=1 или ASYNC_SUBMIT=1). Лаунчер автоматически включит VICTORY_ASYNC_SUBMIT=1.",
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
            ID_GAME_EDIT | ID_SL_EDIT | ID_CACHE_EDIT if notify == EN_CHANGE as u16 => {
                self.refresh_status(None);
            }
            ID_CONSOLE_COMBO | ID_RES_COMBO | ID_DISPLAY_COMBO | ID_FPS_COMBO | ID_DLSS_COMBO
            | ID_DLSS_PRESET_COMBO | ID_FRAMEGEN_COMBO | ID_AMBIENT_COMBO
            | ID_AMBIENT_AIR_COMBO | ID_CARDWIN_COMBO | ID_UPQ_COMBO | ID_LAZY_COMBO
                if notify == CBN_SELCHANGE as u16 =>
            {
                self.refresh_status(None);
            }
            ID_RT_CHECK | ID_HAIR_CHECK | ID_TEXGUARD_CHECK | ID_WCNOBACK_CHECK
            | ID_EARLYDEPTH_CHECK | ID_THIN_CHECK | ID_ALLMIPS_CHECK | ID_SKIP_DEFRAG_CHECK
            | ID_PROFLOG_CHECK => {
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
                GetSysColorBrush(COLOR_BTNFACE) as LRESULT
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
    let (initial_cfg, loaded_from_file) = LauncherConfig::load_or_default(&config_path, &launcher_dir);

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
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
        right: s(764, dpi),
        bottom: s(806, dpi),
    };
    unsafe { AdjustWindowRectEx(&mut rect, style, 0, ex_style) };
    let win_w = rect.right - rect.left;
    let win_h = rect.bottom - rect.top;
    let scr_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let scr_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let pos_x = ((scr_w - win_w) / 2).max(20);
    let pos_y = ((scr_h - win_h) / 2).max(20);

    let title = wide("VIctory Launcher — Full RT + DLSS + Frame Generation (Win10/11)");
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

    // Group 1: Paths & Streamline SDK
    create_ctrl(hwnd, inst, "BUTTON", "Пути и NVIDIA Streamline SDK", 0, BS_GROUPBOX as u32, 12, 10, 740, 148, 0, font_bold, dpi);
    create_ctrl(hwnd, inst, "STATIC", "Папка игры:", 0, SS_LEFT, 24, 35, 122, 20, 0, font_normal, dpi);
    let edit_game = create_ctrl(hwnd, inst, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 150, 32, 490, 24, ID_GAME_EDIT, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 646, 32, 94, 24, ID_GAME_BROWSE, font_normal, dpi);

    create_ctrl(hwnd, inst, "STATIC", "Streamline SDK:", 0, SS_LEFT, 24, 65, 122, 20, 0, font_normal, dpi);
    let edit_sl = create_ctrl(hwnd, inst, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 150, 62, 390, 24, ID_SL_EDIT, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 546, 62, 94, 24, ID_SL_BROWSE, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Скачать SDK", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 646, 62, 94, 24, ID_SL_DOWNLOAD, font_normal, dpi);
    let label_sl_status = create_ctrl(hwnd, inst, "STATIC", "", 0, SS_LEFT, 150, 90, 590, 18, ID_SL_STATUS, font_normal, dpi);

    create_ctrl(hwnd, inst, "STATIC", "Папка кеша:", 0, SS_LEFT, 24, 117, 122, 20, 0, font_normal, dpi);
    let edit_cache = create_ctrl(hwnd, inst, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 150, 114, 490, 24, ID_CACHE_EDIT, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Обзор...", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 646, 114, 94, 24, ID_CACHE_BROWSE, font_normal, dpi);

    // Group 2: Graphics, DLSS & Frame Generation
    create_ctrl(hwnd, inst, "BUTTON", "Графика, DLSS и Frame Generation", 0, BS_GROUPBOX as u32, 12, 166, 740, 168, 0, font_bold, dpi);
    let combo_style = CBS_DROPDOWNLIST as u32 | WS_VSCROLL | WS_TABSTOP;

    create_ctrl(hwnd, inst, "STATIC", "Профиль консоли:", 0, SS_LEFT, 24, 193, 122, 20, 0, font_normal, dpi);
    let combo_console = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 150, 190, 214, 160, ID_CONSOLE_COMBO, font_normal, dpi);
    combo_add(combo_console, &ConsoleProfile::ALL.map(ConsoleProfile::label));

    create_ctrl(hwnd, inst, "STATIC", "Разрешение:", 0, SS_LEFT, 382, 193, 118, 20, 0, font_normal, dpi);
    let combo_res = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 504, 190, 236, 160, ID_RES_COMBO, font_normal, dpi);
    combo_add(combo_res, &ResolutionPreset::ALL.map(ResolutionPreset::label));

    create_ctrl(hwnd, inst, "STATIC", "Режим окна:", 0, SS_LEFT, 24, 225, 122, 20, 0, font_normal, dpi);
    let combo_display = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 150, 222, 214, 160, ID_DISPLAY_COMBO, font_normal, dpi);
    combo_add(combo_display, &DisplayMode::ALL.map(DisplayMode::label));

    create_ctrl(hwnd, inst, "STATIC", "Лимит FPS:", 0, SS_LEFT, 382, 225, 118, 20, 0, font_normal, dpi);
    let combo_fps = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 504, 222, 236, 180, ID_FPS_COMBO, font_normal, dpi);
    combo_add(combo_fps, &FpsCap::ALL.map(FpsCap::label));

    create_ctrl(hwnd, inst, "STATIC", "DLSS Super Res:", 0, SS_LEFT, 24, 257, 122, 20, 0, font_normal, dpi);
    let combo_dlss = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 150, 254, 214, 200, ID_DLSS_COMBO, font_normal, dpi);
    combo_add(combo_dlss, &DlssMode::ALL.map(DlssMode::label));

    create_ctrl(hwnd, inst, "STATIC", "Пресет DLSS:", 0, SS_LEFT, 382, 257, 118, 20, 0, font_normal, dpi);
    let combo_dlss_preset = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 504, 254, 236, 180, ID_DLSS_PRESET_COMBO, font_normal, dpi);
    combo_add(combo_dlss_preset, &DlssPreset::ALL.map(DlssPreset::label));

    create_ctrl(hwnd, inst, "STATIC", "Frame Generation:", 0, SS_LEFT, 24, 289, 122, 20, 0, font_normal, dpi);
    let combo_framegen = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 150, 286, 330, 180, ID_FRAMEGEN_COMBO, font_normal, dpi);
    combo_add(combo_framegen, &FrameGenMode::ALL.map(FrameGenMode::label));
    let hags_text = match hags_enabled() {
        Some(true) => "HAGS ВКЛ — FrameGen готов к работе",
        Some(false) => "HAGS ВЫКЛ в Windows (нужен для FG!)",
        None => "Требует HAGS в параметрах графики Windows",
    };
    create_ctrl(hwnd, inst, "STATIC", hags_text, 0, SS_LEFT, 490, 290, 250, 20, 0, font_normal, dpi);

    // Group 3: Ray Tracing & Visuals
    create_ctrl(hwnd, inst, "BUTTON", "Трассировка лучей и качество картинки", 0, BS_GROUPBOX as u32, 12, 342, 740, 104, 0, font_bold, dpi);
    let check_rt = create_ctrl(hwnd, inst, "BUTTON", "Полный Ray Tracing (BVH Builder)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP | WS_GROUP, 24, 368, 260, 22, ID_RT_CHECK, font_normal, dpi);
    let check_hair = create_ctrl(hwnd, inst, "BUTTON", "Волосы (VICTORY_HAIR=1)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 296, 368, 190, 22, ID_HAIR_CHECK, font_normal, dpi);
    let check_texguard = create_ctrl(hwnd, inst, "BUTTON", "Защита текстур (без артефактов кожи)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 494, 368, 246, 22, ID_TEXGUARD_CHECK, font_normal, dpi);

    create_ctrl(hwnd, inst, "STATIC", "Освещение Ambient:", 0, SS_LEFT, 24, 405, 122, 20, 0, font_normal, dpi);
    let combo_ambient = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 150, 402, 214, 150, ID_AMBIENT_COMBO, font_normal, dpi);
    let amb_labels: Vec<&str> = AMBIENT_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_ambient, &amb_labels);

    create_ctrl(hwnd, inst, "STATIC", "Ambient Air:", 0, SS_LEFT, 382, 405, 118, 20, 0, font_normal, dpi);
    let combo_ambient_air = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 504, 402, 236, 150, ID_AMBIENT_AIR_COMBO, font_normal, dpi);
    let air_labels: Vec<&str> = AMBIENT_AIR_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_ambient_air, &air_labels);

    // Group 4: Package F + G + H optimizations & diagnostics
    create_ctrl(hwnd, inst, "BUTTON", "Оптимизации (Пакеты F + G + H) и логирование", 0, BS_GROUPBOX as u32, 12, 454, 740, 210, 0, font_bold, dpi);
    let check_wcnoback = create_ctrl(hwnd, inst, "BUTTON", "WC No-Back (>=1 МБ на GPU)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 24, 478, 208, 22, ID_WCNOBACK_CHECK, font_normal, dpi);
    let check_earlydepth = create_ctrl(hwnd, inst, "BUTTON", "Early Depth-Stencil", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 240, 478, 154, 22, ID_EARLYDEPTH_CHECK, font_normal, dpi);
    let check_thin = create_ctrl(hwnd, inst, "BUTTON", "Асинхр. списки (THIN=1)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 402, 478, 180, 22, ID_THIN_CHECK, font_normal, dpi);
    let check_allmips = create_ctrl(hwnd, inst, "BUTTON", "Все мипы (32 ГБ VRAM)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 588, 478, 156, 22, ID_ALLMIPS_CHECK, font_normal, dpi);

    create_ctrl(hwnd, inst, "STATIC", "Окна в VRAM:", 0, SS_LEFT, 24, 513, 122, 20, 0, font_normal, dpi);
    let combo_cardwin = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 150, 510, 240, 180, ID_CARDWIN_COMBO, font_normal, dpi);
    let cw_labels: Vec<&str> = CARD_WINDOWS_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_cardwin, &cw_labels);

    let check_proflog = create_ctrl(hwnd, inst, "BUTTON", "Профиль-лог INFO (писать last-run-prof-rt.log)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 408, 512, 332, 22, ID_PROFLOG_CHECK, font_normal, dpi);

    create_ctrl(hwnd, inst, "STATIC", "Copy Queue DMA:", 0, SS_LEFT, 24, 546, 122, 20, 0, font_normal, dpi);
    let combo_upq = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 150, 543, 214, 160, ID_UPQ_COMBO, font_normal, dpi);
    let upq_labels: Vec<&str> = UPLOAD_QUEUE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_upq, &upq_labels);

    create_ctrl(hwnd, inst, "STATIC", "Ленивое сравн.:", 0, SS_LEFT, 382, 546, 118, 20, 0, font_normal, dpi);
    let combo_lazy = create_ctrl(hwnd, inst, "COMBOBOX", "", 0, combo_style, 504, 543, 236, 160, ID_LAZY_COMBO, font_normal, dpi);
    let lazy_labels: Vec<&str> = LAZY_COMPARE_PRESETS.iter().map(|(_, l)| *l).collect();
    combo_add(combo_lazy, &lazy_labels);

    let check_skip_defrag = create_ctrl(hwnd, inst, "BUTTON", "Пропустить DefragHeap + Heat Haze (-15 мс GPU, убирает смаз при DLSS)", 0, BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 24, 575, 716, 22, ID_SKIP_DEFRAG_CHECK, font_normal, dpi);

    create_ctrl(hwnd, inst, "STATIC", "Доп. переменные:", 0, SS_LEFT, 24, 608, 122, 20, 0, font_normal, dpi);
    let edit_extra = create_ctrl(hwnd, inst, "EDIT", "", WS_EX_CLIENTEDGE, ES_AUTOHSCROLL as u32 | WS_TABSTOP, 150, 605, 590, 24, ID_EXTRA_EDIT, font_normal, dpi);
    create_ctrl(hwnd, inst, "STATIC", "Пример: AMBIENT=constant:0.7; TEXSPK_PASS_MS=4 (префикс VICTORY_ добавляется сам)", 0, SS_LEFT, 150, 634, 590, 18, 0, font_normal, dpi);

    // Action bar
    create_ctrl(hwnd, inst, "BUTTON", "ЗАПУСТИТЬ ИГРУ", 0, BS_DEFPUSHBUTTON as u32 | WS_TABSTOP, 12, 674, 250, 40, ID_BTN_LAUNCH, font_launch, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Сохранить", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 274, 678, 150, 32, ID_BTN_SAVE, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Проверить DLSS", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 436, 678, 164, 32, ID_BTN_CHECK_DLSS, font_normal, dpi);
    create_ctrl(hwnd, inst, "BUTTON", "Сброс", 0, BS_PUSHBUTTON as u32 | WS_TABSTOP, 612, 678, 140, 32, ID_BTN_RESET, font_normal, dpi);

    // Status panel
    create_ctrl(hwnd, inst, "BUTTON", "Состояние", 0, BS_GROUPBOX as u32, 12, 722, 740, 72, 0, font_bold, dpi);
    let label_status_main = create_ctrl(hwnd, inst, "STATIC", "", 0, SS_LEFT, 24, 742, 716, 20, ID_STATUS_MAIN, font_bold, dpi);
    let label_status_hint = create_ctrl(hwnd, inst, "STATIC", "", 0, SS_LEFT, 24, 766, 716, 20, ID_STATUS_HINT, font_normal, dpi);

    let mut state = Box::new(AppState {
        launcher_dir,
        config_path,
        font_normal,
        font_bold,
        font_launch,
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
        combo_framegen,
        check_rt,
        check_hair,
        check_texguard,
        combo_ambient,
        combo_ambient_air,
        check_wcnoback,
        check_earlydepth,
        check_thin,
        check_allmips,
        combo_cardwin,
        combo_upq,
        combo_lazy,
        check_skip_defrag,
        check_proflog,
        edit_extra,
        label_status_main,
        label_status_hint,
        populating: false,
        sl_ok: false,
    });
    state.apply_config(&initial_cfg);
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
