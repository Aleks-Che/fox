//! Native output sizes and aspect-fit policy: 2560x1440 (`VICTORY_NATIVE_1440P=1`),
//! 3440x1440 ultrawide (`VICTORY_NATIVE_ULTRAWIDE=1`), and 16:10 1920x1200
//! (`VICTORY_NATIVE_OUTPUT=1920x1200`), plus the `VICTORY_FIT_BARS` pillar/letterbox
//! helper.
//!
//! The native-output idea and its sizes come from DexNom's fork
//! (DexNom/VIctory, GPL-3.0-or-later) and foxhound (`0411208`).

use anyhow::Result;
use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};

pub(super) const WIDTH: u32 = 2560;
pub(super) const HEIGHT: u32 = 1440;
/// The 3440x1440 ultrawide output, the same height a step wider.
pub(super) const ULTRAWIDE_WIDTH: u32 = 3440;
/// The 16:10 output (`VICTORY_NATIVE_OUTPUT=1920x1200`): fewer pixels than
/// [`WIDTH`] x [`HEIGHT`], so it stays inside the console profile's budget.
pub(super) const WIDE_1610: (u32, u32) = (1920, 1200);

/// Extra output sizes `VICTORY_NATIVE_OUTPUT=<w>x<h>` may name for the
/// `native_1440p` patcher (when `VICTORY_ULTRAWIDE=0`).
pub(super) fn named_output(value: &str) -> Option<(u32, u32)> {
    let size = parse_size(value)?;
    [WIDE_1610].contains(&size).then_some(size)
}

