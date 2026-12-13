//! Live settings from the launcher: a small `live.toml` beside our executable
//! (or `VICTORY_LIVE_FILE`) that the launcher rewrites while the title runs,
//! and a background thread here that reads it about twice a second and applies
//! the keys it knows.
//!
//! Accepted live keys:
//! - `texture_detail`: u32 mip-drop levels (`victory_gpu::resource::ask_texture_detail`)
//! - `draw_scale`: float `0.20..=1.50` or percentage `20%..=150%` or `default` (`crate::settings::set_draw_scale`)
//! - `crowd_density`: float `0.0..=1.5` or percentage `0%..=150%` (`crate::population::set_crowd`)
//! - `traffic_density`: float `0.0..=1.5` or percentage `0%..=150%` (`crate::population::set_traffic`)
//! - `frame_rate`: u32 `1..=1000` (e.g. `20|30|40|60`) or `0`/`default` (`crate::settings::set_frame_rate`)
//! - `motion_blur`: `0|1|off|on|false|true|default` (`crate::settings::set_motion_blur`)
//! - `motion_blur_scale`: float `0.25..=2.0` or `default` (`crate::settings::set_motion_blur_scale`)
//! - `fov_third_on_foot`: `0|default` or `80..=120` horizontal 16:9 degrees (`crate::fov::set_view`)
//! - `fov_third_vehicle`: `0|default` or `80..=120` (`crate::fov::set_view`)
//! - `fov_first_on_foot`: `0|default` or `80..=120` (`crate::fov::set_view`)
//! - `fov_first_vehicle`: `0|default` or `80..=120` (`crate::fov::set_view`)
//! - `vignette`: `0|1|off|on|false|true|default` (`crate::screenfx::set_vignette`)
//! - `film_grain`: `0|1|off|on|false|true|default` (`crate::screenfx::set_film_grain`)
//! - `lens_flares`: `0|1|off|on|false|true|default` (`crate::screenfx::set_lens_flares`)
//! - `panel_scale`: overlay panel scale percentage (`victory_gpu::overlay::ask_panel_scale`)
//! - `smooth_steering_ms`: `0|off` or `1|on` (120 ms) or `30..=500` ms (`crate::modules::gameinput::set_smooth_steering_ms`)
//!
//! Anything else is reported once and ignored, rather than silently pretending
//! to apply it. `VICTORY_LIVE=0` turns the channel off; without the file
//! nothing happens either way.
//!
//! The launcher replaces the file atomically (write a temporary, rename), so a
//! half-written file is never read as a setting.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

/// How often the file is read.
const POLL: Duration = Duration::from_millis(500);

/// The `key = value` lines of a live file, in order: comments (`#`) and
/// blank lines are skipped, the key and the value are trimmed.
fn parse(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.split('#').next().unwrap_or_default().trim();
            let (key, value) = line.split_once('=')?;
            let (key, value) = (key.trim(), value.trim());
            (!key.is_empty()).then(|| (key.to_owned(), value.to_owned()))
        })
        .collect()
}

/// The file the channel reads.
fn path() -> PathBuf {
    if let Some(file) = std::env::var_os("VICTORY_LIVE_FILE").filter(|v| !v.is_empty()) {
        return PathBuf::from(file);
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("live.toml")))
        .unwrap_or_else(|| PathBuf::from("live.toml"))
}

