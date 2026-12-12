//! Experimental minimap placement and scale on native ultrawide / custom
//! outputs, applied before HUD composition (`VICTORY_HUD_PLACEMENT`,
//! `VICTORY_HUD_SCALE`).
//!
//! Opt-in only: when both env vars are unset (and not changed programmatically),
//! [`active`] returns `false` and rendering behavior is unchanged.
//!
//! Ported from larp-main (`crates/larp-gpu/src/hud_layout.rs`, GPL-3.0-or-later).

use std::sync::Once;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

static EDGES: AtomicBool = AtomicBool::new(false);
static SCALE: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
static PLACEMENT_SET: AtomicBool = AtomicBool::new(false);
static SCALE_SET: AtomicBool = AtomicBool::new(false);
static ENV_INIT: Once = Once::new();
static LIVE: AtomicBool = AtomicBool::new(false);
static ACTIVE_STAGE: AtomicU64 = AtomicU64::new(0);
static NATIVE_OUTPUT: AtomicU64 = AtomicU64::new(0);

/// Parse `VICTORY_HUD_PLACEMENT`: `"centered"` / `"center"` / `"0"` -> `false`,
/// `"edges"` / `"screen edges"` / `"screen_edges"` / `"screen-edges"` / `"1"` -> `true`.
fn parse_placement(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "centered" | "center" | "0" => Some(false),
        "edges" | "screen edges" | "screen_edges" | "screen-edges" | "1" => Some(true),
        _ => None,
    }
}

/// Parse `VICTORY_HUD_SCALE`: percentage (`"50%"`..`"150%"`) or decimal factor
/// (`"0.5"`..`"1.5"`), clamped to `0.5..=1.5`.
fn parse_scale(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    let value = if let Some(percent) = trimmed.strip_suffix('%') {
        percent.trim().parse::<f32>().ok()? / 100.0
    } else {
        trimmed.parse::<f32>().ok()?
    };
    value.is_finite().then(|| value.clamp(0.5, 1.5))
}

