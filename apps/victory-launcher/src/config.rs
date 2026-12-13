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
    R3440x1440,
    R1920x1200,
}

impl ResolutionPreset {
    pub const ALL: [Self; 5] = [
        Self::R4k,
        Self::R1440p,
        Self::R1080pTo1440p,
        Self::R3440x1440,
        Self::R1920x1200,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::R4k => "4K (3840x2160, штатное Series X)",
            Self::R1440p => "1440p (2560x1440 native)",
            Self::R1080pTo1440p => "1080p -> 1440p (облегчённый рендер)",
            Self::R3440x1440 => "Ultrawide 1440p (3440x1440, 21:9)",
            Self::R1920x1200 => "16:10 (1920x1200 native)",
        }
    }

    pub fn output_size(self) -> &'static str {
        match self {
            Self::R4k => "3840x2160",
            Self::R1440p | Self::R1080pTo1440p => "2560x1440",
            Self::R3440x1440 => "3440x1440",
            Self::R1920x1200 => "1920x1200",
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
    UltraQuality,
    Quality,
    Balanced,
    Performance,
    UltraPerformance,
}

impl DlssMode {
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::Dlaa,
        Self::UltraQuality,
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
            Self::UltraQuality => Some("ultraquality"),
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
            Self::UltraQuality => "Ultra Quality (77%)",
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
pub enum FsrUpscaleMode {
    #[default]
    Off,
    Auto,
    On,
}

impl FsrUpscaleMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Auto, Self::On];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Auto => Some("auto"),
            Self::On => Some("1"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (использовать DLSS / штатный)",
            Self::Auto => "Авто (AMD/Intel при отсутствии DLSS)",
            Self::On => "Всегда AMD FSR 3.1/4 (вместо DLSS)",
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
    X5,
    X6,
    Fsr3,
}