/// What the channel does with the file's pairs: the known keys are applied,
/// an unknown key is reported once.
fn apply(pairs: &[(String, String)], unknown: &mut HashSet<String>) {
    for (key, value) in pairs {
        match key.as_str() {
            "texture_detail" => match value.parse::<u32>() {
                Ok(levels) => victory_gpu::resource::ask_texture_detail(levels),
                Err(_) => {
                    tracing::warn!(value, "live: texture_detail is not a number; ignored");
                }
            },
            "draw_scale" => match crate::settings::parse_draw_scale(value) {
                Some(scale) => crate::settings::set_draw_scale(scale),
                None => {
                    tracing::warn!(value, "live: draw_scale is invalid; ignored");
                }
            },
            "crowd_density" => match crate::population::parse_density(value) {
                Some(scale) => crate::population::set_crowd(Some(scale)),
                None => {
                    tracing::warn!(value, "live: crowd_density is invalid; ignored");
                }
            },
            "traffic_density" => match crate::population::parse_density(value) {
                Some(scale) => crate::population::set_traffic(Some(scale)),
                None => {
                    tracing::warn!(value, "live: traffic_density is invalid; ignored");
                }
            },
            "frame_rate" => match crate::settings::parse_frame_rate(value) {
                Some(fps) => crate::settings::set_frame_rate(fps),
                None => {
                    tracing::warn!(value, "live: frame_rate is invalid; ignored");
                }
            },
            "motion_blur" => match crate::settings::parse_bool_setting(value) {
                Some(enabled) => crate::settings::set_motion_blur(enabled),
                None => {
                    tracing::warn!(value, "live: motion_blur is invalid; ignored");
                }
            },
            "motion_blur_scale" => {
                let t = value.trim();
                if t.eq_ignore_ascii_case("default") || t.eq_ignore_ascii_case("auto") {
                    crate::settings::set_motion_blur_scale(None);
                } else if let Ok(v) = t.parse::<f32>()
                    && v.is_finite()
                    && v > 0.0
                {
                    crate::settings::set_motion_blur_scale(Some(v));
                } else {
                    tracing::warn!(value, "live: motion_blur_scale is invalid; ignored");
                }
            }
            "fov_third_on_foot" => match crate::fov::parse_degrees(value) {
                Some(deg) => crate::fov::set_view(crate::fov::View::ThirdOnFoot, deg),
                None => tracing::warn!(value, "live: fov_third_on_foot is invalid; ignored"),
            },
            "fov_third_vehicle" => match crate::fov::parse_degrees(value) {
                Some(deg) => crate::fov::set_view(crate::fov::View::ThirdVehicle, deg),
                None => tracing::warn!(value, "live: fov_third_vehicle is invalid; ignored"),
            },
            "fov_first_on_foot" => match crate::fov::parse_degrees(value) {
                Some(deg) => crate::fov::set_view(crate::fov::View::FirstOnFoot, deg),
                None => tracing::warn!(value, "live: fov_first_on_foot is invalid; ignored"),
            },
            "fov_first_vehicle" => match crate::fov::parse_degrees(value) {
                Some(deg) => crate::fov::set_view(crate::fov::View::FirstVehicle, deg),
                None => tracing::warn!(value, "live: fov_first_vehicle is invalid; ignored"),
            },
            "vignette" => match crate::settings::parse_bool_setting(value) {
                Some(on) => crate::screenfx::set_vignette(on.unwrap_or(true)),
                None => tracing::warn!(value, "live: vignette is invalid; ignored"),
            },
            "film_grain" => match crate::settings::parse_bool_setting(value) {
                Some(on) => crate::screenfx::set_film_grain(on.unwrap_or(true)),
                None => tracing::warn!(value, "live: film_grain is invalid; ignored"),
            },
            "lens_flares" => match crate::settings::parse_bool_setting(value) {
                Some(on) => crate::screenfx::set_lens_flares(on.unwrap_or(true)),
                None => tracing::warn!(value, "live: lens_flares is invalid; ignored"),
            },
            "panel_scale" => match victory_gpu::overlay::parse_panel_scale(value) {
                Some(pct) => victory_gpu::overlay::ask_panel_scale(pct),
                None => tracing::warn!(value, "live: panel_scale is invalid; ignored"),
            },
            "smooth_steering_ms" => {
                match crate::modules::gameinput::parse_smooth_steering_ms(value) {
                    Some(ms) => crate::modules::gameinput::set_smooth_steering_ms(ms),
                    None => tracing::warn!(value, "live: smooth_steering_ms is invalid; ignored"),
                }
            }
            other => {
                if unknown.insert(other.to_owned()) {
                    tracing::warn!(key = other, "live: no such live setting; ignored");
                }
            }
        }
    }
}

