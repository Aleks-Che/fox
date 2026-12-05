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

pub const UPLOAD_QUEUE_PRESETS: [(u32, &str); 4] = [
    (0, "Выкл (реком. для Win10, без фризов)"),
    (4, "От 4 МБ (Copy Queue DMA, эксп.)"),
    (2, "От 2 МБ (Copy Queue DMA, эксп.)"),
    (1, "Все буферы (Copy Queue DMA, эксп.)"),
];

pub const LAZY_COMPARE_PRESETS: [(u32, &str); 3] = [
    (0, "Выкл (точное сравнение, реком.)"),
    (64, "64 МБ (+ Narrow, макс. ускорение)"),
    (128, "128 МБ (+ Narrow, только крупные)"),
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
    pub upload_queue_mb: u32,
    pub lazy_compare_mb: u32,
    pub all_mips: bool,
    pub skip_defrag_haze: bool,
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
            fps_cap: FpsCap::Fps60,
            full_rt: true,
            ambient: "constant:0.55".to_owned(),
            ambient_air: "0.4".to_owned(),
            hair: true,
            texture_guard_strict: false,
            wc_no_back: true,
            early_depth: true,
            thin_lists: true,
            card_windows_mb: 1024,
            upload_queue_mb: 0,
            lazy_compare_mb: 0,
            all_mips: true,
            skip_defrag_haze: true,
            profile_log: false,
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

        // Proven Play-VIctory.cmd + Package F performance baseline (RTX 5090 / Win10 Full RT)
        env.insert("VICTORY_TEXTURE_NO_WAIT".into(), "1".into());
        env.insert("VICTORY_RELAY".into(), "2".into());
        env.insert("VICTORY_WIDE_BACK".into(), "1".into());
        env.insert("VICTORY_CARD_REHASH_RUNS".into(), "1".into());
        env.insert("VICTORY_JOIN_COPIES".into(), "1".into());
        env.insert("VICTORY_INDIRECT_WINDOW".into(), "1".into());
        env.insert("VICTORY_RELAY_COPY".into(), "1".into());
        env.insert("VICTORY_CARD_STEPS".into(), "2".into());
        env.insert("VICTORY_INDIRECT_BATCH".into(), "3".into());
        env.insert("VICTORY_MAP_THREADS".into(), "1".into());
        env.insert("VICTORY_CARD_AWAKE".into(), "0".into());
        env.insert("VICTORY_SHOW_AFTER".into(), "1".into());
        env.insert("VICTORY_ASYNC_SUBMIT".into(), "1".into());
        env.insert("VICTORY_PORT_GUARD".into(), "1".into());
        env.insert("VICTORY_PORT_JOURNAL".into(), "1".into());
        env.insert("VICTORY_PORT_RT".into(), "1".into());
        env.insert("VICTORY_ASK_SPREAD".into(), "1".into());
        env.insert("VICTORY_WIDE_SPIN".into(), "200".into());
        env.insert("VICTORY_WAIT_SPIN".into(), "250".into());
        env.insert("VICTORY_LAND_SKIP".into(), "1".into());
        env.insert("VICTORY_D3D12_BACKGROUND".into(), "0".into());
        env.insert("VICTORY_JOIN_PARTS".into(), "16".into());
        env.insert("VICTORY_JOIN_LISTS".into(), "64".into());
        env.insert("VICTORY_SUBMIT_PRIORITY".into(), "2".into());
        env.insert("VICTORY_PORT_CONSTANTS".into(), "0".into());
        env.insert("VICTORY_PORT_CBV".into(), "0".into());
        env.insert("VICTORY_LIBRARY_STORE_LATER".into(), "1".into());
        env.insert("VICTORY_PIPELINE_WAIT_MS".into(), "0".into());
        env.insert("VICTORY_UPLOAD_AHEAD".into(), "1".into());
        env.insert("VICTORY_STORE_BESIDE".into(), "1".into());
        env.insert("VICTORY_GUARD_HOT".into(), "100".into());
        env.insert("VICTORY_HELPER_PRIORITY".into(), "1".into());
        env.insert("VICTORY_PASSES_HOT".into(), "400".into());
        env.insert("VICTORY_PLACED_READS".into(), "1".into());
        env.insert("VICTORY_CARD_STEPS_JOIN".into(), "4096".into());
        env.insert("VICTORY_SCRATCH_WB".into(), "1".into());
        env.insert("VICTORY_BURY_ASIDE".into(), "1".into());
        env.insert("VICTORY_ASK_HOLD_ALL".into(), "0".into());
        env.insert("VICTORY_EXACT_NO_WAIT".into(), "1".into());
        env.insert("VICTORY_PLANE_SAME".into(), "1".into());
        env.insert("VICTORY_CARD_BUFFERS_MIN_KB".into(), "64".into());
        env.insert("VICTORY_LAND_THREADS".into(), "8".into());
        env.insert("VICTORY_UNDER_THREADS".into(), "8".into());
        env.insert("VICTORY_AMBIENT_MARCH".into(), "1.5".into());

        // Package G proven zero-stutter defaults (experimental WDDM/threading
        // switches stay off unless enabled explicitly via dropdown or extra_env).
        env.insert("VICTORY_CARD_BATCH".into(), "1".into());
        env.insert("VICTORY_FRESH_OPEN".into(), "1".into());
        env.insert("VICTORY_PRELUDE_POOL".into(), "1".into());
        env.insert("VICTORY_HEAP_SYNC_FIRST".into(), "1".into());
        env.insert(
            "VICTORY_UPLOAD_QUEUE".into(),
            self.upload_queue_mb.to_string(),
        );
        if self.lazy_compare_mb > 0 {
            env.insert(
                "VICTORY_LAZY_COMPARE_MB".into(),
                self.lazy_compare_mb.to_string(),
            );
            env.insert("VICTORY_LAZY_NARROW".into(), "1".into());
        }

        // Package H CPU & texture-pass optimizations (zero-stutter defaults)
        env.insert("VICTORY_FRONT_SIFT".into(), "1".into());
        env.insert("VICTORY_FLUSH_SIFT".into(), "1".into());
        env.insert("VICTORY_SYNC_IN_PLACE".into(), "1".into());
        env.insert("VICTORY_SYNC_FINE".into(), "1".into());
        env.insert("VICTORY_QUEUE_MARKS".into(), "1".into());
        env.insert("VICTORY_QUEUE_HOST_TEXTURES".into(), "0".into());
        env.insert("VICTORY_TABLED_REREAD".into(), "1".into());
        // 1 ms baseline doubles to 2 ms normally (3 ms in catch-up bursts) on
        // >12 GiB VRAM GPUs (`texspk_cap_ms`). With `copy.grown` mip-upgrades
        // handled asynchronously on `uploads ahead` COPY workers, 2 ms enqueues
        // streaming textures quickly without blocking `victory-thin` for 7-8 ms.
        env.insert("VICTORY_TEXSPK_PASS_MS".into(), "1".into());
        // Heavy city frames submit 210-268 lists per frame (`VICTORY_LATE_WAIT_LISTS=768`,
        // `VICTORY_SUBMIT_DEPTH=128`). `VICTORY_SUBMIT_FRAMES=1` guarantees zero
        // overflow of NVIDIA's 262,144 dynamic descriptor slots (zero dropped draws
        // at 12k draws/frame), while `VICTORY_LATE_FENCE_WAIT=1` keeps `victory-submit`
        // and the GPU continuously overlapped across cross-queue fence waits.
        env.insert("VICTORY_LATE_WAIT_LISTS".into(), "768".into());
        env.insert("VICTORY_SUBMIT_FRAMES".into(), "1".into());
        env.insert("VICTORY_SUBMIT_DEPTH".into(), "128".into());
        if self.skip_defrag_haze {
            env.insert(
                "VICTORY_SKIP_PIPELINES".into(),
                "02384a60fda6f2d0,731a39171b568298".into(),
            );
        }

        // Package I (Waves I1 + I2): deterministic static sampler order,
        // copy-on-write soft views, 16 MiB PC block pool + 64 KiB small
        // alignment, prelude uploads + deferred new-slot visibility, specular
        // reflection fallback, and mono audio DSP convolution.
        env.insert("VICTORY_SAMPLER_ORDER".into(), "1".into());
        env.insert("VICTORY_SOFT_VIEWS".into(), "copies".into());
        env.insert("VICTORY_POOL_SMALL".into(), "0".into());
        env.insert("VICTORY_PRELUDE_UPLOADS".into(), "1".into());
        env.insert("VICTORY_SHOW_NEW_LATER".into(), "1".into());
        env.insert("VICTORY_AMBIENT_SPECULAR".into(), "1".into());
        env.insert("VICTORY_DSP_CONVOLVE".into(), "1".into());

        // Package J (deep CPU optimizations): batched TextureQueue updates,
        // below-normal DirectStorage worker priority, batched descriptor
        // copies/COM retirement, O(1) watch/card_steps lookups, and
        // VICTORY_TEXTURE_GUARD=1 by default.
        env.insert("VICTORY_QUEUE_BATCH".into(), "1".into());
        env.insert("VICTORY_DSTORAGE_PRIORITY".into(), "-1".into());

        // Package K (recording & submit CPU walls): canonical placed views
        // (stops ViewShapes lock contention & memory leak), persistent buffer
        // descriptor cache across command lists, thread-local non-fresh table
        // & thin-list state coalescing, and parallel upload/snapshot overlap.
        env.insert("VICTORY_PLACED_NORMAL".into(), "1".into());
        env.insert("VICTORY_LIST_VIEWS_KEEP".into(), "1".into());
        env.insert("VICTORY_TABLE_SAME".into(), "1".into());
        env.insert("VICTORY_THIN_COALESCE".into(), "1".into());
        env.insert("VICTORY_SEND_BESIDE".into(), "1".into());
        env.insert("VICTORY_SNAP_BESIDE".into(), "1".into());

        // Package N: dedicated CCD0 physical core pinning for `victory-submit`
        // (avoids cross-CCD L3 misses on dual-CCD Ryzen CPUs) and Ryzen-aware
        // contiguous buffer-slot partitioning + AVX streaming snapshots.
        env.insert("VICTORY_SUBMIT_CORE".into(), "1".into());
        env.insert("VICTORY_RYZEN_PREP".into(), "1".into());

        // Package Q (GPU execution & barrier elimination): direct texture-to-texture
        // alias copies (R32_UINT/SINT <-> R9G9B9E5_SHAREDEXP), Enhanced Barriers
        // narrowing for title barrier groups/legacy buffer barriers/sync/place copies,
        // quiet-wait elimination of redundant full UAV drains, and range-tracked
        // indirect clamp batching (`VICTORY_INDIRECT_BATCH=3` above).
        env.insert("VICTORY_ALIAS_DIRECT".into(), "1".into());
        env.insert("VICTORY_NARROW_BARRIERS".into(), "1".into());
        env.insert("VICTORY_QUIET_WAITS".into(), "1".into());

        // Package T (dual-wall GPU + CPU submit breakthrough):
        // - skip dead BVH-only RT compute passes when Full RT is off (ignored if VICTORY_BVH_BUILDER=1)
        // - lean list close (skip per-list clamp-notes readback & redundant scratch COMMON transitions)
        // - Resizable BAR direct VRAM heap (`D3D12_HEAP_TYPE_GPU_UPLOAD`) for WC buffers >= 1 MiB
        // - early overlapped GetWriteWatch (`victory-ask`) + pipelined dual-thread submit (`victory-send` + off-line slots)
        env.insert("VICTORY_RT_SKIP_DEAD".into(), "1".into());
        // Skip dead ScreenProbes/FinalGather passes when Full RT is off and
        // `VICTORY_AMBIENT=constant:*` unconditionally overwrites diffuse GI.
        env.insert("VICTORY_RT_SKIP_SCREEN_PROBES".into(), "1".into());
        env.insert("VICTORY_CLOSE_LEAN".into(), "2".into());
        env.insert("VICTORY_ASK_FIRST".into(), "1".into());
        env.insert("VICTORY_SPLIT_SEND".into(), "1".into());
        env.insert("VICTORY_OFF_LINE".into(), "1".into());

        // Package U (VirtualProtect/Claims & thin-list CPU walls):
        // - root SRV tail refresh deduplication (`VICTORY_ROOT_TAILS=1`)
        // - deduplicated CBV scratch fills with multi-slot card_steps (`VICTORY_CBV_ONCE=1`)
        // - cross-list shared & parked non-CBV dynamic descriptor tables (`VICTORY_SHARED_TABLES=1`)
        env.insert("VICTORY_ROOT_TAILS".into(), "1".into());
        env.insert("VICTORY_CBV_ONCE".into(), "1".into());
        env.insert("VICTORY_SHARED_TABLES".into(), "1".into());
        env.insert("VICTORY_PARK_TABLES".into(), "1".into());
        env.insert("VICTORY_SAME_TABLES".into(), "1".into());

        // Packages V + W (CPU submit + GPU barrier/RT breakthrough):
        // - non-blocking publish/guard_shared + batched protect_here over soft/hole spans
        // - dedicated submitting-thread spin (`VICTORY_WAIT_SPIN=250`) with full worker spins
        // - cached close-time `ListFront` (offloads `scan_fronts` to `victory-thin`, 25x faster `card_steps`)
        // - `victory-send` single-allocator prelude recording, lock-free `wide`/`land::Pool` joins, 16 MiB `GetWriteWatch` fan-out
        // - safe pure UAV->UAV buffer barrier narrowing (`VICTORY_NARROW_UAV_BUF=1`, no L2 flush)
        // - skip opaque/alpha `CS_RayMiss` without BVH + complete `bvh_skinning` dead-RT skip
        env.insert("VICTORY_NARROW_UAV_BUF".into(), "1".into());

        // Toggleable Package F switches
        env.insert(
            "VICTORY_WC_NO_BACK".into(),
            if self.wc_no_back { "1" } else { "0" }.into(),
        );
        if self.wc_no_back {
            env.insert("VICTORY_WC_NO_BACK_MIN_KB".into(), "1024".into());
            env.insert("VICTORY_WC_BAR".into(), "1".into());
        }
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
        }
        if self.card_windows_mb > 0 {
            env.insert(
                "VICTORY_CARD_WINDOWS_MB".into(),
                self.card_windows_mb.to_string(),
            );
        }
        if self.all_mips {
            env.insert("VICTORY_LEVELS_ON_DEMAND".into(), "0".into());
            env.insert("VICTORY_RIPE_BLOCKS".into(), "0".into());
            env.insert("VICTORY_TEXTURE_CATCHUP".into(), "1".into());
            env.insert("VICTORY_TEXTURE_STAGE_MS".into(), "16".into());
        } else {
            env.insert("VICTORY_LEVELS_ON_DEMAND".into(), "1".into());
        }

        // Ray tracing & visual quality
        env.insert(
            "VICTORY_BVH_BUILDER".into(),
            if self.full_rt { "1" } else { "0" }.into(),
        );
        // Rays miss cleanly without walking unbuilt BVHs when Full RT is off
        // (automatically ignored by victory-shader when VICTORY_BVH_BUILDER=1).
        env.insert("VICTORY_BVH_MISS".into(), "1".into());
        // Scrub NaN/Inf color writes so temporal upscaling/blur never smears black blobs.
        env.insert("VICTORY_NAN_SCRUB".into(), "1".into());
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
        let log_level = if self.profile_log { "info" } else { "warn" };
        env.insert("RUST_LOG".into(), log_level.into());
        env.insert("VICTORY_LOG".into(), log_level.into());
        if self.profile_log {
            env.insert("VICTORY_CARD_ACCOUNTING".into(), "1".into());
        }

        // Keep GTA VI's 30 s hang watchdog alive during cold pipeline compilation
        // (same as Play-VIctory.cmd + Start.bat).
        env.insert("VICTORY_POKE".into(), "b99f876b74d4a77f@71b6330:1".into());
        let pipeline_bin = Path::new(&cache).join("pipelines").join("host-pipelines.bin");
        let warm_pipelines = std::fs::metadata(&pipeline_bin).is_ok_and(|m| m.len() >= 70_000_000);
        if !warm_pipelines {
            env.insert("VICTORY_PIPELINE_COMPUTE_WAIT".into(), "0".into());
            env.insert("VICTORY_SCREEN_WAIT_MS".into(), "2000".into());
        }

        // User overrides (`KEY=VAL` separated by `;`, newline, or `, KEY=VAL` while
        // preserving commas inside values such as `VICTORY_SKIP_PIPELINES=a,b`).
        for token in split_extra_env(&self.extra_env) {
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
}