/// Parses `<width>x<height>` (case-insensitive `x`, trimmed).
pub(super) fn parse_size(value: &str) -> Option<(u32, u32)> {
    let (w, h) = value.trim().split_once(['x', 'X'])?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// Direct ultrawide and 16:10 presets that automatically engage built-in
/// `victory-ultrawide` aspect, HUD, and cutscene patches when
/// `VICTORY_ULTRAWIDE` is unset (#933).
pub(super) const AUTO_ULTRAWIDE_SIZES: [(u32, u32); 4] = [
    (ULTRAWIDE_WIDTH, HEIGHT),
    WIDE_1610,
    (2560, 1600),
    (3840, 2400),
];

/// Resolves an automatic `victory-ultrawide` target size from direct preset
/// env vars (`VICTORY_NATIVE_ULTRAWIDE=1`, `VICTORY_NATIVE_OUTPUT=3440x1440`
/// or 16:10 presets `1920x1200`/`2560x1600`/`3840x2400`, or
/// `VICTORY_OUTPUT=3440x1440` / 16:10) when `VICTORY_ULTRAWIDE` is unset
/// (not explicitly `0` or `1`).
pub(super) fn auto_ultrawide_preset(
    ultrawide_env: Option<&str>,
    native_ultrawide_env: Option<&str>,
    native_output_env: Option<&str>,
    output_env: Option<&str>,
) -> Option<(u32, u32)> {
    if ultrawide_env.is_some_and(|v| !v.trim().is_empty()) {
        return None;
    }
    if native_ultrawide_env.is_some_and(|v| v.trim() == "1") {
        return Some((ULTRAWIDE_WIDTH, HEIGHT));
    }
    if let Some(size) = native_output_env.and_then(parse_size)
        && AUTO_ULTRAWIDE_SIZES.contains(&size)
    {
        return Some(size);
    }
    if let Some(size) = output_env.and_then(parse_size)
        && AUTO_ULTRAWIDE_SIZES.contains(&size)
    {
        return Some(size);
    }
    None
}

/// Whether `VICTORY_STRETCH=1` requests stretching to fill the display
/// (acting as an alias for `VICTORY_FIT_BARS=0` when `VICTORY_FIT_BARS` is
/// unset or empty).
pub(super) fn stretch_asked(stretch_env: Option<&str>, fit_bars_env: Option<&str>) -> bool {
    stretch_env.is_some_and(|v| v.trim() == "1")
        && fit_bars_env.is_none_or(|v| v.trim().is_empty())
}

/// Whether aspect-preserving black bars (`VICTORY_FIT_BARS`, on unless `0` or
/// `VICTORY_STRETCH=1`) apply for a run: disabled when native ultrawide output
/// is active or explicitly turned off with `VICTORY_FIT_BARS=0`.
#[allow(dead_code)]
pub(super) fn fit_bars_enabled(ultrawide: bool, env_value: Option<&str>) -> bool {
    !ultrawide && env_value.map(str::trim) != Some("0")
}

/// The scene's scale of an output wider than [`WIDTH`] when no upscaler draws
/// the scene: whole on both sides of the ultrawide output and inside the
/// [`WIDTH`] x [`HEIGHT`] scene the console profile is built for; the title's
/// own temporal pass scales it up.
pub(super) const WIDE_SCENE_SCALE: f32 = 0.7;

/// The scene drawn for an output `width` x `height` when no upscaler sets
/// it (with one, the upscaler's mode sets the scale instead): 1920x1080 with
/// `render_1080p`; an output wider than [`WIDTH`] at [`WIDE_SCENE_SCALE`], so
/// the scene is kept inside the console profile's budget; otherwise the full
/// output. Returns the scene's size and its scale of the output.
pub(super) fn scene_for(width: u32, height: u32, render_1080p: bool) -> (u32, u32, f32) {
    if render_1080p {
        (1920, 1080, 1920.0 / width as f32)
    } else if width > WIDTH {
        let s = WIDE_SCENE_SCALE;
        (
            (width as f32 * s).round() as u32,
            (height as f32 * s).round() as u32,
            s,
        )
    } else {
        (width, height, 1.0)
    }
}

/// The scanout reservation for a `width` x `height` mode: two 64 KiB-aligned,
/// tiled RGBA8 surfaces, rounded to 2 MiB. `width` need not be a multiple of
/// 64: the tiled layout rounds the pitch up to the 64 KiB block's 128-texel
/// width (3440 lays out as 3456). A surface the layout refuses is an error,
/// not a guess.
pub(super) fn scanout_bytes(width: u32, height: u32) -> Result<u32> {
    let texture = Texture::new(&TextureDesc {
        dimension: Dimension::Tex2d,
        width,
        height,
        depth_or_array: 1,
        mips: 1,
        format: 28,
        samples: 1,
        swizzle: Swizzle::SW_64KB_D_X,
    })
    .map_err(|error| anyhow::anyhow!("scanout layout for a {width}x{height} output: {error:?}"))?;
    Ok(u32::try_from(
        (texture.size.next_multiple_of(64 * 1024) * 2).next_multiple_of(2 << 20),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_and_scale_follow_the_width() {
        assert_eq!(scene_for(WIDTH, HEIGHT, false), (2560, 1440, 1.0));
        assert_eq!(scene_for(WIDTH, HEIGHT, true), (1920, 1080, 0.75));
        assert_eq!(
            scene_for(ULTRAWIDE_WIDTH, HEIGHT, false),
            (2408, 1008, WIDE_SCENE_SCALE)
        );
        assert_eq!(scene_for(WIDE_1610.0, WIDE_1610.1, false), (1920, 1200, 1.0));
        let (w, h, scale) = scene_for(ULTRAWIDE_WIDTH, HEIGHT, true);
        assert_eq!((w, h), (1920, 1080));
        assert!((scale - 1920.0 / 3440.0).abs() < 1e-6, "scale {scale}");
    }

    #[test]
    fn a_wide_scene_without_an_upscaler_stays_inside_the_profile_budget() {
        let (w, h, scale) = scene_for(ULTRAWIDE_WIDTH, HEIGHT, false);
        assert!(w <= WIDTH && h <= HEIGHT, "{w}x{h}");
        // Whole on both sides: the scale gives the size exactly.
        assert_eq!(ULTRAWIDE_WIDTH as f32 * scale, w as f32);
        assert_eq!(HEIGHT as f32 * scale, h as f32);
        // The 2560-wide output is not touched.
        assert_eq!(scene_for(WIDTH, HEIGHT, false), (WIDTH, HEIGHT, 1.0));
        // The 16:10 output has fewer pixels than the 1440p budget.
        assert!(WIDE_1610.0 * WIDE_1610.1 <= WIDTH * HEIGHT);
    }

    #[test]
    fn only_known_outputs_are_named() {
        assert_eq!(named_output("1920x1200"), Some(WIDE_1610));
        assert_eq!(named_output(" 1920 x 1200 "), Some(WIDE_1610));
        assert_eq!(named_output("1920X1200"), Some(WIDE_1610));
        assert_eq!(named_output("3840x2400"), None);
        assert_eq!(named_output("junk"), None);
    }

    #[test]
    fn fit_bars_respects_ultrawide_and_opt_out() {
        assert!(fit_bars_enabled(false, None));
        assert!(fit_bars_enabled(false, Some("1")));
        assert!(!fit_bars_enabled(false, Some("0")));
        assert!(!fit_bars_enabled(true, None));
        assert!(!fit_bars_enabled(true, Some("1")));
    }

    #[test]
    fn scanouts_are_whole_2_mib() {
        for (width, height) in [(WIDTH, HEIGHT), (ULTRAWIDE_WIDTH, HEIGHT), WIDE_1610] {
            let bytes = scanout_bytes(width, height).unwrap();
            assert_eq!(bytes % (2 << 20), 0);
            assert!(u64::from(bytes) >= 2 * u64::from(width) * u64::from(height) * 4);
        }
    }

    #[test]
    fn auto_ultrawide_engages_for_3440x1440_and_16_10_unless_opted_out() {
        // Direct 3440x1440 presets auto-enable ultrawide when VICTORY_ULTRAWIDE is unset.
        assert_eq!(
            auto_ultrawide_preset(None, Some("1"), None, None),
            Some((3440, 1440))
        );
        assert_eq!(
            auto_ultrawide_preset(None, None, Some("3440x1440"), None),
            Some((3440, 1440))
        );
        assert_eq!(
            auto_ultrawide_preset(None, None, None, Some("3440X1440")),
            Some((3440, 1440))
        );
        // 16:10 presets via VICTORY_NATIVE_OUTPUT auto-enable ultrawide too.
        assert_eq!(
            auto_ultrawide_preset(None, None, Some("2560x1600"), None),
            Some((2560, 1600))
        );
        assert_eq!(
            auto_ultrawide_preset(None, None, Some("3840x2400"), None),
            Some((3840, 2400))
        );
        assert_eq!(
            auto_ultrawide_preset(None, None, Some("1920x1200"), None),
            Some((1920, 1200))
        );
        // Explicit VICTORY_ULTRAWIDE=0 opts out; VICTORY_ULTRAWIDE=1 takes the INI path.
        assert_eq!(
            auto_ultrawide_preset(Some("0"), Some("1"), Some("3440x1440"), Some("3440x1440")),
            None
        );
        assert_eq!(
            auto_ultrawide_preset(Some("1"), None, Some("3440x1440"), None),
            None
        );
        // Standard 16:9 sizes do not auto-enable ultrawide.
        assert_eq!(
            auto_ultrawide_preset(None, None, Some("2560x1440"), Some("3840x2160")),
            None
        );
    }

    #[test]
    fn stretch_env_aliases_fit_bars_zero_only_when_fit_bars_is_unset() {
        assert!(stretch_asked(Some("1"), None));
        assert!(stretch_asked(Some(" 1 "), Some("")));
        assert!(!stretch_asked(Some("0"), None));
        assert!(!stretch_asked(None, None));
        assert!(!stretch_asked(Some("1"), Some("1")));
        assert!(!stretch_asked(Some("1"), Some("0")));
    }
}
