//! The launcher side of the live settings channel: a small `live.toml` beside
//! `victory.exe` that a running title reads about twice a second
//! (`victory_hle::live`). Written atomically (a temporary file, then renamed),
//! so the title never reads half a file.
//!
//! Supported live keys (matching `crates/victory-hle/src/live.rs`):
//! - `texture_detail`: `0..=2`
//! - `draw_scale`: `20%..=150%` or `default`
//! - `crowd_density`: `0%..=150%`
//! - `traffic_density`: `0%..=150%`
//! - `frame_rate`: `20|30|40|60` (or `1..=1000`) or `default`
//! - `motion_blur`: `0|1`
//! - `motion_blur_scale`: `0.25..=2.0` or `default`

use std::path::Path;

/// All live-adjustable settings pushed from the launcher into `live.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSettings {
    pub texture_detail: u32,
    pub draw_scale_pct: u32,
    pub crowd_density_pct: u32,
    pub traffic_density_pct: u32,
    pub frame_rate: u32,
    pub motion_blur: bool,
    pub motion_blur_scale_pct: u32,
}

impl Default for LiveSettings {
    fn default() -> Self {
        Self {
            texture_detail: 0,
            draw_scale_pct: 100,
            crowd_density_pct: 100,
            traffic_density_pct: 100,
            frame_rate: 0,
            motion_blur: true,
            motion_blur_scale_pct: 100,
        }
    }
}

/// The file a running title reads, beside its executable.
pub fn live_file(victory_dir: &Path) -> std::path::PathBuf {
    victory_dir.join("live.toml")
}

/// What the live file says now, as `(key, value)` pairs; a missing or
/// unreadable file has none.
pub fn read(victory_dir: &Path) -> Vec<(String, String)> {
    let Ok(text) = std::fs::read_to_string(live_file(victory_dir)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let line = line.split('#').next().unwrap_or_default().trim();
            let (key, value) = line.split_once('=')?;
            let (key, value) = (key.trim(), value.trim());
            (!key.is_empty()).then(|| (key.to_owned(), value.to_owned()))
        })
        .collect()
}

fn write_pairs_atomic(victory_dir: &Path, pairs: &[(String, String)]) -> Result<(), String> {
    let mut text = String::from("# Live settings; a running victory.exe reads this file.\n");
    for (key, value) in pairs {
        text.push_str(&format!("{key} = {value}\n"));
    }
    let target = live_file(victory_dir);
    let temp = target.with_extension("toml.tmp");
    std::fs::write(&temp, text).map_err(|e| format!("{}: {e}", temp.display()))?;
    std::fs::rename(&temp, &target).map_err(|e| format!("{}: {e}", target.display()))
}

/// Writes the live file with `texture_detail` (0..=2 levels below the title's
/// choice) and keeps any other key the file already carries.
pub fn write_texture_detail(victory_dir: &Path, levels: u32) -> Result<(), String> {
    let mut pairs = read(victory_dir);
    pairs.retain(|(key, _)| key != "texture_detail");
    pairs.push(("texture_detail".to_owned(), levels.min(2).to_string()));
    write_pairs_atomic(victory_dir, &pairs)
}

