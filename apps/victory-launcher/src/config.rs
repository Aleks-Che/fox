//! Launcher configuration, TOML persistence, auto-detection of paths/SDKs,
//! and environment-variable assembly for `victory.exe`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const CONFIG_FILE_NAME: &str = "victory-launcher.toml";
pub const STREAMLINE_RELEASE_URL: &str = "https://github.com/NVIDIA-RTX/Streamline/releases";
pub const DEFAULT_GAME_DIR_GUESS: &str = r"I:\GTA.6.Recomp-InsaneRamZes\Game";
pub const DEFAULT_STREAMLINE_GUESS: &str = r"C:\dev\sdk\streamline-sdk-v2.14.16\bin\x64";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConsoleProfile {
    #[default]
    SeriesX,
    SeriesS,
}

impl ConsoleProfile {
    pub const ALL: [Self; 2] = [Self::SeriesX, Self::SeriesS];

    pub fn cli_arg(self) -> &'static str {
        match self {
            Self::SeriesX => "series-x",
            Self::SeriesS => "series-s",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::SeriesX => "Xbox Series X (полная графика)",
            Self::SeriesS => "Xbox Series S (облегчённый)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResolutionPreset {
    #[default]
    R4k,
    R1440p,
    R1080pTo1440p,
}

impl ResolutionPreset {
    pub const ALL: [Self; 3] = [Self::R4k, Self::R1440p, Self::R1080pTo1440p];

    pub fn label(self) -> &'static str {
        match self {
            Self::R4k => "4K (3840x2160, штатное Series X)",
            Self::R1440p => "1440p (2560x1440 native)",
            Self::R1080pTo1440p => "1080p -> 1440p (облегчённый рендер)",
        }
    }

