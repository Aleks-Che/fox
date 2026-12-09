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

/// Extra output sizes `VICTORY_NATIVE_OUTPUT=<w>x<h>` may name.
pub(super) fn named_output(value: &str) -> Option<(u32, u32)> {
    let (w, h) = value.trim().split_once(['x', 'X'])?;
    let size = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    [WIDE_1610].contains(&size).then_some(size)
}

/// Whether aspect-preserving black bars (`VICTORY_FIT_BARS`, on unless `0`)
/// apply for a run: disabled when native ultrawide output is active or
/// explicitly turned off with `VICTORY_FIT_BARS=0`.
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
}