/// Parse a `<width>x<height>` output size string.
fn parse_size(raw: &str) -> Option<(u32, u32)> {
    let (w, h) = raw.trim().split_once(['x', 'X'])?;
    let width = w.trim().parse::<u32>().ok()?;
    let height = h.trim().parse::<u32>().ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

fn ensure_env() {
    ENV_INIT.call_once(|| {
        if !PLACEMENT_SET.load(Ordering::Acquire)
            && let Ok(raw) = std::env::var("VICTORY_HUD_PLACEMENT")
        {
            if let Some(edges) = parse_placement(&raw) {
                EDGES.store(edges, Ordering::Relaxed);
            } else if !raw.trim().is_empty() {
                tracing::warn!(
                    value = %raw,
                    "VICTORY_HUD_PLACEMENT: unrecognized value (expected centered|edges|screen edges)"
                );
            }
        }
        if !SCALE_SET.load(Ordering::Acquire)
            && let Ok(raw) = std::env::var("VICTORY_HUD_SCALE")
        {
            if let Some(scale) = parse_scale(&raw) {
                SCALE.store(scale.to_bits(), Ordering::Relaxed);
            } else if !raw.trim().is_empty() {
                tracing::warn!(
                    value = %raw,
                    "VICTORY_HUD_SCALE: unrecognized value (expected 0.5..=1.5 or 50%..=150%)"
                );
            }
        }
    });
}

/// Eagerly initializes HUD placement/scale from `VICTORY_HUD_PLACEMENT` and
/// `VICTORY_HUD_SCALE`. Calling this is optional; the first query initializes
/// from the environment lazily.
pub fn init_from_env() {
    ensure_env();
}

/// Records the active native output dimensions (e.g., `(3440, 1440)` on
/// ultrawide). Optional: when not called explicitly, [`native_output`] falls
/// back to `VICTORY_OUTPUT_SIZE` / `VICTORY_NATIVE_ULTRAWIDE` /
/// `VICTORY_NATIVE_OUTPUT` / `VICTORY_NATIVE_1440P`.
pub fn set_native_output(output: (u32, u32)) {
    if output.0 > 0 && output.1 > 0 {
        NATIVE_OUTPUT.store(u64::from(output.0) | (u64::from(output.1) << 32), Ordering::Release);
    }
}

/// The active native output dimensions, if a native output mode is active.
pub fn native_output() -> Option<(u32, u32)> {
    let explicit = NATIVE_OUTPUT.load(Ordering::Acquire);
    if explicit != 0 {
        return Some((explicit as u32, (explicit >> 32) as u32));
    }
    static FROM_ENV: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    *FROM_ENV.get_or_init(|| {
        if let Some(size) = std::env::var("VICTORY_OUTPUT_SIZE").ok().and_then(|v| parse_size(&v)) {
            return Some(size);
        }
        if std::env::var("VICTORY_NATIVE_ULTRAWIDE").is_ok_and(|v| v.trim() == "1") {
            return Some((3440, 1440));
        }
        if let Some(size) = std::env::var("VICTORY_NATIVE_OUTPUT").ok().and_then(|v| parse_size(&v)) {
            return Some(size);
        }
        if std::env::var("VICTORY_NATIVE_1440P").is_ok_and(|v| v.trim() == "1") {
            return Some((2560, 1440));
        }
        None
    })
}

pub fn enable_live(stage: (u32, u32)) {
    set_active_virtual_size(stage);
    LIVE.store(true, Ordering::Release);
}

pub fn live() -> bool {
    LIVE.load(Ordering::Acquire)
}

pub fn set_active_virtual_size(stage: (u32, u32)) {
    ACTIVE_STAGE.store(u64::from(stage.0) | (u64::from(stage.1) << 32), Ordering::Release);
}

pub fn active_virtual_size() -> Option<(u32, u32)> {
    let value = ACTIVE_STAGE.load(Ordering::Acquire);
    (value != 0).then_some((value as u32, (value >> 32) as u32))
}

/// Selects HUD placement (`1.0` = screen edges, otherwise centered).
pub fn ask_placement(value: f64) {
    PLACEMENT_SET.store(true, Ordering::Release);
    EDGES.store(value == 1.0, Ordering::Relaxed);
}

/// Selects HUD scale factor (clamped to `0.5..=1.5`, default `1.0`).
pub fn ask_scale(value: f64) {
    let value = if value.is_finite() {
        value.clamp(0.5, 1.5) as f32
    } else {
        1.0
    };
    SCALE_SET.store(true, Ordering::Release);
    SCALE.store(value.to_bits(), Ordering::Relaxed);
}

/// `VICTORY_EXPERIMENTAL_VIRTUAL_HUD=1`: the experimental virtual HUD, read
/// once for the run. Every reader of the switch asks here, so all agree.
pub fn virtual_hud() -> bool {
    static VIRTUAL: OnceLock<bool> = OnceLock::new();
    *VIRTUAL.get_or_init(|| {
        let value = std::env::var("VICTORY_EXPERIMENTAL_VIRTUAL_HUD").ok();
        virtual_hud_said(value.as_deref())
    })
}

fn virtual_hud_said(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

pub(crate) fn active() -> bool {
    ensure_env();
    if !EDGES.load(Ordering::Relaxed) && SCALE.load(Ordering::Relaxed) == 1.0f32.to_bits() {
        return false;
    }
    !virtual_hud() && native_output().is_some()
}

/// Virtual dimensions used for layout. A larger virtual surface makes the
/// authored UI proportionally smaller when the title maps it to the output.
/// The centered mode uses the 16:9 authored stage, while the edge mode
/// spans the actual output aspect ratio.
pub(crate) fn virtual_size(output: (u32, u32), edges: bool, scale: f32) -> Option<(u32, u32)> {
    let (width, height) = output;
    if width == 0 || height == 0 || !scale.is_finite() || !(0.5..=1.5).contains(&scale) {
        return None;
    }
    let base_height = 2160.0_f64 / f64::from(scale);
    let base_width = if edges {
        base_height * f64::from(width) / f64::from(height)
    } else {
        base_height * 16.0 / 9.0
    };
    if base_width > 16384.0 || base_height > 16384.0 {
        return None;
    }
    Some((base_width.round() as u32, base_height.round() as u32))
}

/// Whether the screen-edge layout was selected for this run.
pub fn selected_edges() -> bool {
    ensure_env();
    EDGES.load(Ordering::Relaxed)
}

/// The selected HUD scale factor (`0.5..=1.5`) for this run.
pub fn selected_scale() -> f32 {
    ensure_env();
    f32::from_bits(SCALE.load(Ordering::Relaxed))
}

/// Read the choices fixed for this run before title initialization.
pub fn selected_virtual_size(output: (u32, u32)) -> Option<(u32, u32)> {
    ensure_env();
    virtual_size(
        output,
        EDGES.load(Ordering::Relaxed),
        f32::from_bits(SCALE.load(Ordering::Relaxed)),
    )
}

#[cfg(windows)]
fn viewport_for(
    output: (u32, u32),
    edges: bool,
    scale: f32,
    original: windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT,
    minimap: bool,
) -> Option<windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT> {
    let (width, height) = output;
    let (stage_width, stage_height) = virtual_size((width, height), false, 1.0)?;
    let ratio = (height as f32 * stage_width as f32) / (width as f32 * stage_height as f32);
    let effective_scale = if minimap { scale } else { 1.0 };
    let effective_edges = minimap && edges;
    virtual_size((width, height), effective_edges, effective_scale)?;
    let left = if effective_edges {
        0.0
    } else {
        1920.0 * (1.0 - ratio)
    };
    Some(windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT {
        TopLeftX: left,
        TopLeftY: 2160.0 * (1.0 - effective_scale),
        Width: 3840.0 * ratio * effective_scale,
        Height: 2160.0 * effective_scale,
        ..original
    })
}

#[cfg(windows)]
pub(crate) fn viewport(
    original: windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT,
    minimap: bool,
) -> Option<windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT> {
    if !active() {
        return None;
    }
    let output = native_output()?;
    let edges = EDGES.load(Ordering::Relaxed);
    let scale = f32::from_bits(SCALE.load(Ordering::Relaxed));
    viewport_for(output, edges, scale, original, minimap)
}

#[cfg(test)]
mod tests {
    use super::{parse_placement, parse_scale, parse_size, virtual_hud_said, virtual_size};

    #[test]
    fn placement_parses_centered_and_edges_variants() {
        for centered in ["centered", "CENTERED", " center ", "0", " 0\r\n"] {
            assert_eq!(parse_placement(centered), Some(false), "{centered:?}");
        }
        for edges in ["edges", "EDGES", "screen edges", " Screen Edges ", "screen_edges", "screen-edges", "1"] {
            assert_eq!(parse_placement(edges), Some(true), "{edges:?}");
        }
        for bad in ["", " ", "left", "2", "true"] {
            assert_eq!(parse_placement(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn scale_parses_percentages_and_factors_and_clamps() {
        assert_eq!(parse_scale("50%"), Some(0.5));
        assert_eq!(parse_scale(" 75% "), Some(0.75));
        assert_eq!(parse_scale("100%"), Some(1.0));
        assert_eq!(parse_scale("125%"), Some(1.25));
        assert_eq!(parse_scale("150%"), Some(1.5));
        assert_eq!(parse_scale("10%"), Some(0.5));
        assert_eq!(parse_scale("250%"), Some(1.5));
        assert_eq!(parse_scale("0.5"), Some(0.5));
        assert_eq!(parse_scale(" 0.75 "), Some(0.75));
        assert_eq!(parse_scale("1.0"), Some(1.0));
        assert_eq!(parse_scale("1.25"), Some(1.25));
        assert_eq!(parse_scale("0.1"), Some(0.5));
        assert_eq!(parse_scale("4.0"), Some(1.5));
        assert_eq!(parse_scale(""), None);
        assert_eq!(parse_scale("NaN"), None);
        assert_eq!(parse_scale("inf%"), None);
        assert_eq!(parse_scale("big"), None);
    }

    #[test]
    fn size_parses_width_by_height() {
        assert_eq!(parse_size("3440x1440"), Some((3440, 1440)));
        assert_eq!(parse_size(" 5120X1440 "), Some((5120, 1440)));
        assert_eq!(parse_size("0x1440"), None);
        assert_eq!(parse_size("3440x0"), None);
        assert_eq!(parse_size("3440"), None);
    }

    /// cmd keeps the space in `set VICTORY_EXPERIMENTAL_VIRTUAL_HUD=1 && victory ...`.
    #[test]
    fn the_virtual_hud_switch_ignores_surrounding_whitespace() {
        for on in ["1", "1 ", " 1", "1\r\n"] {
            assert!(virtual_hud_said(Some(on)), "{on:?} turns it on");
        }
        for off in ["0", "", " ", "10", "on"] {
            assert!(!virtual_hud_said(Some(off)), "{off:?} leaves it off");
        }
        assert!(!virtual_hud_said(None));
    }

    #[test]
    fn virtual_dimensions_preserve_layout_across_aspects_and_scales() {
        assert_eq!(virtual_size((3440, 1440), false, 1.0), Some((3840, 2160)));
        assert_eq!(virtual_size((3440, 1440), true, 1.0), Some((5160, 2160)));
        assert_eq!(virtual_size((3440, 1440), true, 0.75), Some((6880, 2880)));
        assert_eq!(virtual_size((5120, 1440), true, 1.0), Some((7680, 2160)));
        assert_eq!(virtual_size((2560, 1440), true, 1.0), Some((3840, 2160)));
        assert_eq!(virtual_size((0, 1440), true, 1.0), None);
        assert_eq!(virtual_size((3440, 1440), true, f32::NAN), None);
        assert_eq!(virtual_size((16384, 360), true, 0.5), None);
    }

    #[cfg(windows)]
    #[test]
    fn viewport_transform_anchors_minimap_and_preserves_aspect() {
        use super::viewport_for;
        use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

        let orig = D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: 3840.0,
            Height: 2160.0,
            MinDepth: 0.25,
            MaxDepth: 0.75,
        };
        let ratio_21_9 = (1440.0 * 3840.0) / (3440.0 * 2160.0);

        // Screen-edge minimap at 75% on 3440x1440: left edge, anchored bottom-left.
        let edge_75 = viewport_for((3440, 1440), true, 0.75, orig, true).unwrap();
        assert_eq!(edge_75.TopLeftX, 0.0);
        assert!((edge_75.TopLeftY - 540.0).abs() < 1e-3);
        assert!((edge_75.Width - 3840.0 * ratio_21_9 * 0.75).abs() < 1e-2);
        assert!((edge_75.Height - 1620.0).abs() < 1e-3);
        assert_eq!((edge_75.MinDepth, edge_75.MaxDepth), (0.25, 0.75));

        // Centered minimap at 75% on 3440x1440: shifted inward to 16:9 left margin.
        let center_75 = viewport_for((3440, 1440), false, 0.75, orig, true).unwrap();
        assert!((center_75.TopLeftX - 1920.0 * (1.0 - ratio_21_9)).abs() < 1e-2);
        assert!((center_75.TopLeftY - 540.0).abs() < 1e-3);
        assert!((center_75.Width - 3840.0 * ratio_21_9 * 0.75).abs() < 1e-2);
        assert!((center_75.Height - 1620.0).abs() < 1e-3);

        // Non-minimap HUD draws stay centered at 100% scale even when edges/scale are set.
        let other = viewport_for((3440, 1440), true, 0.75, orig, false).unwrap();
        assert!((other.TopLeftX - 1920.0 * (1.0 - ratio_21_9)).abs() < 1e-2);
        assert_eq!(other.TopLeftY, 0.0);
        assert!((other.Width - 3840.0 * ratio_21_9).abs() < 1e-2);
        assert_eq!(other.Height, 2160.0);

        // 16:9 2560x1440 at 100% scale produces the unmodified 4K HUD viewport.
        let full = viewport_for((2560, 1440), false, 1.0, orig, true).unwrap();
        assert_eq!(full.TopLeftX, 0.0);
        assert_eq!(full.TopLeftY, 0.0);
        assert!((full.Width - 3840.0).abs() < 1e-3);
        assert_eq!(full.Height, 2160.0);
    }
}