    pub fn output_size(self) -> &'static str {
        match self {
            Self::R4k => "3840x2160",
            Self::R1440p | Self::R1080pTo1440p => "2560x1440",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DisplayMode {
    #[default]
    Windowed,
    Borderless,
    Fullscreen,
}

impl DisplayMode {
    pub const ALL: [Self; 3] = [Self::Windowed, Self::Borderless, Self::Fullscreen];

    pub fn env_value(self) -> &'static str {
        match self {
            Self::Windowed => "windowed",
            Self::Borderless => "borderless",
            Self::Fullscreen => "fullscreen",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Windowed => "Оконный",
            Self::Borderless => "Без рамки (Borderless)",
            Self::Fullscreen => "Полный экран (Fullscreen)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DlssMode {
    #[default]
    Off,
    Dlaa,
    Quality,
    Balanced,
    Performance,
    UltraPerformance,
}

impl DlssMode {
    pub const ALL: [Self; 6] = [
        Self::Off,
        Self::Dlaa,
        Self::Quality,
        Self::Balanced,
        Self::Performance,
        Self::UltraPerformance,
    ];

    pub fn is_on(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Dlaa => Some("dlaa"),
            Self::Quality => Some("quality"),
            Self::Balanced => Some("balanced"),
            Self::Performance => Some("performance"),
            Self::UltraPerformance => Some("ultraperformance"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (штатный апскейлер игры)",
            Self::Dlaa => "DLAA (100%, макс. чёткость)",
            Self::Quality => "Quality (67%, рекомендуется)",
            Self::Balanced => "Balanced (58%)",
            Self::Performance => "Performance (50%)",
            Self::UltraPerformance => "Ultra Performance (33%)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DlssPreset {
    #[default]
    Default,
    J,
    K,
    L,
    M,
}

impl DlssPreset {
    pub const ALL: [Self; 5] = [Self::Default, Self::J, Self::K, Self::L, Self::M];

    pub fn env_value(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::J => "j",
            Self::K => "k",
            Self::L => "l",
            Self::M => "m",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default (авто)",
            Self::J => "Preset J (Transformer)",
            Self::K => "Preset K (Transformer v2)",
            Self::L => "Preset L",
            Self::M => "Preset M",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FrameGenMode {
    #[default]
    Off,
    X2,
    X3,
    X4,
}

impl FrameGenMode {
    pub const ALL: [Self; 4] = [Self::Off, Self::X2, Self::X3, Self::X4];

    pub fn is_on(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn frames_multiplier(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::X2 => Some("2"),
            Self::X3 => Some("3"),
            Self::X4 => Some("4"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл",
            Self::X2 => "2x DLSS Frame Generation (RTX 40/50 + HAGS)",
            Self::X3 => "3x Multi Frame Generation (RTX 50 + HAGS)",
            Self::X4 => "4x Multi Frame Generation (RTX 50 + HAGS)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FpsCap {
    #[default]
    Fps30,
    Fps40,
    Fps60,
    Fps120,
    Uncapped,
}

impl FpsCap {
    pub const ALL: [Self; 5] = [
        Self::Fps30,
        Self::Fps40,
        Self::Fps60,
        Self::Fps120,
        Self::Uncapped,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Fps30 => "30 FPS (консольный, стабильный)",
            Self::Fps40 => "40 FPS",
            Self::Fps60 => "60 FPS",
            Self::Fps120 => "120 FPS (режим 120 Гц)",
            Self::Uncapped => "Без лимита (макс. скорость)",
        }
    }

    pub fn interval_ms(self) -> Option<&'static str> {
        match self {
            Self::Fps30 => None,
            Self::Fps40 => Some("25"),
            Self::Fps60 => Some("16.667"),
            Self::Fps120 => Some("8.333"),
            Self::Uncapped => Some("0"),
        }
    }

    pub fn needs_120hz(self) -> bool {
        matches!(self, Self::Fps120 | Self::Uncapped)
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

pub const AMBIENT_PRESETS: [(&str, &str); 3] = [
    ("constant:0.55", "constant:0.55 (сбалансированный, реком.)"),
    ("constant:0.8", "constant:0.8 (светлее в тенях)"),
    ("0.8", "0.8 (динамический от GI)"),
];

pub const AMBIENT_AIR_PRESETS: [(&str, &str); 2] = [
    ("0.4", "0.4 (естественный, реком.)"),
    ("1.5", "1.5 (светлее в помещениях)"),
];

pub const CARD_WINDOWS_PRESETS: [(u32, &str); 5] = [
    (0, "Авто (по VRAM карты)"),
    (512, "512 МБ"),
    (1024, "1024 МБ (рекомендуется для 24-32 ГБ)"),
    (2048, "2048 МБ"),
    (4096, "4096 МБ"),
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherConfig {
    pub game_dir: String,
    pub streamline_dir: String,
    pub cache_dir: String,
    pub console: ConsoleProfile,
    pub resolution: ResolutionPreset,
    pub display_mode: DisplayMode,
    pub dlss_mode: DlssMode,
    pub dlss_preset: DlssPreset,
    pub framegen: FrameGenMode,
    pub fps_cap: FpsCap,
    pub full_rt: bool,
    pub ambient: String,
    pub ambient_air: String,
    pub hair: bool,
    pub texture_guard_strict: bool,
    pub wc_no_back: bool,
    pub early_depth: bool,
    pub thin_lists: bool,
    pub card_windows_mb: u32,
    pub all_mips: bool,
    pub profile_log: bool,
    pub extra_env: String,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            game_dir: String::new(),
            streamline_dir: String::new(),
            cache_dir: default_cache_dir(),
            console: ConsoleProfile::SeriesX,
            resolution: ResolutionPreset::R4k,
            display_mode: DisplayMode::Windowed,
            dlss_mode: DlssMode::Off,
            dlss_preset: DlssPreset::Default,
            framegen: FrameGenMode::Off,
            fps_cap: FpsCap::Fps30,
            full_rt: true,
            ambient: "constant:0.55".to_owned(),
            ambient_air: "0.4".to_owned(),
            hair: true,
            texture_guard_strict: true,
            wc_no_back: true,
            early_depth: true,
            thin_lists: true,
            card_windows_mb: 1024,
            all_mips: true,
            profile_log: true,
            extra_env: String::new(),
        }
    }
}

pub fn default_cache_dir() -> String {
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return PathBuf::from(local)
            .join("VIctory")
            .join("cache-pareto")
            .to_string_lossy()
            .into_owned();
    }
    r"C:\VIctory\cache-pareto".to_owned()
}

/// Information about a candidate Streamline SDK folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamlineStatus {
    pub resolved_dir: Option<PathBuf>,
    pub has_interposer: bool,
    pub has_dlss: bool,
    pub has_framegen: bool,
    pub has_ngx_dlss: bool,
    pub has_ngx_dlssg: bool,
}

impl StreamlineStatus {
    pub fn ready_for_dlss(&self) -> bool {
        self.has_interposer && self.has_dlss
    }

    pub fn ready_for_framegen(&self) -> bool {
        self.has_interposer && self.has_framegen
    }

    pub fn summary(&self) -> String {
        if !self.has_interposer {
            return "Не найден (укажите папку bin\\x64 из NVIDIA Streamline SDK v2.14+)".to_owned();
        }
        let dlss = if self.has_dlss {
            if self.has_ngx_dlss {
                "DLSS OK"
            } else {
                "DLSS (нет nvngx_dlss.dll)"
            }
        } else {
            "DLSS нет"
        };
        let fg = if self.has_framegen {
            if self.has_ngx_dlssg {
                "FrameGen OK"
            } else {
                "FrameGen (нет nvngx_dlssg.dll)"
            }
        } else {
            "FrameGen нет"
        };
        format!("Найден: sl.interposer.dll | {dlss} | {fg}")
    }
}

impl LauncherConfig {
    /// Creates defaults and auto-detects existing game/Streamline folders on disk.
    pub fn with_autodetect(launcher_dir: &Path) -> Self {
        let mut cfg = Self::default();
        cfg.fill_autodetected(launcher_dir);
        cfg
    }

    /// Loads `victory-launcher.toml` if present, filling missing paths via autodetect.
    pub fn load_or_default(config_path: &Path, launcher_dir: &Path) -> (Self, bool) {
        if let Ok(text) = std::fs::read_to_string(config_path)
            && let Ok(mut cfg) = toml::from_str::<Self>(&text)
        {
            if cfg.cache_dir.trim().is_empty() {
                cfg.cache_dir = default_cache_dir();
            }
            if cfg.game_dir.trim().is_empty() {
                cfg.fill_game_dir(launcher_dir);
            }
            if cfg.streamline_dir.trim().is_empty() {
                cfg.fill_streamline_dir(launcher_dir);
            }
            return (cfg, true);
        }
        (Self::with_autodetect(launcher_dir), false)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let content =
            toml::to_string_pretty(self).map_err(|e| format!("Ошибка сериализации TOML: {e}"))?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Не удалось создать папку {}: {e}", parent.display()))?;
        }
        std::fs::write(path, content)
            .map_err(|e| format!("Не удалось сохранить {}: {e}", path.display()))
    }

    fn fill_autodetected(&mut self, launcher_dir: &Path) {
        self.fill_game_dir(launcher_dir);
        self.fill_streamline_dir(launcher_dir);
        if !self.streamline_dir.is_empty() && self.dlss_mode == DlssMode::Off {
            self.dlss_mode = DlssMode::Quality;
        }
    }

    fn fill_game_dir(&mut self, launcher_dir: &Path) {
        let mut guesses = Vec::new();
        if let Ok(env_dir) = std::env::var("VICTORY_GAME_DIR")
            && !env_dir.trim().is_empty()
        {
            guesses.push(PathBuf::from(env_dir));
        }
        guesses.push(PathBuf::from(DEFAULT_GAME_DIR_GUESS));
        guesses.push(launcher_dir.join("Game"));
        if let Some(parent) = launcher_dir.parent() {
            guesses.push(parent.join("Game"));
        }
        for guess in guesses {
            if find_game_exe(&guess).is_some() {
                self.game_dir = guess.to_string_lossy().into_owned();
                return;
            }
        }
    }

    fn fill_streamline_dir(&mut self, launcher_dir: &Path) {
        let mut guesses = Vec::new();
        if let Ok(env_dir) = std::env::var("VICTORY_STREAMLINE_DIR")
            && !env_dir.trim().is_empty()
        {
            guesses.push(PathBuf::from(env_dir));
        }
        guesses.push(launcher_dir.join("streamline"));
        guesses.push(launcher_dir.to_path_buf());
        guesses.push(PathBuf::from(DEFAULT_STREAMLINE_GUESS));
        for guess in guesses {
            let st = inspect_streamline(&guess);
            if let Some(resolved) = st.resolved_dir {
                self.streamline_dir = resolved.to_string_lossy().into_owned();
                return;
            }
        }
    }

    /// Assembles the full set of environment variables for running `victory.exe`.
    pub fn build_env(&self, launcher_dir: &Path) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();

        let cache = if self.cache_dir.trim().is_empty() {
            default_cache_dir()
        } else {
            self.cache_dir.trim().to_owned()
        };
        env.insert("VICTORY_CACHE_DIR".into(), cache.clone());
        env.insert("VICTORY_UNIFIED_SHADER_CACHE".into(), "1".into());
        env.insert("VICTORY_HOST_WAVE".into(), "32".into());

        // Package F proven performance baseline (RTX 5090 / Windows 10 Full RT)
        env.insert("VICTORY_CARDRING".into(), "1".into());
        env.insert("VICTORY_UNIFIED_RT".into(), "1".into());
        env.insert("VICTORY_HEAP_RING".into(), "0".into());
        env.insert("VICTORY_CARD_STEPS_JOIN".into(), "4096".into());
        env.insert("VICTORY_PLACED_READS".into(), "1".into());
        env.insert("VICTORY_SCRATCH_WB".into(), "1".into());
        env.insert("VICTORY_SEND_WB".into(), "1".into());
        env.insert("VICTORY_BURY_ASIDE".into(), "1".into());
        env.insert("VICTORY_PASSES_HOT".into(), "1".into());
        env.insert("VICTORY_ASK_HOLD_ALL".into(), "0".into());
        env.insert("VICTORY_EXACT_NO_WAIT".into(), "1".into());
        env.insert("VICTORY_PLANE_SAME".into(), "1".into());
        env.insert("VICTORY_HELPER_PRIORITY".into(), "0".into());
        env.insert("VICTORY_DXR_TRACE".into(), "1".into());
        env.insert("VICTORY_DXR_INLINE".into(), "1".into());

        // Toggleable Package F switches
        env.insert(
            "VICTORY_WC_NO_BACK".into(),
            if self.wc_no_back { "1" } else { "0" }.into(),
        );
        env.insert(
            "VICTORY_EARLY_DEPTH".into(),
            if self.early_depth { "1" } else { "0" }.into(),
        );
        env.insert(
            "VICTORY_THIN".into(),
            if self.thin_lists { "1" } else { "0" }.into(),
        );
        if self.thin_lists {
            env.insert("VICTORY_THIN_BAKE".into(), "2".into());
        } else {
            env.insert("VICTORY_ASYNC_SUBMIT".into(), "1".into());
        }
        if self.card_windows_mb > 0 {
            env.insert(
                "VICTORY_CARD_WINDOWS_MB".into(),
                self.card_windows_mb.to_string(),
            );
        }
        if self.all_mips {
            env.insert("VICTORY_TEXTURES_ALL_MIPS".into(), "1".into());
        }

        // Ray tracing & visual quality
        env.insert(
            "VICTORY_BVH_BUILDER".into(),
            if self.full_rt { "1" } else { "0" }.into(),
        );
        if !self.ambient.trim().is_empty() {
            env.insert("VICTORY_AMBIENT".into(), self.ambient.trim().to_owned());
        }
        if !self.ambient_air.trim().is_empty() {
            env.insert(
                "VICTORY_AMBIENT_AIR".into(),
                self.ambient_air.trim().to_owned(),
            );
        }
        env.insert(
            "VICTORY_HAIR".into(),
            if self.hair { "1" } else { "0" }.into(),
        );
        env.insert(
            "VICTORY_TEXTURE_GUARD".into(),
            if self.texture_guard_strict { "0" } else { "1" }.into(),
        );

        // Display & resolution
        env.insert(
            "VICTORY_DISPLAY".into(),
            self.display_mode.env_value().into(),
        );
        if self.console == ConsoleProfile::SeriesX {
            match self.resolution {
                ResolutionPreset::R4k => {}
                ResolutionPreset::R1440p => {
                    env.insert("VICTORY_NATIVE_1440P".into(), "1".into());
                }
                ResolutionPreset::R1080pTo1440p => {
                    env.insert("VICTORY_NATIVE_1440P".into(), "1".into());
                    env.insert("VICTORY_RENDER_1080P".into(), "1".into());
                }
            }
        }

        // Frame rate target
        if let Some(ms) = self.fps_cap.interval_ms() {
            env.insert("VICTORY_FRAME_INTERVAL_MS".into(), ms.into());
        }
        if self.fps_cap.needs_120hz() {
            env.insert("VICTORY_DISPLAY_REFRESH".into(), "120".into());
        }

        // DLSS Super Resolution & Frame Generation (Streamline)
        let sl_dir = if !self.streamline_dir.trim().is_empty() {
            let p = PathBuf::from(self.streamline_dir.trim());
            inspect_streamline(&p).resolved_dir.unwrap_or(p)
        } else {
            inspect_streamline(&launcher_dir.join("streamline"))
                .resolved_dir
                .unwrap_or_default()
        };
        if !sl_dir.as_os_str().is_empty() {
            env.insert(
                "VICTORY_STREAMLINE_DIR".into(),
                sl_dir.to_string_lossy().into_owned(),
            );
        }
        if let Some(mode) = self.dlss_mode.env_value() {
            env.insert("VICTORY_DLSS".into(), "1".into());
            env.insert("VICTORY_DLSS_MODE".into(), mode.into());
            if self.dlss_preset != DlssPreset::Default {
                env.insert(
                    "VICTORY_DLSS_PRESET".into(),
                    self.dlss_preset.env_value().into(),
                );
            }
        }
        if let Some(frames) = self.framegen.frames_multiplier() {
            env.insert("VICTORY_FRAMEGEN".into(), "1".into());
            env.insert("VICTORY_FRAMEGEN_FRAMES".into(), frames.into());
        }

        // Logging
        env.insert(
            "RUST_LOG".into(),
            if self.profile_log { "info" } else { "warn" }.into(),
        );

        // Cold pipeline library watchdog protection (same as Play-VIctory.cmd)
        let pipeline_bin = Path::new(&cache).join("host-pipelines.bin");
        if !pipeline_bin.is_file() {
            env.insert("VICTORY_POKE".into(), "b99f876b74d4a77f@71b6330:1".into());
        }

        // User overrides (`KEY=VAL` separated by `;` or newline; prefixes `VICTORY_` if no `_`?)
        for token in self.extra_env.split([';', '\n', '\r']) {
            let trimmed = token.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((raw_k, raw_v)) = trimmed.split_once('=') {
                let k = raw_k.trim();
                let v = raw_v.trim();
                if !k.is_empty() {
                    let key = if k.eq_ignore_ascii_case("RUST_LOG")
                        || k.to_ascii_uppercase().starts_with("VICTORY_")
                    {
                        k.to_ascii_uppercase()
                    } else {
                        format!("VICTORY_{}", k.to_ascii_uppercase())
                    };
                    env.insert(key, v.to_owned());
                }
            }
        }

        env
    }

    pub fn needs_shader_prewarm(&self) -> bool {
        let cache = if self.cache_dir.trim().is_empty() {
            default_cache_dir()
        } else {
            self.cache_dir.trim().to_owned()
        };
        let shaders_dir = Path::new(&cache).join("shaders");
        let Ok(entries) = std::fs::read_dir(shaders_dir) else {
            return true;
        };
        entries.take(50).count() < 50
    }
}

/// Finds `game_scarlett_master.exe` (or a single `game*.exe`) in `dir`,
/// or accepts a direct path to the `.exe`.
pub fn find_game_exe(dir: &Path) -> Option<PathBuf> {
    if dir.is_file() {
        return Some(dir.to_path_buf());
    }
    if !dir.is_dir() {
        return None;
    }
    let exact = dir.join("game_scarlett_master.exe");
    if exact.is_file() {
        return Some(exact);
    }
    let mut exes: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")))
        .collect();
    exes.sort();
    let game_named: Vec<PathBuf> = exes
        .iter()
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with("game"))
        })
        .cloned()
        .collect();
    if game_named.len() == 1 {
        return game_named.into_iter().next();
    }
    if exes.len() == 1 {
        return exes.into_iter().next();
    }
    None
}

/// Finds the `victory` runtime executable next to the launcher or in the repo build directories.
pub fn find_victory_exe(launcher_dir: &Path) -> Option<PathBuf> {
    let candidates = [
        launcher_dir.join("victory-3d-rtx-pareto-residency.exe"),
        launcher_dir.join("victory.exe"),
        launcher_dir
            .join("out")
            .join("VIctory-FullRT")
            .join("victory-3d-rtx-pareto-residency.exe"),
        launcher_dir
            .join("target")
            .join("release")
            .join("victory.exe"),
        launcher_dir
            .join("..")
            .join("..")
            .join("target")
            .join("release")
            .join("victory.exe"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

/// Searches `dir` (and common subfolders like `bin\x64` up to depth 3) for `sl.interposer.dll`.
pub fn inspect_streamline(dir: &Path) -> StreamlineStatus {
    let Some(resolved) = find_interposer_dir(dir, 3) else {
        return StreamlineStatus::default();
    };
    StreamlineStatus {
        has_interposer: resolved.join("sl.interposer.dll").is_file(),
        has_dlss: resolved.join("sl.dlss.dll").is_file(),
        has_framegen: resolved.join("sl.dlss_g.dll").is_file(),
        has_ngx_dlss: resolved.join("nvngx_dlss.dll").is_file(),
        has_ngx_dlssg: resolved.join("nvngx_dlssg.dll").is_file(),
        resolved_dir: Some(resolved),
    }
}

fn find_interposer_dir(dir: &Path, depth: u8) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    if dir.join("sl.interposer.dll").is_file() {
        return Some(dir.to_path_buf());
    }
    if depth == 0 {
        return None;
    }
    // Check `bin\x64` first so an unpacked Streamline SDK root resolves immediately.
    let bin_x64 = dir.join("bin").join("x64");
    if bin_x64.join("sl.interposer.dll").is_file() {
        return Some(bin_x64);
    }
    let mut subdirs: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    subdirs.sort();
    for sub in subdirs {
        if let Some(found) = find_interposer_dir(&sub, depth - 1) {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_roundtrip_preserves_all_fields() {
        let cfg = LauncherConfig {
            game_dir: r"D:\Games\Title".into(),
            streamline_dir: r"C:\sdk\streamline\bin\x64".into(),
            cache_dir: r"C:\cache\victory".into(),
            console: ConsoleProfile::SeriesX,
            resolution: ResolutionPreset::R1440p,
            display_mode: DisplayMode::Borderless,
            dlss_mode: DlssMode::Quality,
            dlss_preset: DlssPreset::K,
            framegen: FrameGenMode::X3,
            fps_cap: FpsCap::Fps60,
            full_rt: true,
            ambient: "constant:0.8".into(),
            ambient_air: "1.5".into(),
            hair: false,
            texture_guard_strict: false,
            wc_no_back: true,
            early_depth: true,
            thin_lists: true,
            card_windows_mb: 2048,
            all_mips: false,
            profile_log: false,
            extra_env: "FOO=bar; RUST_LOG=debug".into(),
        };
        let encoded = toml::to_string_pretty(&cfg).unwrap();
        let decoded: LauncherConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(cfg, decoded);
    }

    #[test]
    fn env_assembly_emits_dlss_framegen_1440p_and_overrides() {
        let cfg = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            streamline_dir: r"C:\sdk\sl".into(),
            resolution: ResolutionPreset::R1440p,
            display_mode: DisplayMode::Fullscreen,
            dlss_mode: DlssMode::Balanced,
            dlss_preset: DlssPreset::J,
            framegen: FrameGenMode::X4,
            fps_cap: FpsCap::Fps120,
            full_rt: true,
            texture_guard_strict: true,
            wc_no_back: true,
            early_depth: true,
            thin_lists: true,
            card_windows_mb: 1024,
            all_mips: true,
            profile_log: true,
            extra_env: "AMBIENT=constant:0.7; VICTORY_CUSTOM=42".into(),
            ..LauncherConfig::default()
        };
        let env = cfg.build_env(Path::new("."));
        assert_eq!(env.get("VICTORY_DLSS").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("VICTORY_DLSS_MODE").map(String::as_str),
            Some("balanced")
        );
        assert_eq!(
            env.get("VICTORY_DLSS_PRESET").map(String::as_str),
            Some("j")
        );
        assert_eq!(env.get("VICTORY_FRAMEGEN").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("VICTORY_FRAMEGEN_FRAMES").map(String::as_str),
            Some("4")
        );
        assert_eq!(
            env.get("VICTORY_STREAMLINE_DIR").map(String::as_str),
            Some(r"C:\sdk\sl")
        );
        assert_eq!(
            env.get("VICTORY_NATIVE_1440P").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            env.get("VICTORY_DISPLAY").map(String::as_str),
            Some("fullscreen")
        );
        assert_eq!(
            env.get("VICTORY_FRAME_INTERVAL_MS").map(String::as_str),
            Some("8.333")
        );
        assert_eq!(
            env.get("VICTORY_DISPLAY_REFRESH").map(String::as_str),
            Some("120")
        );
        assert_eq!(
            env.get("VICTORY_BVH_BUILDER").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            env.get("VICTORY_TEXTURE_GUARD").map(String::as_str),
            Some("0")
        );
        assert_eq!(env.get("VICTORY_WC_NO_BACK").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("VICTORY_EARLY_DEPTH").map(String::as_str),
            Some("1")
        );
        assert_eq!(env.get("VICTORY_THIN").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_THIN_BAKE").map(String::as_str), Some("2"));
        assert_eq!(
            env.get("VICTORY_AMBIENT").map(String::as_str),
            Some("constant:0.7")
        );
        assert_eq!(env.get("VICTORY_CUSTOM").map(String::as_str), Some("42"));
    }

    #[test]
    fn inspect_streamline_finds_bin_x64_subfolder() {
        let tmp = std::env::temp_dir().join(format!(
            "victory-launcher-test-sl-{}",
            std::process::id()
        ));
        let x64 = tmp.join("bin").join("x64");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&x64).unwrap();
        std::fs::write(x64.join("sl.interposer.dll"), b"stub").unwrap();
        std::fs::write(x64.join("sl.dlss.dll"), b"stub").unwrap();
        std::fs::write(x64.join("sl.dlss_g.dll"), b"stub").unwrap();
        std::fs::write(x64.join("nvngx_dlss.dll"), b"stub").unwrap();
        std::fs::write(x64.join("nvngx_dlssg.dll"), b"stub").unwrap();

        let status = inspect_streamline(&tmp);
        assert_eq!(status.resolved_dir.as_deref(), Some(x64.as_path()));
        assert!(status.ready_for_dlss());
        assert!(status.ready_for_framegen());
        assert!(status.summary().contains("DLSS OK"));
        assert!(status.summary().contains("FrameGen OK"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