/// Starts the channel: a thread that reads the file every half second.
/// Returns at once. Does nothing when `VICTORY_LIVE=0` or the file is absent.
#[cfg(windows)]
pub fn start() {
    if std::env::var("VICTORY_LIVE").is_ok_and(|v| v.trim() == "0") {
        return;
    }
    let file = path();
    tracing::info!(file = %file.display(), "live settings channel started");
    std::thread::spawn(move || {
        let mut unknown = HashSet::new();
        let mut last: Option<String> = None;
        loop {
            std::thread::sleep(POLL);
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            if last.as_deref() == Some(text.as_str()) {
                continue;
            }
            last = Some(text.clone());
            apply(&parse(&text), &mut unknown);
        }
    });
}

/// No live channel outside Windows (the settings it carries are Windows-only).
#[cfg(not(windows))]
pub fn start() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reads_pairs_and_skips_comments_and_blanks() {
        let pairs = parse("# a comment\ntexture_detail = 2\n\n  other  =  x  # trailing\n= no key\n");
        assert_eq!(
            pairs,
            vec![
                ("texture_detail".to_owned(), "2".to_owned()),
                ("other".to_owned(), "x".to_owned()),
            ]
        );
    }

    #[test]
    fn an_unknown_key_is_reported_once() {
        let mut unknown = HashSet::new();
        let pairs = parse("nonsense = 1\nnonsense = 2\n");
        apply(&pairs, &mut unknown);
        assert_eq!(unknown.len(), 1);
        assert!(unknown.contains("nonsense"));
    }

    #[test]
    fn all_live_keys_are_recognized() {
        let mut unknown = HashSet::new();
        let pairs = parse(
            "draw_scale = 80%\n\
             crowd_density = 0.75\n\
             traffic_density = 50%\n\
             frame_rate = 60\n\
             motion_blur = 0\n\
             motion_blur_scale = 0.5\n\
             fov_third_on_foot = 100\n\
             fov_third_vehicle = 110\n\
             fov_first_on_foot = 95\n\
             fov_first_vehicle = 90\n\
             vignette = 0\n\
             film_grain = off\n\
             lens_flares = false\n\
             panel_scale = 125\n\
             smooth_steering_ms = 140\n",
        );
        apply(&pairs, &mut unknown);
        assert!(unknown.is_empty(), "unexpected unknown keys: {unknown:?}");
        assert!((crate::population::crowd() - 0.75).abs() < 1e-6);
        assert!((crate::population::traffic() - 0.50).abs() < 1e-6);
        assert_eq!(crate::fov::view(crate::fov::View::ThirdOnFoot), 100);
        assert_eq!(crate::fov::view(crate::fov::View::ThirdVehicle), 110);
        assert_eq!(crate::fov::view(crate::fov::View::FirstOnFoot), 95);
        assert_eq!(crate::fov::view(crate::fov::View::FirstVehicle), 90);
        assert!(!crate::screenfx::vignette());
        assert!(!crate::screenfx::film_grain());
        assert!(!crate::screenfx::lens_flares());
        assert_eq!(crate::modules::gameinput::smooth_steering_ms(), 140);
        // Restore defaults so other tests observe clean state.
        crate::population::set_crowd(None);
        crate::population::set_traffic(None);
        crate::settings::set_draw_scale(None);
        crate::settings::set_frame_rate(None);
        crate::settings::set_motion_blur(None);
        crate::settings::set_motion_blur_scale(None);
        for v in [
            crate::fov::View::ThirdOnFoot,
            crate::fov::View::ThirdVehicle,
            crate::fov::View::FirstOnFoot,
            crate::fov::View::FirstVehicle,
        ] {
            crate::fov::set_view(v, 0);
        }
        crate::screenfx::set_vignette(true);
        crate::screenfx::set_film_grain(true);
        crate::screenfx::set_lens_flares(true);
        victory_gpu::overlay::ask_panel_scale(100);
        crate::modules::gameinput::set_smooth_steering_ms(0);
    }
}
