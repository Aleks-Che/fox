//! HDR10 presentation (`VICTORY_HDR=1`): queries the host display's HDR
//! luminance via `IDXGIOutput6::GetDesc1` for `XDisplayTryEnableHdrMode` and
//! configures the swap chain color space
//! (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`).
//!
//! Ported from Darner (`host/hdr.rs`) via larp-main (`crates/larp-gpu/src/hdr.rs`,
//! GPL-3.0-or-later).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM,
};
#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_OUTPUT_DESC1, IDXGIFactory1, IDXGIOutput6, IDXGISwapChain3,
};
#[cfg(windows)]
use windows::core::Interface;

static HDR_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether HDR10 output was opted in via `VICTORY_HDR=1`.
pub fn hdr_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_HDR").is_ok_and(|v| asked_on(&v)))
}

/// Whether a `VICTORY_HDR` value asks for HDR10: `1`, ignoring surrounding
/// whitespace (a cmd line's `set VICTORY_HDR=1 && ...` leaves a trailing space).
fn asked_on(value: &str) -> bool {
    value.trim() == "1"
}

/// Whether the swap chain is currently presenting in HDR10 (PQ / BT.2020).
pub fn hdr_active() -> bool {
    HDR_ACTIVE.load(Ordering::Relaxed)
}

/// Clears the active HDR10 state when the swap chain is torn down.
#[cfg(windows)]
pub(crate) fn reset_active() {
    HDR_ACTIVE.store(false, Ordering::Relaxed);
}

/// Parse and clamp `VICTORY_HDR_PAPER_WHITE` (`80..=500` nits, default `150.0`).
fn parse_paper_white(raw: Option<&str>) -> f32 {
    raw.and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(150.0)
        .clamp(80.0, 500.0)
}

/// SDR UI paper white brightness in nits on an HDR10 output
/// (`VICTORY_HDR_PAPER_WHITE`, `80..=500`, default `150`).
pub fn paper_white() -> f32 {
    static NITS: OnceLock<f32> = OnceLock::new();
    *NITS.get_or_init(|| parse_paper_white(std::env::var("VICTORY_HDR_PAPER_WHITE").ok().as_deref()))
}

/// Parse and clamp `VICTORY_HDR_MAX_NITS` (`200..=10000` nits).
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_max_nits(raw: Option<&str>) -> Option<f32> {
    raw.and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map(|n| n.clamp(200.0, 10_000.0))
}

/// Resolves `[min, max, max_full_frame]` luminance in nits from EDID values
/// with sanity fallbacks and an optional peak override.
#[cfg_attr(not(windows), allow(dead_code))]
fn resolve_luminance(
    min_edid: f32,
    max_edid: f32,
    max_full_edid: f32,
    override_max: Option<f32>,
) -> [f32; 3] {
    let min = if min_edid > 0.0 && min_edid.is_finite() {
        min_edid
    } else {
        0.001
    };
    let mut max = if max_edid > 100.0 && max_edid.is_finite() {
        max_edid
    } else {
        1000.0
    };
    let mut max_full = if max_full_edid > 100.0 && max_full_edid.is_finite() {
        max_full_edid
    } else {
        max
    };
    if let Some(m) = override_max {
        max = m;
        max_full = max_full.min(m);
    }
    [min, max, max_full]
}

#[cfg(windows)]
fn output_desc() -> Option<DXGI_OUTPUT_DESC1> {
    // SAFETY: plain DXGI factory/adapter/output enumeration on the primary display.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let output = adapter.EnumOutputs(0).ok()?;
        let output6: IDXGIOutput6 = output.cast().ok()?;
        output6.GetDesc1().ok()
    }
}

/// Host display HDR luminance `[min, max, max_full_frame]` in nits when
/// `VICTORY_HDR=1` and the Windows display is in HDR mode.
pub fn display_info() -> Option<[f32; 3]> {
    static INFO: OnceLock<Option<[f32; 3]>> = OnceLock::new();
    *INFO.get_or_init(|| {
        if !hdr_enabled() {
            return None;
        }
        #[cfg(not(windows))]
        {
            None
        }
        #[cfg(windows)]
        {
            let Some(d) = output_desc() else {
                tracing::warn!("HDR: could not query DXGI output; falling back to SDR");
                return None;
            };
            tracing::info!(
                color_space = d.ColorSpace.0,
                min_nits = d.MinLuminance,
                max_nits = d.MaxLuminance,
                max_full_nits = d.MaxFullFrameLuminance,
                "HDR display output queried via DXGI"
            );
            if d.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
                tracing::warn!(
                    color_space = d.ColorSpace.0,
                    "HDR: Windows display is not in HDR mode; falling back to SDR"
                );
                return None;
            }
            let override_max = parse_max_nits(std::env::var("VICTORY_HDR_MAX_NITS").ok().as_deref());
            Some(resolve_luminance(
                d.MinLuminance,
                d.MaxLuminance,
                d.MaxFullFrameLuminance,
                override_max,
            ))
        }
    })
}