/// Splits `extra_env` into `KEY=VAL` tokens on `;`, `\n`, `\r`, and also on
/// `,` whenever the next comma-separated segment begins a new `KEY=VAL` pair
/// (leaving value-internal commas like `0.6,0.25` or `hash1,hash2` intact).
fn split_extra_env(raw: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for line in raw.split([';', '\n', '\r']) {
        let mut start = 0usize;
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b',' {
                let rest = line[i + 1..].trim_start();
                let next_seg = rest.split(',').next().unwrap_or("");
                let starts_kv = next_seg.split_once('=').is_some_and(|(k, _)| {
                    let k = k.trim();
                    !k.is_empty()
                        && k.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                });
                if starts_kv {
                    out.push(&line[start..i]);
                    start = i + 1;
                }
            }
            i += 1;
        }
        out.push(&line[start..]);
    }
    out
}

/// Returns `Some(true)` if Windows Hardware-Accelerated GPU Scheduling (HAGS)
/// is enabled (`HwSchMode == 2`), `Some(false)` if disabled, or `None` if
/// unavailable. Required for NVIDIA DLSS Frame Generation on Windows 10/11.
#[cfg(windows)]
pub fn hags_enabled() -> Option<bool> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    let subkey: Vec<u16> = OsStr::new(r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let value: Vec<u16> = OsStr::new("HwSchMode")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: valid null-terminated UTF-16 key name and out-pointer.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            KEY_READ,
            &mut key,
        )
    };
    if status != 0 {
        return None;
    }
    let mut data: u32 = 0;
    let mut size: u32 = size_of::<u32>() as u32;
    let mut kind: u32 = 0;
    // SAFETY: open registry key and properly sized u32 output buffer.
    let q = unsafe {
        RegQueryValueExW(
            key,
            value.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            std::ptr::from_mut(&mut data).cast(),
            &mut size,
        )
    };
    unsafe { RegCloseKey(key) };
    if q == 0 && kind == REG_DWORD {
        Some(data == 2)
    } else {
        Some(false)
    }
}