impl FrameGenMode {
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::X2,
        Self::X3,
        Self::X4,
        Self::X5,
        Self::X6,
        Self::Fsr3,
    ];

    pub fn is_on(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn is_dlss(self) -> bool {
        matches!(self, Self::X2 | Self::X3 | Self::X4 | Self::X5 | Self::X6)
    }

    pub fn is_fsr(self) -> bool {
        matches!(self, Self::Fsr3)
    }

    pub fn frames_multiplier(self) -> Option<&'static str> {
        match self {
            Self::Off | Self::Fsr3 => None,
            Self::X2 => Some("2"),
            Self::X3 => Some("3"),
            Self::X4 => Some("4"),
            Self::X5 => Some("5"),
            Self::X6 => Some("6"),
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::X2 => "DLSS 2x",
            Self::X3 => "DLSS 3x",
            Self::X4 => "DLSS 4x",
            Self::X5 => "DLSS 5x",
            Self::X6 => "DLSS 6x",
            Self::Fsr3 => "FSR3 2x",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл",
            Self::X2 => "2x DLSS Frame Generation (RTX 40/50 + HAGS)",
            Self::X3 => "3x Multi Frame Generation (RTX 50 + HAGS)",
            Self::X4 => "4x Multi Frame Generation (RTX 50 + HAGS)",
            Self::X5 => "5x Multi Frame Generation (RTX 50 + HAGS)",
            Self::X6 => "6x Multi Frame Generation (RTX 50 + HAGS)",
            Self::Fsr3 => "AMD FSR 3 Frame Generation (2x, любая GPU)",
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
pub enum NarrowUavBufMode {
    Off,
    #[default]
    UavOnly,
    All,
}

impl NarrowUavBufMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::UavOnly, Self::All];

    pub fn env_value(self) -> &'static str {
        match self {
            Self::Off => "0",
            Self::UavOnly => "1",
            Self::All => "all",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (COMMON, макс. совместимость)",
            Self::UavOnly => "UAV->UAV (безопасный, по умолчанию)",
            Self::All => "All (макс. скорость, все buffer barriers)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(1)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlacedWaitMode {
    #[default]
    Narrow,
    Refuse,
    Off,
}

impl PlacedWaitMode {
    pub const ALL: [Self; 3] = [Self::Narrow, Self::Refuse, Self::Off];

    pub fn env_value(self) -> &'static str {
        match self {
            Self::Narrow => "narrow",
            Self::Refuse => "refuse",
            Self::Off => "off",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Narrow => "Narrow (по полётам, реком., -12 мс)",
            Self::Refuse => "Refuse (отказ card_steps при конфликте)",
            Self::Off => "Выкл (ждать весь конвейер)",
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
pub enum ResidencyPriorityMode {
    #[default]
    Auto,
    Always,
    Off,
}

impl ResidencyPriorityMode {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Always, Self::Off];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Авто (от 24 ГБ ОЗУ, реком.)",
            Self::Always => "Всегда ВКЛ (0 ГБ порог)",
            Self::Off => "Выкл (при TDR на 16 ГБ)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Warm pipeline-blob manifest policy (plan N18, `VICTORY_WARM_MANIFEST`).
/// Default `On` matches the runtime default, so nothing is emitted for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WarmManifestMode {
    Off,
    #[default]
    On,
    Verify,
}

impl WarmManifestMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::On, Self::Verify];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => Some("0"),
            Self::On => None,
            Self::Verify => Some("verify"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (без манифеста)",
            Self::On => "Вкл (пропуск трансляций, реком.)",
            Self::Verify => "Verify (сверка имён блобов)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(1)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Menu-hold pipeline worker priority (plan N21, `VICTORY_PIPELINE_HOLD_PRIORITY`).
/// Default `Below` matches the runtime default, so nothing is emitted for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PipelineHoldPriority {
    #[default]
    Below,
    Normal,
}

impl PipelineHoldPriority {
    pub const ALL: [Self; 2] = [Self::Below, Self::Normal];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Below => None,
            Self::Normal => Some("normal"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Below => "Below normal (реком.)",
            Self::Normal => "Normal (конкурирует с системой)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Blackwell shadow-replace policy (overlap round 2, B12,
/// `VICTORY_NVIDIA_SHADOW_REPLACE=auto|o3|od|0`). Default `Auto` matches the
/// runtime default, so nothing is emitted for it. The effect needs an A/B
/// measurement on an RTX 5090 before it can be recommended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NvidiaShadowReplace {
    #[default]
    Auto,
    O3,
    Od,
    Off,
}

impl NvidiaShadowReplace {
    pub const ALL: [Self; 4] = [Self::Auto, Self::O3, Self::Od, Self::Off];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::O3 => Some("o3"),
            Self::Od => Some("od"),
            Self::Off => Some("0"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (дефолт, без переопределения)",
            Self::O3 => "o3 (замена теней, вариант O3)",
            Self::Od => "od (замена теней, вариант OD)",
            Self::Off => "0 — выкл (без замены теней)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Mouse camera (convenience round 3): the emulated right stick, the runtime
/// default, or the direct 1:1 hook (`VICTORY_MOUSE_CAMERA=direct`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MouseCameraMode {
    #[default]
    Stick,
    Direct,
}

impl MouseCameraMode {
    pub const ALL: [Self; 2] = [Self::Stick, Self::Direct];

    /// `None` for the runtime default (nothing is emitted).
    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Stick => None,
            Self::Direct => Some("direct"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Stick => "Стик (эмуляция, дефолт)",
            Self::Direct => "Прямая 1:1 (хук камеры)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// The vehicle camera's auto-center (`VICTORY_VEHICLE_AUTO_CENTER`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VehicleAutoCenter {
    #[default]
    On,
    Auto,
    Off,
}

impl VehicleAutoCenter {
    pub const ALL: [Self; 3] = [Self::On, Self::Auto, Self::Off];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::On => None,
            Self::Auto => Some("auto"),
            Self::Off => Some("off"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::On => "Вкл (камера тайтла, дефолт)",
            Self::Auto => "Авто (1.5 с после мыши)",
            Self::Off => "Выкл (камера где оставили)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// The window title bar's theme (`VICTORY_DARK_TITLE`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DarkTitle {
    #[default]
    Auto,
    On,
    Off,
}

impl DarkTitle {
    pub const ALL: [Self; 3] = [Self::Auto, Self::On, Self::Off];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::On => Some("1"),
            Self::Off => Some("0"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Авто (тема Windows, дефолт)",
            Self::On => "Всегда тёмный",
            Self::Off => "Не трогать",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Which Bink movies are skipped (`VICTORY_SKIP_BINK`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkipBink {
    #[default]
    Off,
    NotLooping,
    All,
}

impl SkipBink {
    pub const ALL: [Self; 3] = [Self::Off, Self::NotLooping, Self::All];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::NotLooping => Some("1"),
            Self::All => Some("all"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (ролики играют, дефолт)",
            Self::NotLooping => "Логотипы и интро (не зацикленные)",
            Self::All => "Все (фон меню останется тёмным)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Brightness of the final picture, in EV (`VICTORY_EXPOSURE`); the index is
/// what the config keeps, so the struct stays comparable.
pub const EXPOSURE_PRESETS: [(f32, &str); 9] = [
    (-2.0, "-2 EV"),
    (-1.5, "-1.5 EV"),
    (-1.0, "-1 EV"),
    (-0.5, "-0.5 EV"),
    (0.0, "0 (без изменений, дефолт)"),
    (0.5, "+0.5 EV"),
    (1.0, "+1 EV"),
    (1.5, "+1.5 EV"),
    (2.0, "+2 EV"),
];

/// Look sensitivity while aiming an armed weapon (`VICTORY_ADS_SENS`).
pub const ADS_SENS_PRESETS: [(f32, &str); 5] = [
    (1.0, "1.0 (без изменений, дефолт)"),
    (0.75, "0.75"),
    (0.5, "0.5"),
    (0.35, "0.35"),
    (0.2, "0.2"),
];

/// World-map mouse behavior (`VICTORY_MAP_MOUSE`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MapMouseMode {
    #[default]
    Off,
    Full,
    Wheel,
}

impl MapMouseMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Full, Self::Wheel];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Full => Some("full"),
            Self::Wheel => Some("wheel"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (как в тайтле, дефолт)",
            Self::Full => "Полный (курсор + колесо)",
            Self::Wheel => "Только колесо (зум)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// On-screen button prompt icons (`VICTORY_PROMPTS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PromptsMode {
    #[default]
    Off,
    Auto,
    Keys,
    PlayStation,
    Xbox,
    Nintendo,
}

impl PromptsMode {
    pub const ALL: [Self; 6] = [
        Self::Off,
        Self::Auto,
        Self::Keys,
        Self::PlayStation,
        Self::Xbox,
        Self::Nintendo,
    ];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Auto => Some("auto"),
            Self::Keys => Some("keys"),
            Self::PlayStation => Some("playstation"),
            Self::Xbox => Some("xbox"),
            Self::Nintendo => Some("nintendo"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (штатные Xbox, дефолт)",
            Self::Auto => "Авто (по активному вводу)",
            Self::Keys => "Клавиатура / мышь (keys)",
            Self::PlayStation => "PlayStation (DualSense)",
            Self::Xbox => "Xbox (принудительно)",
            Self::Nintendo => "Nintendo Switch (B/A/Y/X)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// HDR10 peak luminance override in nits (`VICTORY_HDR_MAX_NITS`).
/// `0` = use monitor EDID (runtime default, nothing emitted).
pub const HDR_MAX_NITS_PRESETS: [(u32, &str); 9] = [
    (0, "Авто (EDID монитора, дефолт)"),
    (400, "400 нит (HDR400)"),
    (600, "600 нит (HDR600)"),
    (800, "800 нит (OLED)"),
    (1000, "1000 нит (HDR1000)"),
    (1200, "1200 нит"),
    (1500, "1500 нит"),
    (2000, "2000 нит"),
    (4000, "4000 нит"),
];

/// HDR10 SDR/UI paper-white brightness in nits (`VICTORY_HDR_PAPER_WHITE`).
/// `0` = 150 nits runtime default (nothing emitted).
pub const HDR_PAPER_WHITE_PRESETS: [(u32, &str); 8] = [
    (0, "Авто (150 нит, дефолт)"),
    (100, "100 нит"),
    (120, "120 нит"),
    (150, "150 нит"),
    (200, "200 нит"),
    (250, "250 нит"),
    (300, "300 нит"),
    (400, "400 нит"),
];

/// Ultrawide radar placement (`VICTORY_HUD_PLACEMENT`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HudPlacement {
    #[default]
    Default,
    Edges,
}

impl HudPlacement {
    pub const ALL: [Self; 2] = [Self::Default, Self::Edges];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Edges => Some("edges"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "По центру 16:9 (дефолт)",
            Self::Edges => "Края экрана (edges, 21:9)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Ultrawide radar scale (`VICTORY_HUD_SCALE`). Index `0` is the runtime
/// default (100%, nothing emitted); other presets carry `%` as expected by
/// `victory_gpu::hud_layout`.
pub const HUD_SCALE_PRESETS: [(&str, &str); 7] = [
    ("", "100% (без изменений, дефолт)"),
    ("75%", "75%"),
    ("85%", "85%"),
    ("90%", "90%"),
    ("110%", "110%"),
    ("125%", "125%"),
    ("150%", "150%"),
];

/// PlayStation DualSense adaptive triggers (`VICTORY_DS_TRIGGERS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DsTriggersMode {
    #[default]
    Off,
    Auto,
    On,
}

impl DsTriggersMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Auto, Self::On];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Auto => Some("auto"),
            Self::On => Some("on"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (дефолт)",
            Self::Auto => "Авто (при подключении)",
            Self::On => "Вкл (принудительно)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// PlayStation DualSense adaptive trigger intensity (`VICTORY_DS_TRIGGER_STRENGTH`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DsTriggerStrength {
    #[default]
    Default,
    Medium,
    Weak,
    Off,
}

impl DsTriggerStrength {
    pub const ALL: [Self; 4] = [Self::Default, Self::Medium, Self::Weak, Self::Off];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Medium => Some("medium"),
            Self::Weak => Some("weak"),
            Self::Off => Some("off"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Сильное (штатное, дефолт)",
            Self::Medium => "Среднее (medium)",
            Self::Weak => "Слабое (weak)",
            Self::Off => "Откл (off, без усилия)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// PlayStation DualSense lightbar mode (`VICTORY_DS_LIGHTBAR`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DsLightbarMode {
    #[default]
    Default,
    Dynamic,
    Off,
    Blue,
    Red,
    Amber,
    Magenta,
    White,
}

impl DsLightbarMode {
    pub const ALL: [Self; 8] = [
        Self::Default,
        Self::Dynamic,
        Self::Off,
        Self::Blue,
        Self::Red,
        Self::Amber,
        Self::Magenta,
        Self::White,
    ];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Dynamic => Some("dynamic"),
            Self::Off => Some("off"),
            Self::Blue => Some("blue"),
            Self::Red => Some("red"),
            Self::Amber => Some("amber"),
            Self::Magenta => Some("magenta"),
            Self::White => Some("white"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "По умолчанию (не менять)",
            Self::Dynamic => "Динамическая (эффекты)",
            Self::Off => "Выкл (off)",
            Self::Blue => "Синяя (blue)",
            Self::Red => "Красная (red)",
            Self::Amber => "Янтарная (amber)",
            Self::Magenta => "Пурпурная (magenta)",
            Self::White => "Белая (white)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// PlayStation DualSense 5-LED player indicator (`VICTORY_DS_PLAYER_LEDS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DsPlayerLedsMode {
    #[default]
    Off,
    Auto,
    P1,
    P2,
    P3,
    P4,
}

impl DsPlayerLedsMode {
    pub const ALL: [Self; 6] = [
        Self::Off,
        Self::Auto,
        Self::P1,
        Self::P2,
        Self::P3,
        Self::P4,
    ];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Auto => Some("auto"),
            Self::P1 => Some("p1"),
            Self::P2 => Some("p2"),
            Self::P3 => Some("p3"),
            Self::P4 => Some("p4"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (дефолт)",
            Self::Auto => "Авто (по слоту)",
            Self::P1 => "Игрок 1 (p1: ..*..)",
            Self::P2 => "Игрок 2 (p2: .*.*.)",
            Self::P3 => "Игрок 3 (p3: *.*.*)",
            Self::P4 => "Игрок 4 (p4: **.**)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// PlayStation DualSense USB WASAPI actuator haptics (`VICTORY_DS_HAPTICS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DsHapticsMode {
    #[default]
    Off,
    Auto,
    On,
}

impl DsHapticsMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Auto, Self::On];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Auto => Some("auto"),
            Self::On => Some("on"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (дефолт)",
            Self::Auto => "Авто (USB DualSense)",
            Self::On => "Вкл (принудительно)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// PlayStation DualSense capacitive touchpad (`VICTORY_DS_TOUCHPAD`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DsTouchpadMode {
    #[default]
    Off,
    Map,
    On,
    Split,
}

impl DsTouchpadMode {
    pub const ALL: [Self; 4] = [Self::Off, Self::Map, Self::On, Self::Split];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Map => Some("map"),
            Self::On => Some("on"),
            Self::Split => Some("split"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (только клик, дефолт)",
            Self::Map => "Карта (map: панорама/зум)",
            Self::On => "Вкл (on: карта + свайпы)",
            Self::Split => "Раздельный (split: Л/П + свайпы)",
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
    (512, "512 МБ (для 8–12 ГБ VRAM)"),
    (1024, "1024 МБ (реком. для 16–32 ГБ VRAM)"),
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

/// Streamed-texture detail levels (plan N6, `VICTORY_TEXTURE_DETAIL=0|1|2`).
pub const TEXTURE_DETAIL_PRESETS: [(u32, &str); 3] = [
    (0, "0 — full (штатная детализация)"),
    (1, "1 — на уровень грубее (-VRAM)"),
    (2, "2 — на два уровня грубее (-VRAM)"),
];

/// Made-lock sharding mode (overlap round 2, B7,
/// `VICTORY_DESCRIPTOR_STRIPES=0|1|2`): 0 = current 512-modulo mapping,
/// 1 = hash-1024, 2 = hash-16384 (+1 MiB per heap). The mapping is chosen once
/// at startup, so changing it requires a game restart.
pub const DESCRIPTOR_STRIPES_PRESETS: [(u32, &str); 3] = [
    (0, "0 — 512-modulo (текущий, дефолт)"),
    (1, "1 — hash-1024"),
    (2, "2 — hash-16384 (+1 МБ/хип)"),
];

/// Maximum opt-in title-wait spin window in microseconds (overlap round 2,
/// `VICTORY_WAIT_SPIN_US`); matches the runtime clamp. 0 = hooks not installed.
pub const MAX_WAIT_SPIN_US: u32 = 200;

/// Kept-mip cache ceiling (plan N5, `VICTORY_KEPT_MIPS_MB`): empty = the
/// runtime formula `(budget/24).clamp(128, 512)` MiB, `off` = full trim
/// rollback, `0` = cache disabled, a number = explicit ceiling in MiB.
pub const KEPT_MIPS_PRESETS: [(&str, &str); 8] = [
    ("", "Авто (бюджет/24, 128–512 МБ)"),
    ("off", "Off (полный откат трима)"),
    ("0", "0 (кэш mip'ов выключен)"),
    ("128", "128 МБ"),
    ("256", "256 МБ"),
    ("512", "512 МБ"),
    ("1024", "1024 МБ"),
    ("2048", "2048 МБ"),
];

/// Pipeline worker count for preload/menu-hold (plan N21, `VICTORY_PRELOAD_THREADS`):
/// empty = RAM-aware default, named modes, or an explicit count (clamped 1-32).
pub const PRELOAD_THREADS_PRESETS: [(&str, &str); 10] = [
    ("", "Авто (RAM-aware)"),
    ("low", "low (¼ ядер, мин. 1)"),
    ("medium", "medium (½ ядер, мин. 2)"),
    ("high", "high (¾ ядер, 2–24)"),
    ("max", "max (все ядра, 2–32)"),
    ("4", "4 потока"),
    ("8", "8 потоков"),
    ("16", "16 потоков"),
    ("24", "24 потока"),
    ("32", "32 потока"),
];

/// Default free-physical-RAM floor in MiB (plan N4, `VICTORY_HOST_RAM_FLOOR_MB`);
/// matches the runtime default so it is not emitted unless changed.
pub const DEFAULT_HOST_RAM_FLOOR_MB: u32 = 768;

/// Default XMA audio lead buffer in ms (`VICTORY_AUDIO_BUFFER_MS`).
pub const DEFAULT_AUDIO_BUFFER_MS: u32 = 60;

/// Default per-frame hitch logger threshold in ms (`VICTORY_HITCH_MS`).
pub const DEFAULT_HITCH_MS: u32 = 65;

/// Default hang/stall watchdog threshold in seconds (`VICTORY_STALL_S`).
pub const DEFAULT_STALL_S: u32 = 20;

/// DLSS Ray Reconstruction preset (`VICTORY_RR_PRESET`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DlssRrPreset {
    #[default]
    Default,
    D,
    E,
    F,
}

impl DlssRrPreset {
    pub const ALL: [Self; 4] = [Self::Default, Self::D, Self::E, Self::F];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::D => Some("d"),
            Self::E => Some("e"),
            Self::F => Some("f"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default (авто / F)",
            Self::D => "Preset D",
            Self::E => "Preset E",
            Self::F => "Preset F",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// AMD FidelityFX sharpening filter (`VICTORY_SHARPEN_MODE`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SharpenMode {
    #[default]
    Rcas,
    Cas,
}

impl SharpenMode {
    pub const ALL: [Self; 2] = [Self::Rcas, Self::Cas];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Rcas => None,
            Self::Cas => Some("cas"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Rcas => "AMD RCAS",
            Self::Cas => "AMD CAS",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Sharpening strength presets in percent (`0` = off, `100` = 1.0).
pub const SHARPEN_PRESETS: [(u32, &str); 11] = [
    (0, "Выкл (0%)"),
    (10, "10% (0.1)"),
    (20, "20% (0.2)"),
    (30, "30% (0.3)"),
    (40, "40% (0.4)"),
    (50, "50% (0.5)"),
    (60, "60% (0.6)"),
    (70, "70% (0.7)"),
    (80, "80% (0.8)"),
    (90, "90% (0.9)"),
    (100, "100% (1.0)"),
];

/// Texture sampler MIP LOD bias policy (`VICTORY_MIP_BIAS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MipBiasMode {
    #[default]
    Off,
    Auto,
    AutoSoft,
    Zero,
}

impl MipBiasMode {
    pub const ALL: [Self; 4] = [Self::Off, Self::Auto, Self::AutoSoft, Self::Zero];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Auto => Some("auto"),
            Self::AutoSoft => Some("auto-soft"),
            Self::Zero => Some("0"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (штатный тайтла, дефолт)",
            Self::Auto => "auto (NVIDIA DLSS: log2 - 1)",
            Self::AutoSoft => "auto-soft (мягкий: log2)",
            Self::Zero => "0 (без смещения)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Standalone NVIDIA Reflex low-latency mode (`VICTORY_REFLEX`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReflexMode {
    #[default]
    Off,
    On,
    Boost,
}

impl ReflexMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::On, Self::Boost];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::On => Some("on"),
            Self::Boost => Some("boost"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (авто при DLSS FG)",
            Self::On => "Вкл (Low Latency)",
            Self::Boost => "Вкл + Boost (макс. частоты GPU)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Title-level motion blur scale presets (`VICTORY_MOTION_BLUR_SCALE`, percent of 1.0).
pub const MOTION_BLUR_SCALE_PRESETS: [(u32, &str); 6] = [
    (25, "25% (0.25)"),
    (50, "50% (0.50)"),
    (75, "75% (0.75)"),
    (100, "100% (1.0, дефолт)"),
    (150, "150% (1.50)"),
    (200, "200% (2.00)"),
];

/// Live draw distance presets (`VICTORY_DRAW_SCALE` / `live.toml`).
pub const DRAW_SCALE_PRESETS: [(u32, &str); 8] = [
    (20, "20% (минимум)"),
    (40, "40%"),
    (60, "60%"),
    (75, "75%"),
    (85, "85%"),
    (100, "100% (дефолт)"),
    (125, "125%"),
    (150, "150% (максимум)"),
];

/// Live crowd & traffic density presets (`VICTORY_CROWD_DENSITY` / `VICTORY_TRAFFIC_DENSITY`).
pub const DENSITY_PRESETS: [(u32, &str); 7] = [
    (0, "0% (выкл)"),
    (25, "25%"),
    (50, "50%"),
    (75, "75%"),
    (100, "100% (дефолт)"),
    (125, "125%"),
    (150, "150%"),
];

/// Live SettingsManager FPS cap presets (`VICTORY_FRAME_RATE` / `live.toml`).
pub const LIVE_FRAME_RATE_PRESETS: [(u32, &str); 5] = [
    (0, "Авто / Нет (как на вкладке «Графика»)"),
    (20, "20 FPS (live)"),
    (30, "30 FPS (live)"),
    (40, "40 FPS (live)"),
    (60, "60 FPS (live)"),
];

/// In-game language override presets (`VICTORY_GAME_LANGUAGE`).
pub const GAME_LANGUAGE_PRESETS: [(&str, &str); 14] = [
    ("", "Авто (язык Windows)"),
    ("ru-RU", "Русский (ru-RU)"),
    ("en-US", "English (en-US)"),
    ("de-DE", "Deutsch (de-DE)"),
    ("fr-FR", "Français (fr-FR)"),
    ("es-ES", "Español — España (es-ES)"),
    ("es-MX", "Español — México (es-MX)"),
    ("it-IT", "Italiano (it-IT)"),
    ("pt-BR", "Português — Brasil (pt-BR)"),
    ("pt-PT", "Português — Portugal (pt-PT)"),
    ("pl-PL", "Polski (pl-PL)"),
    ("ko-KR", "한국어 (ko-KR)"),
    ("zh-CN", "简体中文 (zh-CN)"),
    ("zh-TW", "繁體中文 (zh-TW)"),
];

/// XMA audio lead buffer presets in ms (`VICTORY_AUDIO_BUFFER_MS`, default 60).
pub const AUDIO_BUFFER_MS_PRESETS: [(u32, &str); 8] = [
    (40, "40 мс (мин. задержка)"),
    (60, "60 мс (дефолт)"),
    (80, "80 мс"),
    (100, "100 мс (при треске звука)"),
    (120, "120 мс"),
    (160, "160 мс"),
    (200, "200 мс"),
    (250, "250 мс (макс. запас)"),
];

/// DirectStorage RAM inflate cache presets (`VICTORY_INFLATE_CACHE_MB`).
pub const INFLATE_CACHE_MB_PRESETS: [(&str, &str); 5] = [
    ("", "Авто (по объёму ОЗУ)"),
    ("0", "0 МБ (выкл)"),
    ("256", "256 МБ"),
    ("512", "512 МБ"),
    ("768", "768 МБ"),
];

/// Persistent disk BCPack cache presets in GiB (`VICTORY_DSTORAGE_CACHE_GB`, default 0 = off).
pub const DSTORAGE_CACHE_GB_PRESETS: [(u32, &str); 6] = [
    (0, "Выкл (0 ГБ, дефолт)"),
    (4, "4 ГБ"),
    (8, "8 ГБ"),
    (16, "16 ГБ"),
    (32, "32 ГБ"),
    (64, "64 ГБ"),
];

/// F9 performance overlay startup mode (`VICTORY_PERF_OVERLAY`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PerfOverlayMode {
    #[default]
    Off,
    Simple,
    Full,
}

impl PerfOverlayMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Simple, Self::Full];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Simple => Some("simple"),
            Self::Full => Some("full"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (переключается по F9)",
            Self::Simple => "Компактный (FPS + 1% low)",
            Self::Full => "Полный (график, CPU/GPU, VRAM)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// F9 performance overlay color theme (`VICTORY_OVERLAY_THEME`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverlayTheme {
    #[default]
    Ember,
    Obsidian,
    Paper,
    Zinc,
    Chalk,
    Ink,
}

impl OverlayTheme {
    pub const ALL: [Self; 6] = [
        Self::Ember,
        Self::Obsidian,
        Self::Paper,
        Self::Zinc,
        Self::Chalk,
        Self::Ink,
    ];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Ember => None,
            Self::Obsidian => Some("obsidian"),
            Self::Paper => Some("paper"),
            Self::Zinc => Some("zinc"),
            Self::Chalk => Some("chalk"),
            Self::Ink => Some("ink"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ember => "Ember (янтарная, дефолт)",
            Self::Obsidian => "Obsidian (тёмная)",
            Self::Paper => "Paper (светлая)",
            Self::Zinc => "Zinc (графитовая)",
            Self::Chalk => "Chalk (меловая)",
            Self::Ink => "Ink (контрастная ч/б)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Top-of-screen pipeline compilation banner mode (`VICTORY_PIPELINE_BANNER`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PipelineBannerMode {
    #[default]
    On,
    Startup,
    Off,
}

impl PipelineBannerMode {
    pub const ALL: [Self; 3] = [Self::On, Self::Startup, Self::Off];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::On => None,
            Self::Startup => Some("startup"),
            Self::Off => Some("off"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::On => "Всегда (старт + пачки >= 10, дефолт)",
            Self::Startup => "Только при запуске (startup)",
            Self::Off => "Скрыть (off)",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Title command-list recording thread priority (`VICTORY_OPT_RECORD_PRIORITY`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordPriorityMode {
    #[default]
    Off,
    Highest,
    Ab,
}

impl RecordPriorityMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Highest, Self::Ab];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Highest => Some("1"),
            Self::Ab => Some("ab"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл (дефолт)",
            Self::Highest => "Высокий (+FPS 8C)",
            Self::Ab => "A/B тест",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Automatic crash minidump mode (`VICTORY_CRASH_DUMP`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CrashDumpMode {
    #[default]
    Small,
    Full,
    Off,
}

impl CrashDumpMode {
    pub const ALL: [Self; 3] = [Self::Small, Self::Full, Self::Off];

    pub fn env_value(self) -> Option<&'static str> {
        match self {
            Self::Small => None,
            Self::Full => Some("full"),
            Self::Off => Some("0"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "Малый (~250 МБ)",
            Self::Full => "Полный",
            Self::Off => "Выкл",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Self {
        Self::ALL.get(i).copied().unwrap_or_default()
    }
}

/// Horizontal 16:9 FOV presets (`VICTORY_FOV_*` / `live.toml`).
pub const FOV_PRESETS: [(u32, &str); 9] = [
    (0, "По умолч."),
    (80, "80°"),
    (85, "85°"),
    (90, "90°"),
    (95, "95°"),
    (100, "100°"),
    (105, "105°"),
    (110, "110°"),
    (120, "120°"),
];

/// F9 performance overlay scale presets (`VICTORY_PANEL_SCALE` / `live.toml`).
pub const PANEL_SCALE_PRESETS: [(u32, &str); 5] = [
    (75, "75%"),
    (100, "100% (дефолт)"),
    (125, "125%"),
    (150, "150%"),
    (200, "200%"),
];

/// Smooth exponential keyboard steering ramp presets (`VICTORY_SMOOTH_STEERING` / `live.toml`).
pub const SMOOTH_STEERING_PRESETS: [(u32, &str); 5] = [
    (0, "Выкл (дефолт)"),
    (80, "80 мс"),
    (120, "120 мс"),
    (160, "160 мс"),
    (220, "220 мс"),
];

fn default_true() -> bool {
    true
}

fn default_100() -> u32 {
    100
}

fn default_audio_buffer_ms() -> u32 {
    DEFAULT_AUDIO_BUFFER_MS
}

fn default_hitch_ms() -> u32 {
    DEFAULT_HITCH_MS
}

fn default_stall_s() -> u32 {
    DEFAULT_STALL_S
}

/// Hardware-aware worker thread counts `(under_threads, land_threads, thin_threads)`
/// derived from the host CPU's logical thread count:
/// - `<= 16` logical threads (e.g., Ryzen 7 7800X3D 8C/16T): `VICTORY_UNDER_THREADS=4`,
///   `VICTORY_LAND_THREADS=4`, `VICTORY_THIN_THREADS=(threads / 2).clamp(2, 8)` (= 8 on 16T).
/// - `> 16` logical threads (e.g., Ryzen 9 9950X 16C/32T): `VICTORY_UNDER_THREADS=8`,
///   `VICTORY_LAND_THREADS=8`, `VICTORY_THIN_THREADS=8`.
pub fn cpu_thread_budget(logical_threads: usize) -> (usize, usize, usize) {
    let under = if logical_threads <= 16 { 4 } else { 8 };
    let land = if logical_threads <= 16 { 4 } else { 8 };
    let thin = (logical_threads / 2).clamp(2, 8);
    (under, land, thin)
}

/// Detects the system's logical CPU thread count (falling back to 8 if unavailable).
pub fn detected_logical_threads() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(8)
}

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
    pub fsr_upscale: FsrUpscaleMode,
    pub framegen: FrameGenMode,
    pub fps_cap: FpsCap,
    pub fit_bars: bool,
    pub raw_keys: bool,
    pub full_rt: bool,
    pub ambient: String,
    pub ambient_air: String,
    pub hair: bool,
    pub texture_guard_strict: bool,
    pub wc_no_back: bool,
    pub early_depth: bool,
    pub thin_lists: bool,
    pub alias_view: bool,
    pub unified_back: bool,
    pub bvh_stub: bool,
    pub rt_skip_const_gi: bool,
    pub narrow_uav_buf: NarrowUavBufMode,
    pub placed_wait: PlacedWaitMode,
    pub residency_priority: ResidencyPriorityMode,
    pub host_float: bool,
    pub lds_lockstep: bool,
    pub mesh_one_dim: bool,
    pub card_windows_mb: u32,
    pub upload_queue_mb: u32,
    pub lazy_compare_mb: u32,
    pub all_mips: bool,
    pub skip_defrag_haze: bool,
    // Wave 4 opt-in experimental switches (all default false)
    pub land_capture: bool,
    pub present_aside: bool,
    pub gpu_detile: bool,
    pub pooled_buffers: bool,
    pub texture_partial: bool,
    pub table_dedupe: bool,
    pub occlusion_queries: bool,
    pub view_repoint: bool,
    pub windows_tiled: bool,
    pub lazy_twins: bool,
    pub profile_log: bool,
    // LARP capabilities (plan Sprints 1-3, track T-H). Defaults mirror the
    // runtime defaults so an untouched config emits none of these variables.
    // Diagnostics (N8, N9, N10, N2, N7, N11)
    pub stacks_at_kill: bool,
    pub title_watchdog_off: bool,
    pub agility_system: bool,
    pub byte_views: bool,
    pub aftermath_dir: String,
    pub aftermath_path: String,
    pub leave_out: String,
    // VRAM / memory (N1, N3, N4, N5, N6, N22)
    pub cvv: bool,
    pub residency_tiers: bool,
    pub host_ram_floor_mb: u32,
    pub kept_mips: String,
    pub texture_detail: u32,
    pub audio_lock: bool,
    // FG pacing (N23)
    pub fg_pace_made: bool,
    // Pipeline cache (N19, N20, N21, N18)
    pub keep_drawn_pipelines: bool,
    pub quad_variant_wait: bool,
    pub quad_prewarm: bool,
    pub preload_threads: String,
    pub pipeline_hold_priority: PipelineHoldPriority,
    pub warm_manifest: WarmManifestMode,
    // Overlap round 2 (A4, A5, A6.1, A8, B7, B12 + loop report). Defaults
    // mirror the runtime defaults so an untouched config emits none of these.
    pub state_pool: bool,
    pub skip_untouched_lists: bool,
    pub opt_view_mirror: bool,
    pub descriptor_stripes: u32,
    pub opt_release_held: bool,
    pub wait_spin_us: u32,
    pub loop_report: bool,
    pub nvidia_shadow_replace: NvidiaShadowReplace,
    pub extra_env: String,
    // Convenience round 3 (input / display / UX). Only what differs from the
    // runtime default is emitted into the environment.
    pub mouse_camera: MouseCameraMode,
    pub first_person: bool,
    pub keyboard_driving: bool,
    pub vehicle_auto_center: VehicleAutoCenter,
    pub lmb_melee: bool,
    /// Index into [`ADS_SENS_PRESETS`].
    pub ads_sens: u32,
    /// Index into [`EXPOSURE_PRESETS`].
    pub exposure: u32,
    pub no_tearing: bool,
    pub dark_title: DarkTitle,
    pub skip_intro: bool,
    pub skip_bink: SkipBink,
    pub no_advisor: bool,
    pub no_mods: bool,
    // Round 3 KBM/Vehicle completion + T-PROMPTS + T-HDR + T-HUD + T-DUALSENSE + C2 HWRT.
    // All strictly opt-in: defaults emit nothing so runtime defaults stay untouched.
    #[serde(default)]
    pub map_mouse: MapMouseMode,
    #[serde(default)]
    pub map_wheel_invert: bool,
    #[serde(default)]
    pub flight_mouse: bool,
    #[serde(default)]
    pub prompts_mode: PromptsMode,
    #[serde(default)]
    pub hdr: bool,
    /// Peak luminance override in nits (`0` = EDID auto, no emit).
    #[serde(default)]
    pub hdr_max_nits: u32,
    /// SDR/UI paper-white brightness in nits (`0` = 150 nits default, no emit).
    #[serde(default)]
    pub hdr_paper_white: u32,
    #[serde(default)]
    pub hud_placement: HudPlacement,
    /// Index into [`HUD_SCALE_PRESETS`] (`0` = 100% default, no emit).
    #[serde(default)]
    pub hud_scale: u32,
    #[serde(default)]
    pub ds_triggers: DsTriggersMode,
    #[serde(default)]
    pub ds_trigger_strength: DsTriggerStrength,
    #[serde(default)]
    pub ds_lightbar: DsLightbarMode,
    #[serde(default)]
    pub ds_player_leds: DsPlayerLedsMode,
    #[serde(default)]
    pub ds_haptics: DsHapticsMode,
    #[serde(default)]
    pub ds_touchpad: DsTouchpadMode,
    /// C2 HWRT: Hardware DXR 1.1 inline ray query (`VICTORY_HW_RT=1`).
    #[serde(default)]
    pub hw_rt: bool,

    // VODKA v0.6.3 integration controls (all defaults match runtime defaults
    // so an untouched config emits zero extra env vars & causes 0% cache churn).
    #[serde(default)]
    pub dlss_rr: bool,
    #[serde(default)]
    pub dlss_rr_preset: DlssRrPreset,
    #[serde(default = "default_true")]
    pub dlss_keep_sr: bool,
    /// Sharpening strength in percent (`0..=100`, `0` = off -> `VICTORY_SHARPEN`).
    #[serde(default)]
    pub sharpen_pct: u32,
    #[serde(default)]
    pub sharpen_mode: SharpenMode,
    #[serde(default)]
    pub mip_bias: MipBiasMode,
    #[serde(default)]
    pub reflex: ReflexMode,
    #[serde(default)]
    pub vsync: bool,
    #[serde(default)]
    pub ultrawide: bool,
    #[serde(default)]
    pub weather_fix: bool,
    // Post-processing toggles (all default ON -> omit when true, emit "0" when false)
    #[serde(default = "default_true")]
    pub depth_of_field: bool,
    #[serde(default = "default_true")]
    pub vignette: bool,
    #[serde(default = "default_true")]
    pub aim_vignette: bool,
    #[serde(default = "default_true")]
    pub dark_edges: bool,
    #[serde(default = "default_true")]
    pub heat_haze: bool,
    #[serde(default = "default_true")]
    pub motion_blur: bool,
    /// Title motion blur scale in percent (`25..=200`, default `100`).
    #[serde(default = "default_100")]
    pub motion_blur_scale_pct: u32,
    // Live world & performance sliders (env + live.toml)
    #[serde(default = "default_100")]
    pub draw_scale_pct: u32,
    #[serde(default = "default_100")]
    pub crowd_density_pct: u32,
    #[serde(default = "default_100")]
    pub traffic_density_pct: u32,
    /// Live SettingsManager FPS cap (`0` = auto/defer to `fps_cap`, else `20|30|40|60`).
    #[serde(default)]
    pub live_frame_rate: u32,
    // Audio, language, engine, caches & diagnostics
    #[serde(default)]
    pub game_language: String,
    #[serde(default = "default_true")]
    pub audio_async: bool,
    #[serde(default = "default_audio_buffer_ms")]
    pub audio_buffer_ms: u32,
    #[serde(default = "default_true")]
    pub denormals_ftz: bool,
    #[serde(default)]
    pub inflate_cache_mb: String,
    #[serde(default)]
    pub dstorage_cache_gb: u32,
    #[serde(default = "default_true")]
    pub mesh_exact: bool,
    #[serde(default = "default_true")]
    pub cull_first: bool,
    #[serde(default = "default_true")]
    pub driver_cache_trim: bool,
    #[serde(default = "default_hitch_ms")]
    pub hitch_ms: u32,
    #[serde(default = "default_stall_s")]
    pub stall_s: u32,
    #[serde(default)]
    pub skip_nvprofile_prompt: bool,
    // Controls & overlay
    #[serde(default = "default_true")]
    pub mouse_raw_thread: bool,
    /// When `false` (default), the 330 deg/s turn-rate clamp is removed;
    /// when `true`, emits `VICTORY_TURN_LIMIT=1` to keep the console clamp.
    #[serde(default)]
    pub keep_turn_limit: bool,
    #[serde(default)]
    pub native_actions: bool,
    #[serde(default)]
    pub menu_mouse: bool,
    #[serde(default)]
    pub hide_pad_cursor: bool,
    #[serde(default)]
    pub perf_overlay: PerfOverlayMode,
    #[serde(default)]
    pub overlay_theme: OverlayTheme,
    #[serde(default)]
    pub pipeline_banner: PipelineBannerMode,

    // Wave 1-4 runtime features (all with backward-compatible #[serde(default)]):
    // zero-shader screenfx, 4-view FOV, F9 scale, smooth steering, even pacing,
    // NVIDIA placed RT (#3285), CL recording priority, parachute guard, crash dumps, safe mode.
    #[serde(default = "default_true")]
    pub film_grain: bool,
    #[serde(default = "default_true")]
    pub lens_flares: bool,
    #[serde(default)]
    pub fov_third_on_foot: u32,
    #[serde(default)]
    pub fov_third_vehicle: u32,
    #[serde(default)]
    pub fov_first_on_foot: u32,
    #[serde(default)]
    pub fov_first_vehicle: u32,
    #[serde(default = "default_100")]
    pub panel_scale: u32,
    #[serde(default)]
    pub smooth_steering_ms: u32,
    #[serde(default)]
    pub even_pacing: bool,
    #[serde(default)]
    pub committed_rt_placed: bool,
    #[serde(default)]
    pub record_priority: RecordPriorityMode,
    #[serde(default)]
    pub parachute_guard: bool,
    #[serde(default)]
    pub crash_dump: CrashDumpMode,
    #[serde(default)]
    pub safe_mode: bool,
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
            fsr_upscale: FsrUpscaleMode::Off,
            framegen: FrameGenMode::Off,
            fps_cap: FpsCap::Fps60,
            fit_bars: true,
            raw_keys: true,
            full_rt: true,
            ambient: "constant:0.55".to_owned(),
            ambient_air: "0.4".to_owned(),
            hair: true,
            texture_guard_strict: false,
            wc_no_back: true,
            early_depth: true,
            thin_lists: true,
            alias_view: true,
            unified_back: true,
            bvh_stub: true,
            rt_skip_const_gi: false,
            narrow_uav_buf: NarrowUavBufMode::UavOnly,
            placed_wait: PlacedWaitMode::Narrow,
            residency_priority: ResidencyPriorityMode::Auto,
            host_float: true,
            lds_lockstep: true,
            mesh_one_dim: true,
            card_windows_mb: 1024,
            upload_queue_mb: 0,
            lazy_compare_mb: 0,
            all_mips: false,
            skip_defrag_haze: true,
            land_capture: false,
            present_aside: false,
            gpu_detile: false,
            pooled_buffers: false,
            texture_partial: false,
            table_dedupe: false,
            occlusion_queries: false,
            view_repoint: false,
            windows_tiled: false,
            lazy_twins: false,
            profile_log: false,
            stacks_at_kill: false,
            title_watchdog_off: false,
            agility_system: false,
            byte_views: true,
            aftermath_dir: String::new(),
            aftermath_path: String::new(),
            leave_out: String::new(),
            cvv: false,
            residency_tiers: true,
            host_ram_floor_mb: DEFAULT_HOST_RAM_FLOOR_MB,
            kept_mips: String::new(),
            texture_detail: 0,
            audio_lock: false,
            fg_pace_made: true,
            keep_drawn_pipelines: true,
            quad_variant_wait: false,
            quad_prewarm: false,
            preload_threads: String::new(),
            pipeline_hold_priority: PipelineHoldPriority::Below,
            warm_manifest: WarmManifestMode::On,
            state_pool: true,
            skip_untouched_lists: false,
            opt_view_mirror: true,
            descriptor_stripes: 0,
            opt_release_held: true,
            wait_spin_us: 0,
            loop_report: false,
            nvidia_shadow_replace: NvidiaShadowReplace::Auto,
            extra_env: String::new(),
            mouse_camera: MouseCameraMode::Stick,
            first_person: false,
            keyboard_driving: false,
            vehicle_auto_center: VehicleAutoCenter::On,
            lmb_melee: false,
            ads_sens: 0,
            exposure: 4,
            no_tearing: false,
            dark_title: DarkTitle::Auto,
            skip_intro: false,
            skip_bink: SkipBink::Off,
            no_advisor: false,
            no_mods: false,
            map_mouse: MapMouseMode::Off,
            map_wheel_invert: false,
            flight_mouse: false,
            prompts_mode: PromptsMode::Off,
            hdr: false,
            hdr_max_nits: 0,
            hdr_paper_white: 0,
            hud_placement: HudPlacement::Default,
            hud_scale: 0,
            ds_triggers: DsTriggersMode::Off,
            ds_trigger_strength: DsTriggerStrength::Default,
            ds_lightbar: DsLightbarMode::Default,
            ds_player_leds: DsPlayerLedsMode::Off,
            ds_haptics: DsHapticsMode::Off,
            ds_touchpad: DsTouchpadMode::Off,
            hw_rt: false,
            dlss_rr: false,
            dlss_rr_preset: DlssRrPreset::Default,
            dlss_keep_sr: true,
            sharpen_pct: 0,
            sharpen_mode: SharpenMode::Rcas,
            mip_bias: MipBiasMode::Off,
            reflex: ReflexMode::Off,
            vsync: false,
            ultrawide: false,
            weather_fix: false,
            depth_of_field: true,
            vignette: true,
            aim_vignette: true,
            dark_edges: true,
            heat_haze: true,
            motion_blur: true,
            motion_blur_scale_pct: 100,
            draw_scale_pct: 100,
            crowd_density_pct: 100,
            traffic_density_pct: 100,
            live_frame_rate: 0,
            game_language: String::new(),
            audio_async: true,
            audio_buffer_ms: DEFAULT_AUDIO_BUFFER_MS,
            denormals_ftz: true,
            inflate_cache_mb: String::new(),
            dstorage_cache_gb: 0,
            mesh_exact: true,
            cull_first: true,
            driver_cache_trim: true,
            hitch_ms: DEFAULT_HITCH_MS,
            stall_s: DEFAULT_STALL_S,
            skip_nvprofile_prompt: false,
            mouse_raw_thread: true,
            keep_turn_limit: false,
            native_actions: false,
            menu_mouse: false,
            hide_pad_cursor: false,
            perf_overlay: PerfOverlayMode::Off,
            overlay_theme: OverlayTheme::Ember,
            pipeline_banner: PipelineBannerMode::On,
            film_grain: true,
            lens_flares: true,
            fov_third_on_foot: 0,
            fov_third_vehicle: 0,
            fov_first_on_foot: 0,
            fov_first_vehicle: 0,
            panel_scale: 100,
            smooth_steering_ms: 0,
            even_pacing: false,
            committed_rt_placed: false,
            record_priority: RecordPriorityMode::Off,
            parachute_guard: false,
            crash_dump: CrashDumpMode::Small,
            safe_mode: false,
        }
    }
}

impl LauncherConfig {
    /// Updates the resolution preset and auto-enables `ultrawide` when
    /// `3440x1440` (`R3440x1440`) is chosen (`#933`).
    pub fn select_resolution(&mut self, res: ResolutionPreset) {
        self.resolution = res;
        if res == ResolutionPreset::R3440x1440 {
            self.ultrawide = true;
        }
    }

    /// Converts the live-adjustable fields of this config into a
    /// [`crate::live::LiveSettings`] snapshot for atomic `live.toml` updates.
    pub fn to_live_settings(&self) -> crate::live::LiveSettings {
        crate::live::LiveSettings {
            texture_detail: self.texture_detail,
            draw_scale_pct: self.draw_scale_pct,
            crowd_density_pct: self.crowd_density_pct,
            traffic_density_pct: self.traffic_density_pct,
            frame_rate: self.live_frame_rate,
            motion_blur: self.motion_blur,
            motion_blur_scale_pct: self.motion_blur_scale_pct,
            fov_third_on_foot: self.fov_third_on_foot,
            fov_third_vehicle: self.fov_third_vehicle,
            fov_first_on_foot: self.fov_first_on_foot,
            fov_first_vehicle: self.fov_first_vehicle,
            vignette: self.vignette,
            film_grain: self.film_grain,
            lens_flares: self.lens_flares,
            panel_scale: self.panel_scale,
            smooth_steering_ms: self.smooth_steering_ms,
        }
    }

    pub fn wave4_enabled_count(&self) -> usize {
        [
            self.land_capture,
            self.present_aside,
            self.gpu_detile,
            self.pooled_buffers,
            self.texture_partial,
            self.table_dedupe,
            self.occlusion_queries,
            self.view_repoint,
            self.windows_tiled,
            self.lazy_twins,
        ]
        .into_iter()
        .filter(|&on| on)
        .count()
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

    /// Assembles the full set of environment variables for running `victory.exe`,
    /// scaling worker thread counts automatically for the current host CPU.
    pub fn build_env(&self, launcher_dir: &Path) -> BTreeMap<String, String> {
        self.build_env_for_threads(launcher_dir, detected_logical_threads())
    }

    /// Assembles environment variables for a specific logical CPU thread count
    /// (deterministic entry point for tests and hardware-profile verification).
    pub fn build_env_for_threads(
        &self,
        launcher_dir: &Path,
        logical_threads: usize,
    ) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        let (under_threads, land_threads, thin_threads) = cpu_thread_budget(logical_threads);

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
        env.insert("VICTORY_LAND_THREADS".into(), land_threads.to_string());
        env.insert("VICTORY_UNDER_THREADS".into(), under_threads.to_string());
        env.insert("VICTORY_THIN_THREADS".into(), thin_threads.to_string());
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
        // - safe pure UAV->UAV buffer barrier narrowing (`VICTORY_NARROW_UAV_BUF=1` or `all`)
        // - skip opaque/alpha `CS_RayMiss` without BVH + complete `bvh_skinning` dead-RT skip
        env.insert(
            "VICTORY_NARROW_UAV_BUF".into(),
            self.narrow_uav_buf.env_value().into(),
        );

        // Mega-pack high-ROI defaults (all overridable via GUI or `extra_env`):
        // - residency priority gate (default >= 24 GB system RAM to prevent TDR on 8-16 GB PCs)
        // - placed-copy wait policy (default `narrow`, saves up to 12 ms/frame on submit)
        // - ID3D12Device10 relaxed format casting (`VICTORY_ALIAS_VIEW=1`, saves ~3.8 ms GPU)
        match self.residency_priority {
            ResidencyPriorityMode::Auto => {
                env.insert("VICTORY_RESIDENCY_PRIORITY_MIN_GB".into(), "24".into());
            }
            ResidencyPriorityMode::Always => {
                env.insert("VICTORY_RESIDENCY_PRIORITY_MIN_GB".into(), "0".into());
            }
            ResidencyPriorityMode::Off => {
                env.insert("VICTORY_RESIDENCY_PRIORITY".into(), "0".into());
            }
        }
        env.insert(
            "VICTORY_PLACED_WAIT".into(),
            self.placed_wait.env_value().into(),
        );
        env.insert(
            "VICTORY_ALIAS_VIEW".into(),
            if self.alias_view { "1" } else { "0" }.into(),
        );
        if !self.full_rt {
            // Stub out XboxBvhBuilder dispatches when Full RT is off (-320..357 dispatches/frame).
            if self.bvh_stub {
                env.insert("VICTORY_BVH_STUB".into(), "1".into());
            } else {
                env.insert("VICTORY_BVH_STUB".into(), "0".into());
            }
            // Copy-back filtering by XMem memory class (-5..8% frame time without RT).
            if self.unified_back {
                env.insert(
                    "VICTORY_UNIFIED_BACK".into(),
                    "wc,coherent,cpu-only,unknown".into(),
                );
                env.insert("VICTORY_UNIFIED_ALIAS".into(), "1".into());
                env.insert("VICTORY_WC_PIECES".into(), "2".into());
            }
            if self.rt_skip_const_gi {
                env.insert("VICTORY_RT_SKIP_CONST_GI".into(), "1".into());
            }
        }

        // Wave 5A shader compiler & geometry controls
        // Note: `VICTORY_HOST_FLOAT` takes a bitmask (unset -> HOST_FLOAT_ALL=23 on NVIDIA; "0" disables).
        if !self.host_float {
            env.insert("VICTORY_HOST_FLOAT".into(), "0".into());
        }
        if !self.lds_lockstep {
            env.insert("VICTORY_LDS_LOCKSTEP".into(), "0".into());
        }
        if !self.mesh_one_dim {
            env.insert("VICTORY_MESH_ONE_DIM".into(), "0".into());
        }

        // Display fitting & Raw Input controls
        if !self.fit_bars {
            env.insert("VICTORY_FIT_BARS".into(), "0".into());
        }
        if !self.raw_keys {
            env.insert("VICTORY_RAW_KEYS".into(), "0".into());
        }

        // Wave 4 experimental opt-in switches (only emitted when explicitly enabled)
        if self.land_capture {
            env.insert("VICTORY_LAND_CAPTURE".into(), "1".into());
        }
        if self.present_aside {
            env.insert("VICTORY_PRESENT_ASIDE".into(), "1".into());
        }
        if self.gpu_detile {
            env.insert("VICTORY_GPU_DETILE".into(), "1".into());
        }
        if self.pooled_buffers {
            env.insert("VICTORY_POOLED_BUFFERS".into(), "1".into());
        }
        if self.texture_partial {
            env.insert("VICTORY_TEXTURE_PARTIAL".into(), "1".into());
        }
        if self.table_dedupe {
            env.insert("VICTORY_TABLE_DEDUPE".into(), "1".into());
        }
        if self.occlusion_queries {
            env.insert("VICTORY_QUERIES".into(), "1".into());
        }
        if self.view_repoint {
            env.insert("VICTORY_VIEW_REPOINT".into(), "1".into());
        }
        if self.windows_tiled {
            env.insert("VICTORY_WINDOWS_TILED".into(), "1".into());
        }
        if self.lazy_twins {
            env.insert("VICTORY_LAZY_TWINS".into(), "1".into());
        }

        // LARP diagnostics (plan N8, N9, N10, N2, N7, N11): emitted only when
        // explicitly changed from the runtime default (unset = as before).
        if self.stacks_at_kill {
            env.insert("VICTORY_STACKS_AT_KILL".into(), "1".into());
        }
        if self.title_watchdog_off {
            env.insert("VICTORY_TITLE_WATCHDOG".into(), "0".into());
        }
        if self.agility_system {
            env.insert("VICTORY_AGILITY".into(), "0".into());
        }
        if !self.byte_views {
            env.insert("VICTORY_BYTE_VIEWS".into(), "0".into());
        }
        if !self.aftermath_dir.trim().is_empty() {
            env.insert(
                "VICTORY_AFTERMATH".into(),
                self.aftermath_dir.trim().to_owned(),
            );
        }
        if !self.aftermath_path.trim().is_empty() {
            env.insert(
                "VICTORY_AFTERMATH_PATH".into(),
                self.aftermath_path.trim().to_owned(),
            );
        }
        if !self.leave_out.trim().is_empty() {
            env.insert("VICTORY_LEAVE_OUT".into(), self.leave_out.trim().to_owned());
        }

        // LARP VRAM / memory valves (plan N1, N3, N4, N5, N6, N22).
        if self.cvv {
            env.insert("VICTORY_CVV".into(), "1".into());
        }
        if !self.residency_tiers {
            env.insert("VICTORY_RESIDENCY_TIERS".into(), "0".into());
        }
        if self.host_ram_floor_mb != DEFAULT_HOST_RAM_FLOOR_MB {
            env.insert(
                "VICTORY_HOST_RAM_FLOOR_MB".into(),
                self.host_ram_floor_mb.to_string(),
            );
        }
        if !self.kept_mips.trim().is_empty() {
            env.insert(
                "VICTORY_KEPT_MIPS_MB".into(),
                self.kept_mips.trim().to_owned(),
            );
        }
        if self.texture_detail > 0 {
            env.insert(
                "VICTORY_TEXTURE_DETAIL".into(),
                self.texture_detail.min(2).to_string(),
            );
        }
        if self.audio_lock {
            env.insert("VICTORY_AUDIO_LOCK".into(), "1".into());
        }

        // FG pacing from GPU-made frames (plan N23, on unless rolled back).
        if !self.fg_pace_made {
            env.insert("VICTORY_FG_PACE_MADE".into(), "0".into());
        }

        // LARP pipeline cache (plan N19, N20, N21, N18).
        if !self.keep_drawn_pipelines {
            env.insert("VICTORY_KEEP_DRAWN_PIPELINES".into(), "0".into());
        }
        if self.quad_variant_wait {
            env.insert("VICTORY_QUAD_VARIANT_WAIT".into(), "1".into());
        }
        if self.quad_prewarm {
            env.insert("VICTORY_QUAD_PREWARM".into(), "1".into());
        }
        if !self.preload_threads.trim().is_empty() {
            env.insert(
                "VICTORY_PRELOAD_THREADS".into(),
                self.preload_threads.trim().to_owned(),
            );
        }
        if let Some(v) = self.pipeline_hold_priority.env_value() {
            env.insert("VICTORY_PIPELINE_HOLD_PRIORITY".into(), v.into());
        }
        if let Some(v) = self.warm_manifest.env_value() {
            env.insert("VICTORY_WARM_MANIFEST".into(), v.into());
        }

        // Overlap round 2 (A4, A5, A6.1, A8, B7, B12 + loop report): emitted
        // only when explicitly changed from the runtime default (unset = as
        // before). Rollback valves emit "0"; opt-ins emit "1"; the stripe
        // mode and spin window are clamped to the runtime ranges.
        if !self.state_pool {
            env.insert("VICTORY_STATE_POOL".into(), "0".into());
        }
        if self.skip_untouched_lists {
            env.insert("VICTORY_SKIP_UNTOUCHED_LISTS".into(), "1".into());
        }
        if !self.opt_view_mirror {
            env.insert("VICTORY_OPT_VIEW_MIRROR".into(), "0".into());
        }
        if self.descriptor_stripes > 0 {
            env.insert(
                "VICTORY_DESCRIPTOR_STRIPES".into(),
                self.descriptor_stripes.min(2).to_string(),
            );
        }
        if !self.opt_release_held {
            env.insert("VICTORY_OPT_RELEASE_HELD".into(), "0".into());
        }
        if self.wait_spin_us > 0 {
            env.insert(
                "VICTORY_WAIT_SPIN_US".into(),
                self.wait_spin_us.min(MAX_WAIT_SPIN_US).to_string(),
            );
        }
        if self.loop_report {
            env.insert("VICTORY_LOOP_REPORT".into(), "1".into());
        }
        if let Some(v) = self.nvidia_shadow_replace.env_value() {
            env.insert("VICTORY_NVIDIA_SHADOW_REPLACE".into(), v.into());
        }

        // Convenience round 3: emitted only when changed from the runtime
        // default (unset = the title behaves as before).
        if let Some(v) = self.mouse_camera.env_value() {
            env.insert("VICTORY_MOUSE_CAMERA".into(), v.into());
        }
        if self.first_person {
            env.insert("VICTORY_FIRST_PERSON".into(), "1".into());
        }
        if self.keyboard_driving {
            env.insert("VICTORY_KEYBOARD_DRIVING".into(), "1".into());
        }
        if let Some(v) = self.vehicle_auto_center.env_value() {
            env.insert("VICTORY_VEHICLE_AUTO_CENTER".into(), v.into());
        }
        if self.lmb_melee {
            env.insert("VICTORY_LMB_MELEE".into(), "1".into());
        }
        if let Some((value, _)) = ADS_SENS_PRESETS.get(self.ads_sens as usize)
            && *value != 1.0
        {
            env.insert("VICTORY_ADS_SENS".into(), value.to_string());
        }
        if let Some((value, _)) = EXPOSURE_PRESETS.get(self.exposure as usize)
            && *value != 0.0
        {
            env.insert("VICTORY_EXPOSURE".into(), value.to_string());
        }
        if self.no_tearing {
            env.insert("VICTORY_NO_TEARING".into(), "1".into());
        }
        if let Some(v) = self.dark_title.env_value() {
            env.insert("VICTORY_DARK_TITLE".into(), v.into());
        }
        if self.skip_intro {
            env.insert("VICTORY_SKIP_INTRO".into(), "1".into());
        }
        if let Some(v) = self.skip_bink.env_value() {
            env.insert("VICTORY_SKIP_BINK".into(), v.into());
        }
        if self.no_advisor {
            env.insert("VICTORY_NO_ADVISOR".into(), "1".into());
        }
        if self.no_mods {
            env.insert("VICTORY_NO_MODS".into(), "1".into());
        }
        if let Some(v) = self.map_mouse.env_value() {
            env.insert("VICTORY_MAP_MOUSE".into(), v.into());
        }
        if self.map_wheel_invert {
            env.insert("VICTORY_MAP_WHEEL_INVERT".into(), "1".into());
        }
        if self.flight_mouse {
            env.insert("VICTORY_FLIGHT_MOUSE".into(), "1".into());
        }
        if let Some(v) = self.prompts_mode.env_value() {
            env.insert("VICTORY_PROMPTS".into(), v.into());
        }

        // T-HDR: HDR10 presentation (opt-in; defaults emit nothing).
        if self.hdr {
            env.insert("VICTORY_HDR".into(), "1".into());
        }
        if self.hdr_max_nits > 0 {
            env.insert(
                "VICTORY_HDR_MAX_NITS".into(),
                self.hdr_max_nits.clamp(200, 10_000).to_string(),
            );
        }
        if self.hdr_paper_white > 0 {
            env.insert(
                "VICTORY_HDR_PAPER_WHITE".into(),
                self.hdr_paper_white.clamp(80, 500).to_string(),
            );
        }

        // T-HUD: Ultrawide radar placement and scale (opt-in; defaults emit nothing).
        if let Some(v) = self.hud_placement.env_value() {
            env.insert("VICTORY_HUD_PLACEMENT".into(), v.into());
        }
        if let Some((value, _)) = HUD_SCALE_PRESETS.get(self.hud_scale as usize)
            && !value.is_empty()
        {
            env.insert("VICTORY_HUD_SCALE".into(), (*value).into());
        }

        // T-DUALSENSE: Adaptive triggers, lightbar, player LEDs, USB WASAPI
        // haptics, and capacitive touchpad (all strictly opt-in).
        if let Some(v) = self.ds_triggers.env_value() {
            env.insert("VICTORY_DS_TRIGGERS".into(), v.into());
        }
        if let Some(v) = self.ds_trigger_strength.env_value() {
            env.insert("VICTORY_DS_TRIGGER_STRENGTH".into(), v.into());
        }
        if let Some(v) = self.ds_lightbar.env_value() {
            env.insert("VICTORY_DS_LIGHTBAR".into(), v.into());
        }
        if let Some(v) = self.ds_player_leds.env_value() {
            env.insert("VICTORY_DS_PLAYER_LEDS".into(), v.into());
        }
        if let Some(v) = self.ds_haptics.env_value() {
            env.insert("VICTORY_DS_HAPTICS".into(), v.into());
        }
        if let Some(v) = self.ds_touchpad.env_value() {
            env.insert("VICTORY_DS_TOUCHPAD".into(), v.into());
        }

        // C2 HWRT: Hardware DXR 1.1 inline ray query (opt-in; default off).
        if self.hw_rt {
            env.insert("VICTORY_HW_RT".into(), "1".into());
        }

        // VODKA v0.6.3 integration switches (strictly omit at default values so
        // untouched defaults cause 0% shader/pipeline cache invalidation).
        if self.dlss_rr {
            env.insert("VICTORY_DLSS_RR".into(), "1".into());
        }
        if let Some(v) = self.dlss_rr_preset.env_value() {
            env.insert("VICTORY_RR_PRESET".into(), v.into());
        }
        if !self.dlss_keep_sr {
            env.insert("VICTORY_DLSS_KEEP_SR".into(), "0".into());
        }
        if self.sharpen_pct > 0 {
            let val = self.sharpen_pct.min(100) as f32 / 100.0;
            let s = format!("{val:.2}");
            let trimmed = s.trim_end_matches('0').trim_end_matches('.').to_owned();
            env.insert("VICTORY_SHARPEN".into(), trimmed);
        }
        if let Some(v) = self.sharpen_mode.env_value() {
            env.insert("VICTORY_SHARPEN_MODE".into(), v.into());
        }
        if let Some(v) = self.mip_bias.env_value() {
            env.insert("VICTORY_MIP_BIAS".into(), v.into());
        }
        if let Some(v) = self.reflex.env_value() {
            env.insert("VICTORY_REFLEX".into(), v.into());
        }
        if self.vsync {
            env.insert("VICTORY_VSYNC".into(), "1".into());
        }
        if self.ultrawide {
            env.insert("VICTORY_ULTRAWIDE".into(), "1".into());
        }
        if self.weather_fix {
            env.insert("VICTORY_WEATHER_FIX".into(), "1".into());
        }
        if !self.depth_of_field {
            env.insert("VICTORY_DEPTH_OF_FIELD".into(), "0".into());
        }
        if !self.vignette {
            env.insert("VICTORY_VIGNETTE".into(), "0".into());
        }
        if !self.aim_vignette {
            env.insert("VICTORY_AIM_VIGNETTE".into(), "0".into());
        }
        if !self.dark_edges {
            env.insert("VICTORY_DARK_EDGES".into(), "0".into());
        }
        if !self.heat_haze {
            env.insert("VICTORY_HEAT_HAZE".into(), "0".into());
        }
        if !self.motion_blur {
            env.insert("VICTORY_MOTION_BLUR".into(), "0".into());
        }
        if self.motion_blur_scale_pct != 100 {
            let val = self.motion_blur_scale_pct.clamp(25, 200) as f32 / 100.0;
            let s = format!("{val:.2}");
            let trimmed = s.trim_end_matches('0').trim_end_matches('.').to_owned();
            env.insert("VICTORY_MOTION_BLUR_SCALE".into(), trimmed);
        }
        if self.draw_scale_pct != 100 {
            env.insert(
                "VICTORY_DRAW_SCALE".into(),
                format!("{}%", self.draw_scale_pct.clamp(20, 150)),
            );
        }
        if self.crowd_density_pct != 100 {
            env.insert(
                "VICTORY_CROWD_DENSITY".into(),
                format!("{}%", self.crowd_density_pct.clamp(0, 150)),
            );
        }
        if self.traffic_density_pct != 100 {
            env.insert(
                "VICTORY_TRAFFIC_DENSITY".into(),
                format!("{}%", self.traffic_density_pct.clamp(0, 150)),
            );
        }
        if !self.game_language.trim().is_empty() {
            env.insert(
                "VICTORY_GAME_LANGUAGE".into(),
                self.game_language.trim().to_owned(),
            );
        }
        if !self.audio_async {
            env.insert("VICTORY_AUDIO_ASYNC".into(), "0".into());
        }
        if self.audio_buffer_ms != DEFAULT_AUDIO_BUFFER_MS {
            env.insert(
                "VICTORY_AUDIO_BUFFER_MS".into(),
                self.audio_buffer_ms.clamp(20, 250).to_string(),
            );
        }
        if !self.denormals_ftz {
            env.insert("VICTORY_DENORMALS".into(), "0".into());
        }
        if !self.inflate_cache_mb.trim().is_empty() {
            env.insert(
                "VICTORY_INFLATE_CACHE_MB".into(),
                self.inflate_cache_mb.trim().to_owned(),
            );
        }
        if self.dstorage_cache_gb > 0 {
            env.insert(
                "VICTORY_DSTORAGE_CACHE_GB".into(),
                self.dstorage_cache_gb.to_string(),
            );
        }
        if !self.mesh_exact {
            env.insert("VICTORY_MESH_EXACT".into(), "0".into());
        }
        if !self.cull_first {
            env.insert("VICTORY_CULL_FIRST".into(), "0".into());
        }
        if !self.driver_cache_trim {
            env.insert("VICTORY_DRIVER_CACHE_TRIM".into(), "0".into());
        }
        if self.hitch_ms != DEFAULT_HITCH_MS {
            env.insert("VICTORY_HITCH_MS".into(), self.hitch_ms.to_string());
        }
        if self.stall_s != DEFAULT_STALL_S {
            env.insert("VICTORY_STALL_S".into(), self.stall_s.to_string());
        }
        if !self.mouse_raw_thread {
            env.insert("VICTORY_MOUSE_RAW_THREAD".into(), "0".into());
        }
        if self.keep_turn_limit {
            env.insert("VICTORY_TURN_LIMIT".into(), "1".into());
        }
        if self.native_actions {
            env.insert("VICTORY_NATIVE_ACTIONS".into(), "1".into());
        }
        if self.menu_mouse {
            env.insert("VICTORY_MENU_MOUSE".into(), "1".into());
        }
        if self.hide_pad_cursor {
            env.insert("VICTORY_HIDE_PAD_CURSOR".into(), "1".into());
        }
        if let Some(v) = self.perf_overlay.env_value() {
            env.insert("VICTORY_PERF_OVERLAY".into(), v.into());
        }
        if let Some(v) = self.overlay_theme.env_value() {
            env.insert("VICTORY_OVERLAY_THEME".into(), v.into());
        }
        if let Some(v) = self.pipeline_banner.env_value() {
            env.insert("VICTORY_PIPELINE_BANNER".into(), v.into());
        }

        // Wave 1-4 runtime switches (strictly omit at default values).
        if !self.film_grain {
            env.insert("VICTORY_FILM_GRAIN".into(), "0".into());
        }
        if !self.lens_flares {
            env.insert("VICTORY_LENS_FLARES".into(), "0".into());
        }
        for (key, deg) in [
            ("VICTORY_FOV_3P_FOOT", self.fov_third_on_foot),
            ("VICTORY_FOV_3P_VEHICLE", self.fov_third_vehicle),
            ("VICTORY_FOV_1P_FOOT", self.fov_first_on_foot),
            ("VICTORY_FOV_1P_VEHICLE", self.fov_first_vehicle),
        ] {
            if (80..=120).contains(&deg) {
                env.insert(key.into(), deg.to_string());
            }
        }
        if self.panel_scale != 100 {
            env.insert(
                "VICTORY_PANEL_SCALE".into(),
                self.panel_scale.clamp(75, 200).to_string(),
            );
        }
        if self.smooth_steering_ms > 0 {
            env.insert(
                "VICTORY_SMOOTH_STEERING".into(),
                self.smooth_steering_ms.clamp(30, 500).to_string(),
            );
        }
        if self.even_pacing {
            env.insert("VICTORY_EVEN_PACING".into(), "1".into());
        }
        if self.committed_rt_placed {
            env.insert("VICTORY_COMMITTED_RT_PLACED".into(), "1".into());
        }
        if let Some(v) = self.record_priority.env_value() {
            env.insert("VICTORY_OPT_RECORD_PRIORITY".into(), v.into());
        }
        if self.parachute_guard {
            env.insert("VICTORY_PARACHUTE_GUARD".into(), "1".into());
        }
        if let Some(v) = self.crash_dump.env_value() {
            env.insert("VICTORY_CRASH_DUMP".into(), v.into());
        }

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
                ResolutionPreset::R3440x1440 => {
                    env.insert("VICTORY_NATIVE_ULTRAWIDE".into(), "1".into());
                    if self.ultrawide {
                        env.insert("VICTORY_ULTRAWIDE".into(), "1".into());
                    }
                }
                ResolutionPreset::R1920x1200 => {
                    env.insert("VICTORY_NATIVE_OUTPUT".into(), "1920x1200".into());
                }
            }
        }

        // Frame rate target: when live `VICTORY_FRAME_RATE` (20/30/40/60) is
        // selected, let SettingsManager + `apply_live_fps()` drive it instead of
        // freezing the clock via static `VICTORY_FRAME_INTERVAL_MS`.
        if self.live_frame_rate > 0 {
            env.insert(
                "VICTORY_FRAME_RATE".into(),
                self.live_frame_rate.clamp(1, 1000).to_string(),
            );
        } else {
            if let Some(ms) = self.fps_cap.interval_ms() {
                env.insert("VICTORY_FRAME_INTERVAL_MS".into(), ms.into());
            }
            if self.fps_cap.needs_120hz() {
                env.insert("VICTORY_DISPLAY_REFRESH".into(), "120".into());
            }
        }

        // DLSS Super Resolution, AMD FSR 3.1/4 Upscaling & Frame Generation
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
        if let Some(fsr_val) = self.fsr_upscale.env_value() {
            env.insert("VICTORY_FSR_UPSCALE".into(), fsr_val.into());
        }
        match self.fsr_upscale {
            FsrUpscaleMode::On => {
                // Forced AMD FSR 3.1/4 in place of DLSS; reuse `dlss_mode` as quality scale.
                let mode = self.dlss_mode.env_value().unwrap_or("quality");
                env.insert("VICTORY_DLSS_MODE".into(), mode.into());
            }
            FsrUpscaleMode::Auto => {
                if let Some(mode) = self.dlss_mode.env_value() {
                    env.insert("VICTORY_DLSS".into(), "1".into());
                    env.insert("VICTORY_DLSS_MODE".into(), mode.into());
                    if self.dlss_preset != DlssPreset::Default {
                        env.insert(
                            "VICTORY_DLSS_PRESET".into(),
                            self.dlss_preset.env_value().into(),
                        );
                    }
                } else {
                    env.insert("VICTORY_DLSS_MODE".into(), "quality".into());
                }
            }
            FsrUpscaleMode::Off => {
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
            }
        }
        if let Some(frames) = self.framegen.frames_multiplier() {
            env.insert("VICTORY_FRAMEGEN".into(), "1".into());
            env.insert("VICTORY_FRAMEGEN_FRAMES".into(), frames.into());
        } else if self.framegen.is_fsr() {
            env.insert("VICTORY_FSR_FRAMEGEN".into(), "1".into());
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

/// Interprets a raw `HwSchMode` DWORD value from `GraphicsDrivers` (VODKA `#269`):
/// `2` = explicitly on (`Some(true)`), `1` = explicitly off (`Some(false)`),
/// absent / unknown = indeterminate (`None`, never `Some(false)`).
pub(crate) fn interpret_hags_mode(mode: Option<u32>) -> Option<bool> {
    match mode {
        Some(2) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Returns `Some(true)` if Windows Hardware-Accelerated GPU Scheduling (HAGS)
/// is explicitly enabled (`HwSchMode == 2`), `Some(false)` ONLY if explicitly
/// disabled (`HwSchMode == 1`), or `None` when the value is absent/unreadable
/// (VODKA `#269`). Required for NVIDIA DLSS Frame Generation on Windows 10/11.
#[cfg(windows)]
pub fn hags_enabled() -> Option<bool> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW,
    };

    let subkey: Vec<u16> = OsStr::new(r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let value: Vec<u16> = OsStr::new("HwSchMode")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut data: u32 = 0;
    let mut size: u32 = size_of::<u32>() as u32;
    // SAFETY: NUL-terminated UTF-16 names and properly sized DWORD output buffer.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            std::ptr::from_mut(&mut data).cast(),
            &mut size,
        )
    };
    let raw = (status == 0 && size == size_of::<u32>() as u32).then_some(data);
    interpret_hags_mode(raw)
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
            resolution: ResolutionPreset::R3440x1440,
            display_mode: DisplayMode::Borderless,
            dlss_mode: DlssMode::Quality,
            dlss_preset: DlssPreset::K,
            fsr_upscale: FsrUpscaleMode::Auto,
            framegen: FrameGenMode::X6,
            fps_cap: FpsCap::Fps60,
            fit_bars: false,
            raw_keys: false,
            full_rt: false,
            ambient: "constant:0.8".into(),
            ambient_air: "1.5".into(),
            hair: false,
            texture_guard_strict: false,
            wc_no_back: true,
            early_depth: true,
            thin_lists: true,
            alias_view: false,
            unified_back: false,
            bvh_stub: false,
            rt_skip_const_gi: true,
            narrow_uav_buf: NarrowUavBufMode::All,
            placed_wait: PlacedWaitMode::Refuse,
            residency_priority: ResidencyPriorityMode::Off,
            host_float: false,
            lds_lockstep: false,
            mesh_one_dim: false,
            card_windows_mb: 2048,
            upload_queue_mb: 2,
            lazy_compare_mb: 64,
            all_mips: false,
            skip_defrag_haze: false,
            land_capture: true,
            present_aside: true,
            gpu_detile: true,
            pooled_buffers: true,
            texture_partial: true,
            table_dedupe: true,
            occlusion_queries: true,
            view_repoint: true,
            windows_tiled: true,
            lazy_twins: true,
            profile_log: false,
            stacks_at_kill: true,
            title_watchdog_off: true,
            agility_system: true,
            byte_views: false,
            aftermath_dir: r"D:\dumps\aftermath".into(),
            aftermath_path: r"C:\sdk\aftermath".into(),
            leave_out: "0123456789abcdef,fedcba9876543210".into(),
            cvv: true,
            residency_tiers: false,
            host_ram_floor_mb: 1024,
            kept_mips: "256".into(),
            texture_detail: 2,
            audio_lock: true,
            fg_pace_made: false,
            keep_drawn_pipelines: false,
            quad_variant_wait: true,
            quad_prewarm: true,
            preload_threads: "high".into(),
            pipeline_hold_priority: PipelineHoldPriority::Normal,
            warm_manifest: WarmManifestMode::Verify,
            state_pool: false,
            skip_untouched_lists: true,
            opt_view_mirror: false,
            descriptor_stripes: 2,
            opt_release_held: false,
            wait_spin_us: 120,
            loop_report: true,
            nvidia_shadow_replace: NvidiaShadowReplace::O3,
            extra_env: "FOO=bar; RUST_LOG=debug".into(),
            mouse_camera: MouseCameraMode::Direct,
            first_person: true,
            keyboard_driving: true,
            vehicle_auto_center: VehicleAutoCenter::Auto,
            lmb_melee: true,
            ads_sens: 3,
            exposure: 2,
            no_tearing: true,
            dark_title: DarkTitle::Off,
            skip_intro: true,
            skip_bink: SkipBink::NotLooping,
            no_advisor: true,
            no_mods: true,
            map_mouse: MapMouseMode::Full,
            map_wheel_invert: true,
            flight_mouse: true,
            prompts_mode: PromptsMode::PlayStation,
            hdr: true,
            hdr_max_nits: 1000,
            hdr_paper_white: 200,
            hud_placement: HudPlacement::Edges,
            hud_scale: 2,
            ds_triggers: DsTriggersMode::Auto,
            ds_trigger_strength: DsTriggerStrength::Medium,
            ds_lightbar: DsLightbarMode::Dynamic,
            ds_player_leds: DsPlayerLedsMode::P2,
            ds_haptics: DsHapticsMode::Auto,
            ds_touchpad: DsTouchpadMode::Split,
            hw_rt: true,
            dlss_rr: true,
            dlss_rr_preset: DlssRrPreset::F,
            dlss_keep_sr: false,
            sharpen_pct: 50,
            sharpen_mode: SharpenMode::Cas,
            mip_bias: MipBiasMode::AutoSoft,
            reflex: ReflexMode::Boost,
            vsync: true,
            ultrawide: true,
            weather_fix: true,
            depth_of_field: false,
            vignette: false,
            aim_vignette: false,
            dark_edges: false,
            heat_haze: false,
            motion_blur: false,
            motion_blur_scale_pct: 50,
            draw_scale_pct: 75,
            crowd_density_pct: 50,
            traffic_density_pct: 125,
            live_frame_rate: 40,
            game_language: "ru-RU".into(),
            audio_async: false,
            audio_buffer_ms: 100,
            denormals_ftz: false,
            inflate_cache_mb: "512".into(),
            dstorage_cache_gb: 16,
            mesh_exact: false,
            cull_first: false,
            driver_cache_trim: false,
            hitch_ms: 100,
            stall_s: 30,
            skip_nvprofile_prompt: true,
            mouse_raw_thread: false,
            keep_turn_limit: true,
            native_actions: true,
            menu_mouse: true,
            hide_pad_cursor: true,
            perf_overlay: PerfOverlayMode::Full,
            overlay_theme: OverlayTheme::Obsidian,
            pipeline_banner: PipelineBannerMode::Startup,
            film_grain: false,
            lens_flares: false,
            fov_third_on_foot: 100,
            fov_third_vehicle: 110,
            fov_first_on_foot: 95,
            fov_first_vehicle: 90,
            panel_scale: 150,
            smooth_steering_ms: 160,
            even_pacing: true,
            committed_rt_placed: true,
            record_priority: RecordPriorityMode::Highest,
            parachute_guard: true,
            crash_dump: CrashDumpMode::Full,
            safe_mode: true,
        };
        assert_eq!(cfg.wave4_enabled_count(), 10);
        let encoded = toml::to_string_pretty(&cfg).unwrap();
        let decoded: LauncherConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(cfg, decoded);
    }

    #[test]
    fn old_toml_without_new_fields_loads_backwards_compatibly() {
        let legacy_toml = r#"
game_dir = 'I:\GTA.6\Game'
streamline_dir = 'C:\sdk\streamline\bin\x64'
cache_dir = 'C:\cache\victory'
console = "series-x"
resolution = "r1440p"
display_mode = "borderless"
dlss_mode = "quality"
dlss_preset = "k"
framegen = "x2"
fps_cap = "fps60"
full_rt = false
ambient = "constant:0.55"
ambient_air = "0.4"
hair = true
texture_guard_strict = false
wc_no_back = true
early_depth = true
thin_lists = true
card_windows_mb = 1024
upload_queue_mb = 0
lazy_compare_mb = 0
all_mips = true
skip_defrag_haze = true
profile_log = false
extra_env = ""
"#;
        let decoded: LauncherConfig = toml::from_str(legacy_toml).unwrap();
        assert_eq!(decoded.resolution, ResolutionPreset::R1440p);
        assert_eq!(decoded.dlss_mode, DlssMode::Quality);
        assert_eq!(decoded.framegen, FrameGenMode::X2);
        assert_eq!(decoded.fsr_upscale, FsrUpscaleMode::Off);
        assert!(decoded.fit_bars);
        assert!(decoded.raw_keys);
        assert!(decoded.alias_view);
        assert!(decoded.unified_back);
        assert!(decoded.bvh_stub);
        assert!(!decoded.rt_skip_const_gi);
        assert_eq!(decoded.narrow_uav_buf, NarrowUavBufMode::UavOnly);
        assert_eq!(decoded.placed_wait, PlacedWaitMode::Narrow);
        assert_eq!(decoded.residency_priority, ResidencyPriorityMode::Auto);
        assert!(decoded.host_float);
        assert!(decoded.lds_lockstep);
        assert!(decoded.mesh_one_dim);
        assert_eq!(decoded.wave4_enabled_count(), 0);
        // LARP Sprint 1-3 fields absent from the legacy TOML take runtime defaults.
        assert!(!decoded.stacks_at_kill);
        assert!(!decoded.title_watchdog_off);
        assert!(!decoded.agility_system);
        assert!(decoded.byte_views);
        assert!(decoded.aftermath_dir.is_empty());
        assert!(decoded.aftermath_path.is_empty());
        assert!(decoded.leave_out.is_empty());
        assert!(!decoded.cvv);
        assert!(decoded.residency_tiers);
        assert_eq!(decoded.host_ram_floor_mb, DEFAULT_HOST_RAM_FLOOR_MB);
        assert!(decoded.kept_mips.is_empty());
        assert_eq!(decoded.texture_detail, 0);
        assert!(!decoded.audio_lock);
        assert!(decoded.fg_pace_made);
        assert!(decoded.keep_drawn_pipelines);
        assert!(!decoded.quad_variant_wait);
        assert!(!decoded.quad_prewarm);
        assert!(decoded.preload_threads.is_empty());
        assert_eq!(decoded.pipeline_hold_priority, PipelineHoldPriority::Below);
        assert_eq!(decoded.warm_manifest, WarmManifestMode::On);
        // Overlap round 2 fields absent from the legacy TOML take runtime defaults.
        assert!(decoded.state_pool);
        assert!(!decoded.skip_untouched_lists);
        assert!(decoded.opt_view_mirror);
        assert_eq!(decoded.descriptor_stripes, 0);
        assert!(decoded.opt_release_held);
        assert_eq!(decoded.wait_spin_us, 0);
        assert!(!decoded.loop_report);
        assert_eq!(decoded.nvidia_shadow_replace, NvidiaShadowReplace::Auto);
        // Wave 3 (Map/Flight/Prompts/HDR/HUD/DualSense/HWRT) fields absent from
        // the legacy TOML take strict opt-in defaults.
        assert_eq!(decoded.map_mouse, MapMouseMode::Off);
        assert!(!decoded.map_wheel_invert);
        assert!(!decoded.flight_mouse);
        assert_eq!(decoded.prompts_mode, PromptsMode::Off);
        assert!(!decoded.hdr);
        assert_eq!(decoded.hdr_max_nits, 0);
        assert_eq!(decoded.hdr_paper_white, 0);
        assert_eq!(decoded.hud_placement, HudPlacement::Default);
        assert_eq!(decoded.hud_scale, 0);
        assert_eq!(decoded.ds_triggers, DsTriggersMode::Off);
        assert_eq!(decoded.ds_trigger_strength, DsTriggerStrength::Default);
        assert_eq!(decoded.ds_lightbar, DsLightbarMode::Default);
        assert_eq!(decoded.ds_player_leds, DsPlayerLedsMode::Off);
        assert_eq!(decoded.ds_haptics, DsHapticsMode::Off);
        assert_eq!(decoded.ds_touchpad, DsTouchpadMode::Off);
        assert!(!decoded.hw_rt);
        // VODKA Wave C fields absent from legacy TOML take safe runtime defaults.
        assert!(!decoded.dlss_rr);
        assert_eq!(decoded.dlss_rr_preset, DlssRrPreset::Default);
        assert!(decoded.dlss_keep_sr);
        assert_eq!(decoded.sharpen_pct, 0);
        assert_eq!(decoded.sharpen_mode, SharpenMode::Rcas);
        assert_eq!(decoded.mip_bias, MipBiasMode::Off);
        assert_eq!(decoded.reflex, ReflexMode::Off);
        assert!(!decoded.vsync);
        assert!(!decoded.ultrawide);
        assert!(!decoded.weather_fix);
        assert!(decoded.depth_of_field);
        assert!(decoded.vignette);
        assert!(decoded.aim_vignette);
        assert!(decoded.dark_edges);
        assert!(decoded.heat_haze);
        assert!(decoded.motion_blur);
        assert_eq!(decoded.motion_blur_scale_pct, 100);
        assert_eq!(decoded.draw_scale_pct, 100);
        assert_eq!(decoded.crowd_density_pct, 100);
        assert_eq!(decoded.traffic_density_pct, 100);
        assert_eq!(decoded.live_frame_rate, 0);
        assert!(decoded.game_language.is_empty());
        assert!(decoded.audio_async);
        assert_eq!(decoded.audio_buffer_ms, DEFAULT_AUDIO_BUFFER_MS);
        assert!(decoded.denormals_ftz);
        assert!(decoded.inflate_cache_mb.is_empty());
        assert_eq!(decoded.dstorage_cache_gb, 0);
        assert!(decoded.mesh_exact);
        assert!(decoded.cull_first);
        assert!(decoded.driver_cache_trim);
        assert_eq!(decoded.hitch_ms, DEFAULT_HITCH_MS);
        assert_eq!(decoded.stall_s, DEFAULT_STALL_S);
        assert!(!decoded.skip_nvprofile_prompt);
        assert!(decoded.mouse_raw_thread);
        assert!(!decoded.keep_turn_limit);
        assert!(!decoded.native_actions);
        assert!(!decoded.menu_mouse);
        assert!(!decoded.hide_pad_cursor);
        assert_eq!(decoded.perf_overlay, PerfOverlayMode::Off);
        assert_eq!(decoded.overlay_theme, OverlayTheme::Ember);
        assert_eq!(decoded.pipeline_banner, PipelineBannerMode::On);

        // Empty TOML also deserializes cleanly with `all_mips == false` (16 GB VRAM safety).
        let empty: LauncherConfig = toml::from_str("").unwrap();
        assert!(!empty.all_mips);
        assert_eq!(empty.map_mouse, MapMouseMode::Off);
        assert!(!empty.hdr);
        assert!(!empty.hw_rt);
    }

    #[test]
    fn wave4_and_wave5a_gui_switches_emit_expected_env() {
        // Default config does NOT force Wave 5A rollbacks or Wave 4 opt-ins.
        let def = LauncherConfig::default();
        let def_env = def.build_env_for_threads(Path::new("."), 16);
        assert!(!def_env.contains_key("VICTORY_HOST_FLOAT"));
        assert!(!def_env.contains_key("VICTORY_LDS_LOCKSTEP"));
        assert!(!def_env.contains_key("VICTORY_MESH_ONE_DIM"));
        assert!(!def_env.contains_key("VICTORY_FIT_BARS"));
        assert!(!def_env.contains_key("VICTORY_RAW_KEYS"));
        for k in [
            "VICTORY_LAND_CAPTURE",
            "VICTORY_PRESENT_ASIDE",
            "VICTORY_GPU_DETILE",
            "VICTORY_POOLED_BUFFERS",
            "VICTORY_TEXTURE_PARTIAL",
            "VICTORY_TABLE_DEDUPE",
            "VICTORY_QUERIES",
            "VICTORY_VIEW_REPOINT",
            "VICTORY_WINDOWS_TILED",
            "VICTORY_LAZY_TWINS",
        ] {
            assert!(!def_env.contains_key(k), "{k} must stay off by default");
        }
        // LARP Sprint 1-3 switches: defaults mirror the runtime, so nothing is emitted.
        for k in [
            "VICTORY_STACKS_AT_KILL",
            "VICTORY_TITLE_WATCHDOG",
            "VICTORY_AGILITY",
            "VICTORY_BYTE_VIEWS",
            "VICTORY_AFTERMATH",
            "VICTORY_AFTERMATH_PATH",
            "VICTORY_LEAVE_OUT",
            "VICTORY_CVV",
            "VICTORY_RESIDENCY_TIERS",
            "VICTORY_HOST_RAM_FLOOR_MB",
            "VICTORY_KEPT_MIPS_MB",
            "VICTORY_TEXTURE_DETAIL",
            "VICTORY_AUDIO_LOCK",
            "VICTORY_FG_PACE_MADE",
            "VICTORY_KEEP_DRAWN_PIPELINES",
            "VICTORY_QUAD_VARIANT_WAIT",
            "VICTORY_QUAD_PREWARM",
            "VICTORY_PRELOAD_THREADS",
            "VICTORY_PIPELINE_HOLD_PRIORITY",
            "VICTORY_WARM_MANIFEST",
            "VICTORY_STATE_POOL",
            "VICTORY_SKIP_UNTOUCHED_LISTS",
            "VICTORY_OPT_VIEW_MIRROR",
            "VICTORY_DESCRIPTOR_STRIPES",
            "VICTORY_OPT_RELEASE_HELD",
            "VICTORY_WAIT_SPIN_US",
            "VICTORY_LOOP_REPORT",
            "VICTORY_NVIDIA_SHADOW_REPLACE",
        ] {
            assert!(!def_env.contains_key(k), "{k} must stay unset by default");
        }

        // Flipping every Wave 1-5A GUI toggle emits the exact runtime switches.
        let custom = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            full_rt: false,
            bvh_stub: false,
            fit_bars: false,
            raw_keys: false,
            placed_wait: PlacedWaitMode::Off,
            residency_priority: ResidencyPriorityMode::Off,
            host_float: false,
            lds_lockstep: false,
            mesh_one_dim: false,
            land_capture: true,
            present_aside: true,
            gpu_detile: true,
            pooled_buffers: true,
            texture_partial: true,
            table_dedupe: true,
            occlusion_queries: true,
            view_repoint: true,
            windows_tiled: true,
            lazy_twins: true,
            ..LauncherConfig::default()
        };
        let env = custom.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env.get("VICTORY_BVH_STUB").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_FIT_BARS").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_RAW_KEYS").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_PLACED_WAIT").map(String::as_str), Some("off"));
        assert_eq!(env.get("VICTORY_RESIDENCY_PRIORITY").map(String::as_str), Some("0"));
        assert!(!env.contains_key("VICTORY_RESIDENCY_PRIORITY_MIN_GB"));
        assert_eq!(env.get("VICTORY_HOST_FLOAT").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_LDS_LOCKSTEP").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_MESH_ONE_DIM").map(String::as_str), Some("0"));
        for k in [
            "VICTORY_LAND_CAPTURE",
            "VICTORY_PRESENT_ASIDE",
            "VICTORY_GPU_DETILE",
            "VICTORY_POOLED_BUFFERS",
            "VICTORY_TEXTURE_PARTIAL",
            "VICTORY_TABLE_DEDUPE",
            "VICTORY_QUERIES",
            "VICTORY_VIEW_REPOINT",
            "VICTORY_WINDOWS_TILED",
            "VICTORY_LAZY_TWINS",
        ] {
            assert_eq!(env.get(k).map(String::as_str), Some("1"), "{k} must be enabled");
        }
    }

    #[test]
    fn larp_sprint4_gui_switches_emit_expected_env() {
        // Flipping every LARP GUI control emits the exact runtime switches.
        let custom = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            stacks_at_kill: true,
            title_watchdog_off: true,
            agility_system: true,
            byte_views: false,
            aftermath_dir: r"D:\dumps\aftermath".into(),
            aftermath_path: r"C:\sdk\aftermath".into(),
            leave_out: "0123456789abcdef, fedcba9876543210".into(),
            cvv: true,
            residency_tiers: false,
            host_ram_floor_mb: 0,
            kept_mips: "off".into(),
            texture_detail: 2,
            audio_lock: true,
            fg_pace_made: false,
            keep_drawn_pipelines: false,
            quad_variant_wait: true,
            quad_prewarm: true,
            preload_threads: "high".into(),
            pipeline_hold_priority: PipelineHoldPriority::Normal,
            warm_manifest: WarmManifestMode::Off,
            ..LauncherConfig::default()
        };
        let env = custom.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env.get("VICTORY_STACKS_AT_KILL").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_TITLE_WATCHDOG").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_AGILITY").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_BYTE_VIEWS").map(String::as_str), Some("0"));
        assert_eq!(
            env.get("VICTORY_AFTERMATH").map(String::as_str),
            Some(r"D:\dumps\aftermath")
        );
        assert_eq!(
            env.get("VICTORY_AFTERMATH_PATH").map(String::as_str),
            Some(r"C:\sdk\aftermath")
        );
        assert_eq!(
            env.get("VICTORY_LEAVE_OUT").map(String::as_str),
            Some("0123456789abcdef, fedcba9876543210")
        );
        assert_eq!(env.get("VICTORY_CVV").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_RESIDENCY_TIERS").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_HOST_RAM_FLOOR_MB").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_KEPT_MIPS_MB").map(String::as_str), Some("off"));
        assert_eq!(env.get("VICTORY_TEXTURE_DETAIL").map(String::as_str), Some("2"));
        assert_eq!(env.get("VICTORY_AUDIO_LOCK").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_FG_PACE_MADE").map(String::as_str), Some("0"));
        assert_eq!(
            env.get("VICTORY_KEEP_DRAWN_PIPELINES").map(String::as_str),
            Some("0")
        );
        assert_eq!(env.get("VICTORY_QUAD_VARIANT_WAIT").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_QUAD_PREWARM").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_PRELOAD_THREADS").map(String::as_str), Some("high"));
        assert_eq!(
            env.get("VICTORY_PIPELINE_HOLD_PRIORITY").map(String::as_str),
            Some("normal")
        );
        assert_eq!(env.get("VICTORY_WARM_MANIFEST").map(String::as_str), Some("0"));

        // Numeric variants: RAM floor override, kept-mip ceiling, detail level 1,
        // explicit worker count, and manifest verify mode.
        let numeric = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            host_ram_floor_mb: 1024,
            kept_mips: "256".into(),
            texture_detail: 1,
            preload_threads: "8".into(),
            warm_manifest: WarmManifestMode::Verify,
            ..LauncherConfig::default()
        };
        let num_env = numeric.build_env_for_threads(Path::new("."), 16);
        assert_eq!(
            num_env.get("VICTORY_HOST_RAM_FLOOR_MB").map(String::as_str),
            Some("1024")
        );
        assert_eq!(num_env.get("VICTORY_KEPT_MIPS_MB").map(String::as_str), Some("256"));
        assert_eq!(num_env.get("VICTORY_TEXTURE_DETAIL").map(String::as_str), Some("1"));
        assert_eq!(num_env.get("VICTORY_PRELOAD_THREADS").map(String::as_str), Some("8"));
        assert_eq!(
            num_env.get("VICTORY_WARM_MANIFEST").map(String::as_str),
            Some("verify")
        );
        assert!(!num_env.contains_key("VICTORY_PIPELINE_HOLD_PRIORITY"));

        // `kept_mips=0` disables the cache; whitespace-only fields stay unset.
        let zero = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            kept_mips: "0".into(),
            aftermath_dir: "   ".into(),
            leave_out: "  ".into(),
            preload_threads: " ".into(),
            ..LauncherConfig::default()
        };
        let zero_env = zero.build_env_for_threads(Path::new("."), 16);
        assert_eq!(zero_env.get("VICTORY_KEPT_MIPS_MB").map(String::as_str), Some("0"));
        assert!(!zero_env.contains_key("VICTORY_AFTERMATH"));
        assert!(!zero_env.contains_key("VICTORY_LEAVE_OUT"));
        assert!(!zero_env.contains_key("VICTORY_PRELOAD_THREADS"));

        // User `extra_env` still overrides every LARP switch.
        let overridden = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            cvv: true,
            warm_manifest: WarmManifestMode::Off,
            extra_env: "VICTORY_CVV=0; VICTORY_WARM_MANIFEST=verify; VICTORY_KEPT_MIPS_MB=512".into(),
            ..LauncherConfig::default()
        };
        let ov_env = overridden.build_env_for_threads(Path::new("."), 16);
        assert_eq!(ov_env.get("VICTORY_CVV").map(String::as_str), Some("0"));
        assert_eq!(
            ov_env.get("VICTORY_WARM_MANIFEST").map(String::as_str),
            Some("verify")
        );
        assert_eq!(ov_env.get("VICTORY_KEPT_MIPS_MB").map(String::as_str), Some("512"));
    }

    #[test]
    fn overlap_round2_gui_switches_emit_expected_env() {
        // Defaults mirror the runtime: none of the round-2 variables is emitted.
        let def = LauncherConfig::default();
        assert!(def.state_pool);
        assert!(!def.skip_untouched_lists);
        assert!(def.opt_view_mirror);
        assert_eq!(def.descriptor_stripes, 0);
        assert!(def.opt_release_held);
        assert_eq!(def.wait_spin_us, 0);
        assert!(!def.loop_report);
        assert_eq!(def.nvidia_shadow_replace, NvidiaShadowReplace::Auto);
        let def_env = def.build_env_for_threads(Path::new("."), 16);
        for k in [
            "VICTORY_STATE_POOL",
            "VICTORY_SKIP_UNTOUCHED_LISTS",
            "VICTORY_OPT_VIEW_MIRROR",
            "VICTORY_DESCRIPTOR_STRIPES",
            "VICTORY_OPT_RELEASE_HELD",
            "VICTORY_WAIT_SPIN_US",
            "VICTORY_LOOP_REPORT",
            "VICTORY_NVIDIA_SHADOW_REPLACE",
        ] {
            assert!(!def_env.contains_key(k), "{k} must stay unset by default");
        }

        // Rolling back the on-by-default valves and enabling the opt-ins emits
        // the exact runtime switches.
        let custom = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            state_pool: false,
            skip_untouched_lists: true,
            opt_view_mirror: false,
            descriptor_stripes: 2,
            opt_release_held: false,
            wait_spin_us: 120,
            loop_report: true,
            nvidia_shadow_replace: NvidiaShadowReplace::O3,
            ..LauncherConfig::default()
        };
        let env = custom.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env.get("VICTORY_STATE_POOL").map(String::as_str), Some("0"));
        assert_eq!(
            env.get("VICTORY_SKIP_UNTOUCHED_LISTS").map(String::as_str),
            Some("1")
        );
        assert_eq!(env.get("VICTORY_OPT_VIEW_MIRROR").map(String::as_str), Some("0"));
        assert_eq!(
            env.get("VICTORY_DESCRIPTOR_STRIPES").map(String::as_str),
            Some("2")
        );
        assert_eq!(
            env.get("VICTORY_OPT_RELEASE_HELD").map(String::as_str),
            Some("0")
        );
        assert_eq!(env.get("VICTORY_WAIT_SPIN_US").map(String::as_str), Some("120"));
        assert_eq!(env.get("VICTORY_LOOP_REPORT").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("VICTORY_NVIDIA_SHADOW_REPLACE").map(String::as_str),
            Some("o3")
        );

        // Stripe mode 1, spin-window clamp to the runtime maximum, and the
        // remaining shadow policies (`od`, `0`).
        let variants = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            descriptor_stripes: 1,
            wait_spin_us: 500,
            nvidia_shadow_replace: NvidiaShadowReplace::Od,
            ..LauncherConfig::default()
        };
        let var_env = variants.build_env_for_threads(Path::new("."), 16);
        assert_eq!(
            var_env.get("VICTORY_DESCRIPTOR_STRIPES").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            var_env.get("VICTORY_WAIT_SPIN_US").map(String::as_str),
            Some("200")
        );
        assert_eq!(
            var_env.get("VICTORY_NVIDIA_SHADOW_REPLACE").map(String::as_str),
            Some("od")
        );
        let off = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            nvidia_shadow_replace: NvidiaShadowReplace::Off,
            ..LauncherConfig::default()
        };
        let off_env = off.build_env_for_threads(Path::new("."), 16);
        assert_eq!(
            off_env.get("VICTORY_NVIDIA_SHADOW_REPLACE").map(String::as_str),
            Some("0")
        );

        // User `extra_env` still overrides every round-2 switch.
        let overridden = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            state_pool: false,
            wait_spin_us: 120,
            nvidia_shadow_replace: NvidiaShadowReplace::O3,
            extra_env: "VICTORY_STATE_POOL=1; VICTORY_WAIT_SPIN_US=0; VICTORY_NVIDIA_SHADOW_REPLACE=auto".into(),
            ..LauncherConfig::default()
        };
        let ov_env = overridden.build_env_for_threads(Path::new("."), 16);
        assert_eq!(ov_env.get("VICTORY_STATE_POOL").map(String::as_str), Some("1"));
        assert_eq!(ov_env.get("VICTORY_WAIT_SPIN_US").map(String::as_str), Some("0"));
        assert_eq!(
            ov_env.get("VICTORY_NVIDIA_SHADOW_REPLACE").map(String::as_str),
            Some("auto")
        );
    }

    #[test]
    fn cpu_thread_budget_scales_for_7800x3d_and_9950x() {
        // Low-core CPUs
        assert_eq!(cpu_thread_budget(4), (4, 4, 2));
        assert_eq!(cpu_thread_budget(8), (4, 4, 4));
        assert_eq!(cpu_thread_budget(12), (4, 4, 6));
        // Ryzen 7 7800X3D (8C/16T): under=4, land=4, thin=8
        assert_eq!(cpu_thread_budget(16), (4, 4, 8));
        // Ryzen 9 9950X (16C/32T) and 12C/24T: under=8, land=8, thin=8
        assert_eq!(cpu_thread_budget(24), (8, 8, 8));
        assert_eq!(cpu_thread_budget(32), (8, 8, 8));
    }

    #[test]
    fn env_assembly_for_7800x3d_4080_super_no_rt_and_full_rt() {
        // Target rig: Ryzen 7 7800X3D (16T) + RTX 4080 Super 16 GB + 64 GB DDR5, No-RT mega-pack
        let no_rt = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            streamline_dir: r"C:\sdk\sl".into(),
            resolution: ResolutionPreset::R1440p,
            dlss_mode: DlssMode::Quality,
            dlss_preset: DlssPreset::K,
            framegen: FrameGenMode::X2,
            full_rt: false,
            alias_view: true,
            unified_back: true,
            rt_skip_const_gi: true,
            narrow_uav_buf: NarrowUavBufMode::All,
            ..LauncherConfig::default()
        };
        let env16 = no_rt.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env16.get("VICTORY_UNDER_THREADS").map(String::as_str), Some("4"));
        assert_eq!(env16.get("VICTORY_LAND_THREADS").map(String::as_str), Some("4"));
        assert_eq!(env16.get("VICTORY_THIN_THREADS").map(String::as_str), Some("8"));
        assert_eq!(env16.get("VICTORY_RESIDENCY_PRIORITY_MIN_GB").map(String::as_str), Some("24"));
        assert_eq!(env16.get("VICTORY_PLACED_WAIT").map(String::as_str), Some("narrow"));
        assert_eq!(env16.get("VICTORY_ALIAS_VIEW").map(String::as_str), Some("1"));
        assert_eq!(env16.get("VICTORY_BVH_BUILDER").map(String::as_str), Some("0"));
        assert_eq!(env16.get("VICTORY_BVH_STUB").map(String::as_str), Some("1"));
        assert_eq!(
            env16.get("VICTORY_UNIFIED_BACK").map(String::as_str),
            Some("wc,coherent,cpu-only,unknown")
        );
        assert_eq!(env16.get("VICTORY_UNIFIED_ALIAS").map(String::as_str), Some("1"));
        assert_eq!(env16.get("VICTORY_WC_PIECES").map(String::as_str), Some("2"));
        assert_eq!(env16.get("VICTORY_RT_SKIP_CONST_GI").map(String::as_str), Some("1"));
        assert_eq!(env16.get("VICTORY_NARROW_UAV_BUF").map(String::as_str), Some("all"));
        assert_eq!(env16.get("VICTORY_DLSS").map(String::as_str), Some("1"));
        assert_eq!(env16.get("VICTORY_DLSS_MODE").map(String::as_str), Some("quality"));
        assert_eq!(env16.get("VICTORY_DLSS_PRESET").map(String::as_str), Some("k"));
        assert_eq!(env16.get("VICTORY_FRAMEGEN").map(String::as_str), Some("1"));
        assert_eq!(env16.get("VICTORY_FRAMEGEN_FRAMES").map(String::as_str), Some("2"));
        assert!(!env16.contains_key("VICTORY_FSR_FRAMEGEN"));

        // Same rig on 32T CPU (Ryzen 9 9950X) scales UNDER/LAND up to 8 while keeping THIN=8.
        let env32 = no_rt.build_env_for_threads(Path::new("."), 32);
        assert_eq!(env32.get("VICTORY_UNDER_THREADS").map(String::as_str), Some("8"));
        assert_eq!(env32.get("VICTORY_LAND_THREADS").map(String::as_str), Some("8"));
        assert_eq!(env32.get("VICTORY_THIN_THREADS").map(String::as_str), Some("8"));

        // Full RT disables No-RT-only shortcuts (BVH_STUB, UNIFIED_BACK, RT_SKIP_CONST_GI)
        // while keeping residency gate, placed wait, and alias view.
        let full_rt = LauncherConfig {
            full_rt: true,
            ..no_rt.clone()
        };
        let env_rt = full_rt.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env_rt.get("VICTORY_BVH_BUILDER").map(String::as_str), Some("1"));
        assert!(!env_rt.contains_key("VICTORY_BVH_STUB"));
        assert!(!env_rt.contains_key("VICTORY_UNIFIED_BACK"));
        assert!(!env_rt.contains_key("VICTORY_UNIFIED_ALIAS"));
        assert!(!env_rt.contains_key("VICTORY_WC_PIECES"));
        assert!(!env_rt.contains_key("VICTORY_RT_SKIP_CONST_GI"));
        assert_eq!(env_rt.get("VICTORY_ALIAS_VIEW").map(String::as_str), Some("1"));
        assert_eq!(env_rt.get("VICTORY_PLACED_WAIT").map(String::as_str), Some("narrow"));
        assert_eq!(env_rt.get("VICTORY_RESIDENCY_PRIORITY_MIN_GB").map(String::as_str), Some("24"));

        // User `extra_env` always overrides mega-pack defaults.
        let overridden = LauncherConfig {
            extra_env: "VICTORY_UNDER_THREADS=6; VICTORY_PLACED_WAIT=refuse; VICTORY_ALIAS_VIEW=0; VICTORY_RESIDENCY_PRIORITY_MIN_GB=16; VICTORY_BVH_STUB=0".into(),
            ..no_rt
        };
        let env_ov = overridden.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env_ov.get("VICTORY_UNDER_THREADS").map(String::as_str), Some("6"));
        assert_eq!(env_ov.get("VICTORY_PLACED_WAIT").map(String::as_str), Some("refuse"));
        assert_eq!(env_ov.get("VICTORY_ALIAS_VIEW").map(String::as_str), Some("0"));
        assert_eq!(env_ov.get("VICTORY_RESIDENCY_PRIORITY_MIN_GB").map(String::as_str), Some("16"));
        assert_eq!(env_ov.get("VICTORY_BVH_STUB").map(String::as_str), Some("0"));
    }

    #[test]
    fn env_assembly_supports_fsr_upscale_fsr3_fg_mfg_6x_and_wide_outputs() {
        // AMD / Intel rig: forced FSR 3.1/4 upscaling + FSR 3 FrameGen + 3440x1440 ultrawide.
        let amd = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            resolution: ResolutionPreset::R3440x1440,
            dlss_mode: DlssMode::Balanced,
            fsr_upscale: FsrUpscaleMode::On,
            framegen: FrameGenMode::Fsr3,
            ..LauncherConfig::default()
        };
        let amd_env = amd.build_env_for_threads(Path::new("."), 16);
        assert_eq!(amd_env.get("VICTORY_NATIVE_ULTRAWIDE").map(String::as_str), Some("1"));
        assert!(!amd_env.contains_key("VICTORY_NATIVE_1440P"));
        assert_eq!(amd_env.get("VICTORY_FSR_UPSCALE").map(String::as_str), Some("1"));
        assert_eq!(amd_env.get("VICTORY_DLSS_MODE").map(String::as_str), Some("balanced"));
        assert!(!amd_env.contains_key("VICTORY_DLSS"));
        assert_eq!(amd_env.get("VICTORY_FSR_FRAMEGEN").map(String::as_str), Some("1"));
        assert!(!amd_env.contains_key("VICTORY_FRAMEGEN"));
        assert!(!amd_env.contains_key("VICTORY_FRAMEGEN_FRAMES"));

        // Auto FSR fallback + DLSS Quality + 6x MFG + 16:10 1920x1200.
        let mfg6 = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            resolution: ResolutionPreset::R1920x1200,
            dlss_mode: DlssMode::Quality,
            fsr_upscale: FsrUpscaleMode::Auto,
            framegen: FrameGenMode::X6,
            ..LauncherConfig::default()
        };
        let mfg_env = mfg6.build_env_for_threads(Path::new("."), 32);
        assert_eq!(mfg_env.get("VICTORY_NATIVE_OUTPUT").map(String::as_str), Some("1920x1200"));
        assert_eq!(mfg_env.get("VICTORY_FSR_UPSCALE").map(String::as_str), Some("auto"));
        assert_eq!(mfg_env.get("VICTORY_DLSS").map(String::as_str), Some("1"));
        assert_eq!(mfg_env.get("VICTORY_DLSS_MODE").map(String::as_str), Some("quality"));
        assert_eq!(mfg_env.get("VICTORY_FRAMEGEN").map(String::as_str), Some("1"));
        assert_eq!(mfg_env.get("VICTORY_FRAMEGEN_FRAMES").map(String::as_str), Some("6"));
        assert!(!mfg_env.contains_key("VICTORY_FSR_FRAMEGEN"));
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
        assert_eq!(env.get("VICTORY_LEVELS_ON_DEMAND").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_RIPE_BLOCKS").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_TEXTURE_CATCHUP").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_TEXTURE_STAGE_MS").map(String::as_str), Some("16"));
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
        assert!(!def.all_mips);
        assert_eq!(def.upload_queue_mb, 0);
        assert!(def.skip_defrag_haze);
        let def_env = def.build_env(Path::new("."));
        assert_eq!(def_env.get("VICTORY_LEVELS_ON_DEMAND").map(String::as_str), Some("1"));
        assert!(!def_env.contains_key("VICTORY_RIPE_BLOCKS"));
        assert!(!def_env.contains_key("VICTORY_TEXTURE_CATCHUP"));
        assert!(!def_env.contains_key("VICTORY_TEXTURE_STAGE_MS"));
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

    #[test]
    fn convenience_round3_switches_emit_expected_env() {
        // The defaults emit nothing: the title behaves as before.
        let def = LauncherConfig::default().build_env(Path::new("."));
        for key in [
            "VICTORY_MOUSE_CAMERA",
            "VICTORY_FIRST_PERSON",
            "VICTORY_KEYBOARD_DRIVING",
            "VICTORY_VEHICLE_AUTO_CENTER",
            "VICTORY_LMB_MELEE",
            "VICTORY_ADS_SENS",
            "VICTORY_EXPOSURE",
            "VICTORY_NO_TEARING",
            "VICTORY_DARK_TITLE",
            "VICTORY_SKIP_INTRO",
            "VICTORY_SKIP_BINK",
            "VICTORY_NO_ADVISOR",
            "VICTORY_NO_MODS",
        ] {
            assert!(!def.contains_key(key), "{key} must not be emitted by default");
        }

        let cfg = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            mouse_camera: MouseCameraMode::Direct,
            first_person: true,
            keyboard_driving: true,
            vehicle_auto_center: VehicleAutoCenter::Off,
            lmb_melee: true,
            ads_sens: 2,
            exposure: 6,
            no_tearing: true,
            dark_title: DarkTitle::On,
            skip_intro: true,
            skip_bink: SkipBink::All,
            no_advisor: true,
            no_mods: true,
            ..LauncherConfig::default()
        };
        let env = cfg.build_env(Path::new("."));
        assert_eq!(env.get("VICTORY_MOUSE_CAMERA").map(String::as_str), Some("direct"));
        assert_eq!(env.get("VICTORY_FIRST_PERSON").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_KEYBOARD_DRIVING").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("VICTORY_VEHICLE_AUTO_CENTER").map(String::as_str),
            Some("off")
        );
        assert_eq!(env.get("VICTORY_LMB_MELEE").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_ADS_SENS").map(String::as_str), Some("0.5"));
        assert_eq!(env.get("VICTORY_EXPOSURE").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_NO_TEARING").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_DARK_TITLE").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_SKIP_INTRO").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_SKIP_BINK").map(String::as_str), Some("all"));
        assert_eq!(env.get("VICTORY_NO_ADVISOR").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_NO_MODS").map(String::as_str), Some("1"));

        // The preset indices are clamped to the tables (out of range = default).
        let odd = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            ads_sens: 99,
            exposure: 99,
            vehicle_auto_center: VehicleAutoCenter::Auto,
            dark_title: DarkTitle::Off,
            skip_bink: SkipBink::NotLooping,
            ..LauncherConfig::default()
        };
        let odd_env = odd.build_env(Path::new("."));
        assert!(!odd_env.contains_key("VICTORY_ADS_SENS"));
        assert!(!odd_env.contains_key("VICTORY_EXPOSURE"));
        assert_eq!(
            odd_env.get("VICTORY_VEHICLE_AUTO_CENTER").map(String::as_str),
            Some("auto")
        );
        assert_eq!(odd_env.get("VICTORY_DARK_TITLE").map(String::as_str), Some("0"));
        assert_eq!(odd_env.get("VICTORY_SKIP_BINK").map(String::as_str), Some("1"));
    }

    #[test]
    fn all_mips_defaults_false_for_16gb_vram_safety() {
        let def = LauncherConfig::default();
        assert!(!def.all_mips, "all_mips must default to false for 16 GB VRAM safety");
        let def_env = def.build_env_for_threads(Path::new("."), 16);
        assert_eq!(
            def_env.get("VICTORY_LEVELS_ON_DEMAND").map(String::as_str),
            Some("1")
        );
        assert!(!def_env.contains_key("VICTORY_RIPE_BLOCKS"));
        assert!(!def_env.contains_key("VICTORY_TEXTURE_CATCHUP"));
        assert!(!def_env.contains_key("VICTORY_TEXTURE_STAGE_MS"));

        let on = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            all_mips: true,
            ..LauncherConfig::default()
        };
        let on_env = on.build_env_for_threads(Path::new("."), 16);
        assert_eq!(
            on_env.get("VICTORY_LEVELS_ON_DEMAND").map(String::as_str),
            Some("0")
        );
        assert_eq!(on_env.get("VICTORY_RIPE_BLOCKS").map(String::as_str), Some("0"));
        assert_eq!(
            on_env.get("VICTORY_TEXTURE_CATCHUP").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            on_env.get("VICTORY_TEXTURE_STAGE_MS").map(String::as_str),
            Some("16")
        );
    }

    #[test]
    fn wave3_opt_in_features_default_to_no_emit_and_emit_exact_env() {
        // Strict opt-in: default LauncherConfig emits none of the new Wave 3 env vars.
        let def_env = LauncherConfig::default().build_env_for_threads(Path::new("."), 16);
        for key in [
            "VICTORY_MAP_MOUSE",
            "VICTORY_MAP_WHEEL_INVERT",
            "VICTORY_FLIGHT_MOUSE",
            "VICTORY_PROMPTS",
            "VICTORY_HDR",
            "VICTORY_HDR_MAX_NITS",
            "VICTORY_HDR_PAPER_WHITE",
            "VICTORY_HUD_PLACEMENT",
            "VICTORY_HUD_SCALE",
            "VICTORY_DS_TRIGGERS",
            "VICTORY_DS_TRIGGER_STRENGTH",
            "VICTORY_DS_LIGHTBAR",
            "VICTORY_DS_PLAYER_LEDS",
            "VICTORY_DS_HAPTICS",
            "VICTORY_DS_TOUCHPAD",
            "VICTORY_HW_RT",
        ] {
            assert!(
                !def_env.contains_key(key),
                "{key} must not be emitted by default"
            );
        }

        // Non-default selections emit the exact runtime values.
        let full = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            map_mouse: MapMouseMode::Full,
            map_wheel_invert: true,
            flight_mouse: true,
            prompts_mode: PromptsMode::Auto,
            hdr: true,
            hdr_max_nits: 1000,
            hdr_paper_white: 250,
            hud_placement: HudPlacement::Edges,
            hud_scale: 1, // "75%"
            ds_triggers: DsTriggersMode::Auto,
            ds_trigger_strength: DsTriggerStrength::Medium,
            ds_lightbar: DsLightbarMode::Dynamic,
            ds_player_leds: DsPlayerLedsMode::Auto,
            ds_haptics: DsHapticsMode::Auto,
            ds_touchpad: DsTouchpadMode::Map,
            hw_rt: true,
            ..LauncherConfig::default()
        };
        let env = full.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env.get("VICTORY_MAP_MOUSE").map(String::as_str), Some("full"));
        assert_eq!(
            env.get("VICTORY_MAP_WHEEL_INVERT").map(String::as_str),
            Some("1")
        );
        assert_eq!(env.get("VICTORY_FLIGHT_MOUSE").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_PROMPTS").map(String::as_str), Some("auto"));
        assert_eq!(env.get("VICTORY_HDR").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("VICTORY_HDR_MAX_NITS").map(String::as_str),
            Some("1000")
        );
        assert_eq!(
            env.get("VICTORY_HDR_PAPER_WHITE").map(String::as_str),
            Some("250")
        );
        assert_eq!(
            env.get("VICTORY_HUD_PLACEMENT").map(String::as_str),
            Some("edges")
        );
        assert_eq!(env.get("VICTORY_HUD_SCALE").map(String::as_str), Some("75%"));
        assert_eq!(
            env.get("VICTORY_DS_TRIGGERS").map(String::as_str),
            Some("auto")
        );
        assert_eq!(
            env.get("VICTORY_DS_TRIGGER_STRENGTH").map(String::as_str),
            Some("medium")
        );
        assert_eq!(
            env.get("VICTORY_DS_LIGHTBAR").map(String::as_str),
            Some("dynamic")
        );
        assert_eq!(
            env.get("VICTORY_DS_PLAYER_LEDS").map(String::as_str),
            Some("auto")
        );
        assert_eq!(env.get("VICTORY_DS_HAPTICS").map(String::as_str), Some("auto"));
        assert_eq!(env.get("VICTORY_DS_TOUCHPAD").map(String::as_str), Some("map"));
        assert_eq!(env.get("VICTORY_HW_RT").map(String::as_str), Some("1"));

        // Verify remaining enum variants, clamping, and out-of-range hud_scale handling.
        let alt = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            map_mouse: MapMouseMode::Wheel,
            prompts_mode: PromptsMode::PlayStation,
            hdr_max_nits: 50,      // clamped to 200
            hdr_paper_white: 9999, // clamped to 500
            hud_scale: 99,         // out of range -> no emit
            ds_triggers: DsTriggersMode::On,
            ds_trigger_strength: DsTriggerStrength::Weak,
            ds_lightbar: DsLightbarMode::Amber,
            ds_player_leds: DsPlayerLedsMode::P4,
            ds_haptics: DsHapticsMode::On,
            ds_touchpad: DsTouchpadMode::Split,
            ..LauncherConfig::default()
        };
        let alt_env = alt.build_env_for_threads(Path::new("."), 16);
        assert_eq!(alt_env.get("VICTORY_MAP_MOUSE").map(String::as_str), Some("wheel"));
        assert_eq!(
            alt_env.get("VICTORY_PROMPTS").map(String::as_str),
            Some("playstation")
        );
        assert_eq!(
            alt_env.get("VICTORY_HDR_MAX_NITS").map(String::as_str),
            Some("200")
        );
        assert_eq!(
            alt_env.get("VICTORY_HDR_PAPER_WHITE").map(String::as_str),
            Some("500")
        );
        assert!(!alt_env.contains_key("VICTORY_HUD_SCALE"));
        assert_eq!(
            alt_env.get("VICTORY_DS_TRIGGERS").map(String::as_str),
            Some("on")
        );
        assert_eq!(
            alt_env.get("VICTORY_DS_TRIGGER_STRENGTH").map(String::as_str),
            Some("weak")
        );
        assert_eq!(
            alt_env.get("VICTORY_DS_LIGHTBAR").map(String::as_str),
            Some("amber")
        );
        assert_eq!(
            alt_env.get("VICTORY_DS_PLAYER_LEDS").map(String::as_str),
            Some("p4")
        );
        assert_eq!(alt_env.get("VICTORY_DS_HAPTICS").map(String::as_str), Some("on"));
        assert_eq!(
            alt_env.get("VICTORY_DS_TOUCHPAD").map(String::as_str),
            Some("split")
        );

        // Exhaustive check for every remaining enum variant env value and index round-trip.
        for (i, &v) in MapMouseMode::ALL.iter().enumerate() {
            assert_eq!(v.index(), i);
            assert_eq!(MapMouseMode::from_index(i), v);
            assert!(!v.label().is_empty());
        }
        for (i, &v) in PromptsMode::ALL.iter().enumerate() {
            assert_eq!(v.index(), i);
            assert_eq!(PromptsMode::from_index(i), v);
            assert!(!v.label().is_empty());
        }
        for (i, &v) in HudPlacement::ALL.iter().enumerate() {
            assert_eq!(v.index(), i);
            assert_eq!(HudPlacement::from_index(i), v);
            assert!(!v.label().is_empty());
        }
        for (i, &v) in DsTriggersMode::ALL.iter().enumerate() {
            assert_eq!(v.index(), i);
            assert_eq!(DsTriggersMode::from_index(i), v);
            assert!(!v.label().is_empty());
        }
        for (i, &v) in DsTriggerStrength::ALL.iter().enumerate() {
            assert_eq!(v.index(), i);
            assert_eq!(DsTriggerStrength::from_index(i), v);
            assert!(!v.label().is_empty());
        }
        for (i, &v) in DsLightbarMode::ALL.iter().enumerate() {
            assert_eq!(v.index(), i);
            assert_eq!(DsLightbarMode::from_index(i), v);
            assert!(!v.label().is_empty());
        }
        for (i, &v) in DsPlayerLedsMode::ALL.iter().enumerate() {
            assert_eq!(v.index(), i);
            assert_eq!(DsPlayerLedsMode::from_index(i), v);
            assert!(!v.label().is_empty());
        }
        for (i, &v) in DsHapticsMode::ALL.iter().enumerate() {
            assert_eq!(v.index(), i);
            assert_eq!(DsHapticsMode::from_index(i), v);
            assert!(!v.label().is_empty());
        }
        for (i, &v) in DsTouchpadMode::ALL.iter().enumerate() {
            assert_eq!(v.index(), i);
            assert_eq!(DsTouchpadMode::from_index(i), v);
            assert!(!v.label().is_empty());
        }
        assert_eq!(HDR_MAX_NITS_PRESETS[0].0, 0);
        assert_eq!(HDR_PAPER_WHITE_PRESETS[0].0, 0);
        assert_eq!(HUD_SCALE_PRESETS[0].0, "");
        assert_eq!(PromptsMode::Keys.env_value(), Some("keys"));
        assert_eq!(PromptsMode::Xbox.env_value(), Some("xbox"));
        assert_eq!(DsTriggerStrength::Off.env_value(), Some("off"));
        assert_eq!(DsLightbarMode::Off.env_value(), Some("off"));
        assert_eq!(DsLightbarMode::Blue.env_value(), Some("blue"));
        assert_eq!(DsLightbarMode::Red.env_value(), Some("red"));
        assert_eq!(DsLightbarMode::Magenta.env_value(), Some("magenta"));
        assert_eq!(DsLightbarMode::White.env_value(), Some("white"));
        assert_eq!(DsPlayerLedsMode::P1.env_value(), Some("p1"));
        assert_eq!(DsPlayerLedsMode::P2.env_value(), Some("p2"));
        assert_eq!(DsPlayerLedsMode::P3.env_value(), Some("p3"));
        assert_eq!(DsTouchpadMode::On.env_value(), Some("on"));

        // `extra_env` overrides Wave 3 controls.
        let ov = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            hdr: true,
            hw_rt: true,
            prompts_mode: PromptsMode::Keys,
            extra_env: "VICTORY_HDR=0; VICTORY_HW_RT=0; VICTORY_PROMPTS=xbox".into(),
            ..LauncherConfig::default()
        };
        let ov_env = ov.build_env_for_threads(Path::new("."), 16);
        assert_eq!(ov_env.get("VICTORY_HDR").map(String::as_str), Some("0"));
        assert_eq!(ov_env.get("VICTORY_HW_RT").map(String::as_str), Some("0"));
        assert_eq!(ov_env.get("VICTORY_PROMPTS").map(String::as_str), Some("xbox"));
    }

    #[test]
    fn hags_mode_interpretation_treats_missing_as_unknown() {
        assert_eq!(interpret_hags_mode(Some(2)), Some(true));
        assert_eq!(interpret_hags_mode(Some(1)), Some(false));
        assert_eq!(interpret_hags_mode(None), None);
        assert_eq!(interpret_hags_mode(Some(0)), None);
        assert_eq!(interpret_hags_mode(Some(3)), None);
    }

    #[test]
    fn vodka_wave_c_gui_switches_preserve_defaults_and_emit_expected_env() {
        // Default config emits NONE of the new VODKA switches (0% cache invalidation).
        let def = LauncherConfig::default();
        let def_env = def.build_env_for_threads(Path::new("."), 16);
        for key in [
            "VICTORY_DLSS_RR",
            "VICTORY_RR_PRESET",
            "VICTORY_DLSS_KEEP_SR",
            "VICTORY_SHARPEN",
            "VICTORY_SHARPEN_MODE",
            "VICTORY_MIP_BIAS",
            "VICTORY_REFLEX",
            "VICTORY_VSYNC",
            "VICTORY_ULTRAWIDE",
            "VICTORY_WEATHER_FIX",
            "VICTORY_DEPTH_OF_FIELD",
            "VICTORY_VIGNETTE",
            "VICTORY_AIM_VIGNETTE",
            "VICTORY_DARK_EDGES",
            "VICTORY_HEAT_HAZE",
            "VICTORY_MOTION_BLUR",
            "VICTORY_MOTION_BLUR_SCALE",
            "VICTORY_DRAW_SCALE",
            "VICTORY_CROWD_DENSITY",
            "VICTORY_TRAFFIC_DENSITY",
            "VICTORY_FRAME_RATE",
            "VICTORY_GAME_LANGUAGE",
            "VICTORY_AUDIO_ASYNC",
            "VICTORY_AUDIO_BUFFER_MS",
            "VICTORY_DENORMALS",
            "VICTORY_INFLATE_CACHE_MB",
            "VICTORY_DSTORAGE_CACHE_GB",
            "VICTORY_MESH_EXACT",
            "VICTORY_CULL_FIRST",
            "VICTORY_DRIVER_CACHE_TRIM",
            "VICTORY_HITCH_MS",
            "VICTORY_STALL_S",
            "VICTORY_MOUSE_RAW_THREAD",
            "VICTORY_TURN_LIMIT",
            "VICTORY_NATIVE_ACTIONS",
            "VICTORY_MENU_MOUSE",
            "VICTORY_HIDE_PAD_CURSOR",
            "VICTORY_PERF_OVERLAY",
            "VICTORY_OVERLAY_THEME",
            "VICTORY_PIPELINE_BANNER",
        ] {
            assert!(
                !def_env.contains_key(key),
                "{key} must stay unset at default config"
            );
        }

        // Flipping every new control emits the exact runtime key & value.
        let full = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            dlss_mode: DlssMode::UltraQuality,
            dlss_rr: true,
            dlss_rr_preset: DlssRrPreset::E,
            dlss_keep_sr: false,
            sharpen_pct: 60,
            sharpen_mode: SharpenMode::Cas,
            mip_bias: MipBiasMode::Auto,
            reflex: ReflexMode::Boost,
            vsync: true,
            ultrawide: true,
            weather_fix: true,
            depth_of_field: false,
            vignette: false,
            aim_vignette: false,
            dark_edges: false,
            heat_haze: false,
            motion_blur: false,
            motion_blur_scale_pct: 50,
            draw_scale_pct: 75,
            crowd_density_pct: 50,
            traffic_density_pct: 125,
            live_frame_rate: 40,
            game_language: "ru-RU".into(),
            audio_async: false,
            audio_buffer_ms: 120,
            denormals_ftz: false,
            inflate_cache_mb: "512".into(),
            dstorage_cache_gb: 16,
            mesh_exact: false,
            cull_first: false,
            driver_cache_trim: false,
            hitch_ms: 0,
            stall_s: 0,
            mouse_raw_thread: false,
            keep_turn_limit: true,
            native_actions: true,
            menu_mouse: true,
            hide_pad_cursor: true,
            perf_overlay: PerfOverlayMode::Simple,
            overlay_theme: OverlayTheme::Ink,
            pipeline_banner: PipelineBannerMode::Off,
            ..LauncherConfig::default()
        };
        let env = full.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env.get("VICTORY_DLSS_MODE").map(String::as_str), Some("ultraquality"));
        assert_eq!(env.get("VICTORY_DLSS_RR").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_RR_PRESET").map(String::as_str), Some("e"));
        assert_eq!(env.get("VICTORY_DLSS_KEEP_SR").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_SHARPEN").map(String::as_str), Some("0.6"));
        assert_eq!(env.get("VICTORY_SHARPEN_MODE").map(String::as_str), Some("cas"));
        assert_eq!(env.get("VICTORY_MIP_BIAS").map(String::as_str), Some("auto"));
        assert_eq!(env.get("VICTORY_REFLEX").map(String::as_str), Some("boost"));
        assert_eq!(env.get("VICTORY_VSYNC").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_ULTRAWIDE").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_WEATHER_FIX").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_DEPTH_OF_FIELD").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_VIGNETTE").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_AIM_VIGNETTE").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_DARK_EDGES").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_HEAT_HAZE").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_MOTION_BLUR").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_MOTION_BLUR_SCALE").map(String::as_str), Some("0.5"));
        assert_eq!(env.get("VICTORY_DRAW_SCALE").map(String::as_str), Some("75%"));
        assert_eq!(env.get("VICTORY_CROWD_DENSITY").map(String::as_str), Some("50%"));
        assert_eq!(env.get("VICTORY_TRAFFIC_DENSITY").map(String::as_str), Some("125%"));
        assert_eq!(env.get("VICTORY_FRAME_RATE").map(String::as_str), Some("40"));
        // Live FPS cap suppresses static `VICTORY_FRAME_INTERVAL_MS`.
        assert!(!env.contains_key("VICTORY_FRAME_INTERVAL_MS"));
        assert_eq!(env.get("VICTORY_GAME_LANGUAGE").map(String::as_str), Some("ru-RU"));
        assert_eq!(env.get("VICTORY_AUDIO_ASYNC").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_AUDIO_BUFFER_MS").map(String::as_str), Some("120"));
        assert_eq!(env.get("VICTORY_DENORMALS").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_INFLATE_CACHE_MB").map(String::as_str), Some("512"));
        assert_eq!(env.get("VICTORY_DSTORAGE_CACHE_GB").map(String::as_str), Some("16"));
        assert_eq!(env.get("VICTORY_MESH_EXACT").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_CULL_FIRST").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_DRIVER_CACHE_TRIM").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_HITCH_MS").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_STALL_S").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_MOUSE_RAW_THREAD").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_TURN_LIMIT").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_NATIVE_ACTIONS").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_MENU_MOUSE").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_HIDE_PAD_CURSOR").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_PERF_OVERLAY").map(String::as_str), Some("simple"));
        assert_eq!(env.get("VICTORY_OVERLAY_THEME").map(String::as_str), Some("ink"));
        assert_eq!(env.get("VICTORY_PIPELINE_BANNER").map(String::as_str), Some("off"));
    }

    #[test]
    fn wave4_launcher_fields_default_to_no_emit_and_emit_exact_env() {
        let def = LauncherConfig::default();
        let def_env = def.build_env_for_threads(Path::new("."), 16);
        for key in [
            "VICTORY_FILM_GRAIN",
            "VICTORY_LENS_FLARES",
            "VICTORY_FOV_3P_FOOT",
            "VICTORY_FOV_3P_VEHICLE",
            "VICTORY_FOV_1P_FOOT",
            "VICTORY_FOV_1P_VEHICLE",
            "VICTORY_PANEL_SCALE",
            "VICTORY_SMOOTH_STEERING",
            "VICTORY_EVEN_PACING",
            "VICTORY_COMMITTED_RT_PLACED",
            "VICTORY_OPT_RECORD_PRIORITY",
            "VICTORY_PARACHUTE_GUARD",
            "VICTORY_CRASH_DUMP",
        ] {
            assert!(
                !def_env.contains_key(key),
                "{key} must stay unset at default config"
            );
        }

        let cfg = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            film_grain: false,
            lens_flares: false,
            fov_third_on_foot: 100,
            fov_third_vehicle: 110,
            fov_first_on_foot: 95,
            fov_first_vehicle: 85,
            panel_scale: 125,
            smooth_steering_ms: 120,
            even_pacing: true,
            committed_rt_placed: true,
            record_priority: RecordPriorityMode::Ab,
            parachute_guard: true,
            crash_dump: CrashDumpMode::Off,
            prompts_mode: PromptsMode::Nintendo,
            safe_mode: true,
            ..LauncherConfig::default()
        };
        let env = cfg.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env.get("VICTORY_FILM_GRAIN").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_LENS_FLARES").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_FOV_3P_FOOT").map(String::as_str), Some("100"));
        assert_eq!(env.get("VICTORY_FOV_3P_VEHICLE").map(String::as_str), Some("110"));
        assert_eq!(env.get("VICTORY_FOV_1P_FOOT").map(String::as_str), Some("95"));
        assert_eq!(env.get("VICTORY_FOV_1P_VEHICLE").map(String::as_str), Some("85"));
        assert_eq!(env.get("VICTORY_PANEL_SCALE").map(String::as_str), Some("125"));
        assert_eq!(env.get("VICTORY_SMOOTH_STEERING").map(String::as_str), Some("120"));
        assert_eq!(env.get("VICTORY_EVEN_PACING").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_COMMITTED_RT_PLACED").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_OPT_RECORD_PRIORITY").map(String::as_str), Some("ab"));
        assert_eq!(env.get("VICTORY_PARACHUTE_GUARD").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_CRASH_DUMP").map(String::as_str), Some("0"));
        assert_eq!(env.get("VICTORY_PROMPTS").map(String::as_str), Some("nintendo"));

        let high_prio = LauncherConfig {
            record_priority: RecordPriorityMode::Highest,
            crash_dump: CrashDumpMode::Full,
            ..LauncherConfig::default()
        };
        let env2 = high_prio.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env2.get("VICTORY_OPT_RECORD_PRIORITY").map(String::as_str), Some("1"));
        assert_eq!(env2.get("VICTORY_CRASH_DUMP").map(String::as_str), Some("full"));

        // Live snapshot carries all 16 settings.
        let live_snap = cfg.to_live_settings();
        assert_eq!(live_snap.fov_third_on_foot, 100);
        assert_eq!(live_snap.fov_third_vehicle, 110);
        assert_eq!(live_snap.fov_first_on_foot, 95);
        assert_eq!(live_snap.fov_first_vehicle, 85);
        assert!(!live_snap.film_grain);
        assert!(!live_snap.lens_flares);
        assert_eq!(live_snap.panel_scale, 125);
        assert_eq!(live_snap.smooth_steering_ms, 120);
    }

    #[test]
    fn resolution_3440x1440_auto_enables_ultrawide_and_emits_env() {
        let mut cfg = LauncherConfig {
            cache_dir: r"C:\nonexistent-victory-cache".into(),
            ..LauncherConfig::default()
        };
        assert!(!cfg.ultrawide);
        cfg.select_resolution(ResolutionPreset::R3440x1440);
        assert!(cfg.ultrawide);
        let env = cfg.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env.get("VICTORY_NATIVE_ULTRAWIDE").map(String::as_str), Some("1"));
        assert_eq!(env.get("VICTORY_ULTRAWIDE").map(String::as_str), Some("1"));

        // Manually unchecking ultrawide stays respected in build_env.
        cfg.ultrawide = false;
        let env_off = cfg.build_env_for_threads(Path::new("."), 16);
        assert_eq!(env_off.get("VICTORY_NATIVE_ULTRAWIDE").map(String::as_str), Some("1"));
        assert!(!env_off.contains_key("VICTORY_ULTRAWIDE"));
    }
}