fn format_motion_blur_scale(pct: u32) -> String {
    let clamped = pct.clamp(25, 200);
    if clamped == 100 {
        "default".to_owned()
    } else {
        let val = clamped as f32 / 100.0;
        let s = format!("{val:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// Atomically writes all 7 live settings (`texture_detail`, `draw_scale`,
/// `crowd_density`, `traffic_density`, `frame_rate`, `motion_blur`,
/// `motion_blur_scale`) while preserving any unrecognized custom keys in
/// `live.toml`.
pub fn write_all(victory_dir: &Path, s: &LiveSettings) -> Result<(), String> {
    const MANAGED: &[&str] = &[
        "texture_detail",
        "draw_scale",
        "crowd_density",
        "traffic_density",
        "frame_rate",
        "motion_blur",
        "motion_blur_scale",
    ];
    let mut pairs = read(victory_dir);
    pairs.retain(|(key, _)| !MANAGED.contains(&key.as_str()));

    let draw_pct = s.draw_scale_pct.clamp(20, 150);
    let draw_val = if draw_pct == 100 {
        "default".to_owned()
    } else {
        format!("{draw_pct}%")
    };
    let crowd_val = format!("{}%", s.crowd_density_pct.clamp(0, 150));
    let traffic_val = format!("{}%", s.traffic_density_pct.clamp(0, 150));
    let fps_val = if s.frame_rate == 0 {
        "default".to_owned()
    } else {
        s.frame_rate.clamp(1, 1000).to_string()
    };
    let blur_val = if s.motion_blur { "1" } else { "0" }.to_owned();
    let blur_scale_val = format_motion_blur_scale(s.motion_blur_scale_pct);

    pairs.push(("texture_detail".to_owned(), s.texture_detail.min(2).to_string()));
    pairs.push(("draw_scale".to_owned(), draw_val));
    pairs.push(("crowd_density".to_owned(), crowd_val));
    pairs.push(("traffic_density".to_owned(), traffic_val));
    pairs.push(("frame_rate".to_owned(), fps_val));
    pairs.push(("motion_blur".to_owned(), blur_val));
    pairs.push(("motion_blur_scale".to_owned(), blur_scale_val));

    write_pairs_atomic(victory_dir, &pairs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writing_replaces_the_key_and_keeps_the_others() {
        let dir = std::env::temp_dir().join(format!("victory-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read(&dir).is_empty());
        write_texture_detail(&dir, 2).unwrap();
        assert_eq!(
            read(&dir),
            vec![("texture_detail".to_owned(), "2".to_owned())]
        );
        // A second write replaces the value, and clamps.
        write_texture_detail(&dir, 9).unwrap();
        assert_eq!(
            read(&dir),
            vec![("texture_detail".to_owned(), "2".to_owned())]
        );
        write_texture_detail(&dir, 1).unwrap();
        assert_eq!(
            read(&dir),
            vec![("texture_detail".to_owned(), "1".to_owned())]
        );
        // Another key survives.
        std::fs::write(live_file(&dir), "texture_detail = 1\nother = x\n").unwrap();
        write_texture_detail(&dir, 0).unwrap();
        assert_eq!(
            read(&dir),
            vec![
                ("other".to_owned(), "x".to_owned()),
                ("texture_detail".to_owned(), "0".to_owned()),
            ]
        );
        // The temporary file is gone after the rename.
        assert!(!target_temp(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_all_emits_all_seven_live_keys_and_preserves_custom_keys() {
        let dir = std::env::temp_dir().join(format!("victory-live-all-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(live_file(&dir), "custom_key = keep_me\ndraw_scale = 50%\n").unwrap();

        let settings = LiveSettings {
            texture_detail: 1,
            draw_scale_pct: 75,
            crowd_density_pct: 50,
            traffic_density_pct: 125,
            frame_rate: 40,
            motion_blur: false,
            motion_blur_scale_pct: 50,
        };
        write_all(&dir, &settings).unwrap();
        let pairs = read(&dir);
        assert_eq!(
            pairs,
            vec![
                ("custom_key".to_owned(), "keep_me".to_owned()),
                ("texture_detail".to_owned(), "1".to_owned()),
                ("draw_scale".to_owned(), "75%".to_owned()),
                ("crowd_density".to_owned(), "50%".to_owned()),
                ("traffic_density".to_owned(), "125%".to_owned()),
                ("frame_rate".to_owned(), "40".to_owned()),
                ("motion_blur".to_owned(), "0".to_owned()),
                ("motion_blur_scale".to_owned(), "0.5".to_owned()),
            ]
        );

        // Defaults write canonical values (`default` for draw_scale / frame_rate / motion_blur_scale).
        write_all(&dir, &LiveSettings::default()).unwrap();
        let pairs = read(&dir);
        assert!(pairs.contains(&("draw_scale".to_owned(), "default".to_owned())));
        assert!(pairs.contains(&("frame_rate".to_owned(), "default".to_owned())));
        assert!(pairs.contains(&("motion_blur".to_owned(), "1".to_owned())));
        assert!(pairs.contains(&("motion_blur_scale".to_owned(), "default".to_owned())));
        assert!(!target_temp(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn target_temp(dir: &Path) -> std::path::PathBuf {
        live_file(dir).with_extension("toml.tmp")
    }
}