/// Configures the swap chain color space for HDR10 when `VICTORY_HDR=1` is
/// active and the back buffer is 10-bit (`DXGI_FORMAT_R10G10B10A2_UNORM`).
/// Leaves SDR swap chains completely untouched when HDR is not enabled or active.
#[cfg(windows)]
pub(crate) fn apply_swap_chain(swap_chain: &IDXGISwapChain3, format: DXGI_FORMAT) {
    if !hdr_enabled() && !hdr_active() {
        return;
    }
    let want_hdr = display_info().is_some() && format == DXGI_FORMAT_R10G10B10A2_UNORM;
    if !want_hdr && !hdr_active() {
        return;
    }
    let cs = if want_hdr {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    };
    // SAFETY: `swap_chain` is a live `IDXGISwapChain3`.
    let ok = unsafe { swap_chain.SetColorSpace1(cs) }.is_ok();
    HDR_ACTIVE.store(want_hdr && ok, Ordering::Relaxed);
    if want_hdr {
        if ok {
            tracing::info!("swap chain: HDR10 (DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) active");
        } else {
            tracing::warn!("swap chain: SetColorSpace1(HDR10) failed; presenting SDR");
        }
    } else if ok {
        tracing::info!("swap chain: color space restored to SDR (DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)");
    }
}

#[cfg(test)]
mod tests {
    use super::{asked_on, parse_max_nits, parse_paper_white, resolve_luminance};

    #[test]
    fn hdr_is_asked_for_by_1_with_spaces_around_it() {
        // `set VICTORY_HDR=1 && victory.exe ...` in cmd leaves `1 `.
        for v in ["1", "1 ", " 1", "\t1\r\n"] {
            assert!(asked_on(v), "{v:?} asks for HDR");
        }
        for v in ["", "0", " 0 ", "10", "on", "true"] {
            assert!(!asked_on(v), "{v:?} does not");
        }
    }

    #[test]
    fn paper_white_parses_clamps_and_defaults() {
        assert_eq!(parse_paper_white(None), 150.0);
        assert_eq!(parse_paper_white(Some("")), 150.0);
        assert_eq!(parse_paper_white(Some("bad")), 150.0);
        assert_eq!(parse_paper_white(Some("NaN")), 150.0);
        assert_eq!(parse_paper_white(Some("inf")), 150.0);
        assert_eq!(parse_paper_white(Some(" 200 ")), 200.0);
        assert_eq!(parse_paper_white(Some("40")), 80.0);
        assert_eq!(parse_paper_white(Some("1000")), 500.0);
    }

    #[test]
    fn max_nits_override_parses_and_clamps() {
        assert_eq!(parse_max_nits(None), None);
        assert_eq!(parse_max_nits(Some("")), None);
        assert_eq!(parse_max_nits(Some("NaN")), None);
        assert_eq!(parse_max_nits(Some("inf")), None);
        assert_eq!(parse_max_nits(Some("50")), Some(200.0));
        assert_eq!(parse_max_nits(Some(" 1200 ")), Some(1200.0));
        assert_eq!(parse_max_nits(Some("25000")), Some(10_000.0));
    }

    #[test]
    fn resolve_luminance_applies_sanity_fallbacks_and_override_clamp() {
        // Valid EDID values pass through untouched.
        assert_eq!(resolve_luminance(0.005, 800.0, 450.0, None), [0.005, 800.0, 450.0]);
        // Zero/invalid/non-finite EDID falls back to 0.001 / 1000 / max.
        assert_eq!(resolve_luminance(0.0, 50.0, 0.0, None), [0.001, 1000.0, 1000.0]);
        assert_eq!(
            resolve_luminance(f32::NAN, f32::INFINITY, f32::NEG_INFINITY, None),
            [0.001, 1000.0, 1000.0]
        );
        // Override replaces max and clamps max_full to never exceed max.
        assert_eq!(resolve_luminance(0.005, 1000.0, 600.0, Some(400.0)), [0.005, 400.0, 400.0]);
        assert_eq!(resolve_luminance(0.005, 1000.0, 300.0, Some(1500.0)), [0.005, 1500.0, 300.0]);
    }
}