#[cfg(not(windows))]
pub fn hags_enabled() -> Option<bool> {
    None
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
            upload_queue_mb: 2,
            lazy_compare_mb: 64,
            all_mips: false,
            skip_defrag_haze: false,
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
            upload_queue_mb: 4,
            lazy_compare_mb: 64,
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
        assert_eq!(env.get("VICTORY_RELAY").map(String::as_str), Some("2"));
        assert_eq!(env.get("VICTORY_CARD_AWAKE").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_CARD_BATCH").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_HEAP_SYNC_FIRST").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_UPLOAD_QUEUE").map(String::as_str), Some("4"));
        assert_eq!(env.get("VICTORY_LAZY_COMPARE_MB").map(String::as_str), Some("64"));
        assert_eq!(env.get("VICTORY_LAZY_NARROW").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("VICTORY_AMBIENT").map(String::as_str),
            Some("constant:0.7")
        );
        assert_eq!(env.get("VICTORY_CUSTOM").map(String::as_str), Some("42"));

        // Comma-separated `KEY=VAL` entries split cleanly while preserving
        // commas inside values (`VICTORY_SKIP_PIPELINES=a,b`, `0.6,0.25`).
        let comma_cfg = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            extra_env: "VICTORY_NARROW_TEX=0, VICTORY_NARROW_WAR=0, VICTORY_SKIP_PIPELINES=aa,bb, VICTORY_AMBIENT_SPECULAR=0.6,0.25".into(),
            ..LauncherConfig::default()
        };
        let comma_env = comma_cfg.build_env(Path::new("."));
        assert_eq!(comma_env.get("VICTORY_NARROW_TEX").map(String::as_str), Some("0"));
        assert_eq!(comma_env.get("VICTORY_NARROW_WAR").map(String::as_str), Some("0"));
        assert_eq!(
            comma_env.get("VICTORY_SKIP_PIPELINES").map(String::as_str),
            Some("aa,bb")
        );
        assert_eq!(
            comma_env.get("VICTORY_AMBIENT_SPECULAR").map(String::as_str),
            Some("0.6,0.25")
        );

        // Default config keeps profile logging, strict per-frame texture rehash,
        // and experimental upload queue off, and enables Package H/I/J CPU/GPU
        // optimizations by default.
        let def = LauncherConfig::default();
        assert!(!def.profile_log);
        assert!(!def.texture_guard_strict);
        assert_eq!(def.upload_queue_mb, 0);
        assert!(def.skip_defrag_haze);
        let def_env = def.build_env(Path::new("."));
        assert_eq!(def_env.get("RUST_LOG").map(String::as_str), Some("warn"));
        assert_eq!(def_env.get("VICTORY_LOG").map(String::as_str), Some("warn"));
        assert_eq!(def_env.get("VICTORY_TEXTURE_GUARD").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_QUEUE_BATCH").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_DSTORAGE_PRIORITY").map(String::as_str), Some("-1"));
        assert_eq!(def_env.get("VICTORY_PLACED_NORMAL").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_LIST_VIEWS_KEEP").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_TABLE_SAME").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_THIN_COALESCE").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_SEND_BESIDE").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_SNAP_BESIDE").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_SUBMIT_CORE").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_RYZEN_PREP").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_UPLOAD_QUEUE").map(String::as_str), Some("0"));
        assert_eq!(def_env.get("VICTORY_CARD_AWAKE").map(String::as_str), Some("0"));
        assert_eq!(def_env.get("VICTORY_FRONT_SIFT").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_FLUSH_SIFT").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_SYNC_IN_PLACE").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_SYNC_FINE").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_QUEUE_MARKS").map(String::as_str), Some("1"));
        assert_eq!(
            def_env.get("VICTORY_QUEUE_HOST_TEXTURES").map(String::as_str),
            Some("0")
        );
        assert_eq!(def_env.get("VICTORY_TABLED_REREAD").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_TEXSPK_PASS_MS").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_TEXTURE_CATCHUP").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_LATE_WAIT_LISTS").map(String::as_str), Some("768"));
        assert_eq!(def_env.get("VICTORY_SUBMIT_FRAMES").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_SUBMIT_DEPTH").map(String::as_str), Some("128"));
        assert_eq!(
            def_env.get("VICTORY_SKIP_PIPELINES").map(String::as_str),
            Some("02384a60fda6f2d0,731a39171b568298")
        );
        assert_eq!(
            def_env.get("VICTORY_SAMPLER_ORDER").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            def_env.get("VICTORY_SOFT_VIEWS").map(String::as_str),
            Some("copies")
        );
        assert_eq!(
            def_env.get("VICTORY_POOL_SMALL").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            def_env.get("VICTORY_PRELUDE_UPLOADS").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            def_env.get("VICTORY_SHOW_NEW_LATER").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            def_env.get("VICTORY_AMBIENT_SPECULAR").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            def_env.get("VICTORY_DSP_CONVOLVE").map(String::as_str),
            Some("1")
        );
        assert_eq!(def_env.get("VICTORY_RT_SKIP_DEAD").map(String::as_str), Some("1"));
        assert_eq!(
            def_env.get("VICTORY_RT_SKIP_SCREEN_PROBES").map(String::as_str),
            Some("1")
        );
        assert_eq!(def_env.get("VICTORY_CLOSE_LEAN").map(String::as_str), Some("2"));
        assert_eq!(def_env.get("VICTORY_ASK_FIRST").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_SPLIT_SEND").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_OFF_LINE").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_WC_BAR").map(String::as_str), Some("1"));
        assert!(!def_env.contains_key("VICTORY_GUARD_REST"));
        assert_eq!(def_env.get("VICTORY_GUARD_HOT").map(String::as_str), Some("100"));
        assert_eq!(def_env.get("VICTORY_WAIT_SPIN").map(String::as_str), Some("250"));
        assert_eq!(def_env.get("VICTORY_WIDE_SPIN").map(String::as_str), Some("200"));
        assert_eq!(def_env.get("VICTORY_PASSES_HOT").map(String::as_str), Some("400"));
        assert!(!def_env.contains_key("VICTORY_NARROW_ACCESS"));
        assert_eq!(def_env.get("VICTORY_NARROW_UAV_BUF").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_ROOT_TAILS").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_CBV_ONCE").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_SHARED_TABLES").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_PARK_TABLES").map(String::as_str), Some("1"));
        assert_eq!(def_env.get("VICTORY_SAME_TABLES").map(String::as_str), Some("1"));
        assert!(!def_env.contains_key("VICTORY_CARD_ACCOUNTING"));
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
