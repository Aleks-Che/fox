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
             motion_blur_scale = 0.5\n",
        );
        apply(&pairs, &mut unknown);
        assert!(unknown.is_empty(), "unexpected unknown keys: {unknown:?}");
        assert!((crate::population::crowd() - 0.75).abs() < 1e-6);
        assert!((crate::population::traffic() - 0.50).abs() < 1e-6);
        // Restore defaults so other tests observe clean state.
        crate::population::set_crowd(None);
        crate::population::set_traffic(None);
        crate::settings::set_draw_scale(None);
        crate::settings::set_frame_rate(None);
        crate::settings::set_motion_blur(None);
        crate::settings::set_motion_blur_scale(None);
    }
}
