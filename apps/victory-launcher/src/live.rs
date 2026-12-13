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
//! - `fov_third_on_foot`: `default` or `80..=120`
//! - `fov_third_vehicle`: `default` or `80..=120`
//! - `fov_first_on_foot`: `default` or `80..=120`
//! - `fov_first_vehicle`: `default` or `80..=120`
//! - `vignette`: `0|1`
//! - `film_grain`: `0|1`
//! - `lens_flares`: `0|1`
//! - `panel_scale`: `75..=200`
//! - `smooth_steering_ms`: `0` or `30..=500`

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
    pub fov_third_on_foot: u32,
    pub fov_third_vehicle: u32,
    pub fov_first_on_foot: u32,
    pub fov_first_vehicle: u32,
    pub vignette: bool,
    pub film_grain: bool,
    pub lens_flares: bool,
    pub panel_scale: u32,
    pub smooth_steering_ms: u32,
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
            fov_third_on_foot: 0,
            fov_third_vehicle: 0,
            fov_first_on_foot: 0,
            fov_first_vehicle: 0,
            vignette: true,
            film_grain: true,
            lens_flares: true,
            panel_scale: 100,
            smooth_steering_ms: 0,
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
#[allow(dead_code)]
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

fn format_fov_deg(deg: u32) -> String {
    if (80..=120).contains(&deg) {
        deg.to_string()
    } else {
        "default".to_owned()
    }
}

fn format_bool_01(v: bool) -> String {
    if v { "1" } else { "0" }.to_owned()
}

fn format_smooth_steering(ms: u32) -> String {
    if ms == 0 {
        "0".to_owned()
    } else {
        ms.clamp(30, 500).to_string()
    }
}

/// Atomically writes all 16 managed live settings while preserving any
/// unrecognized custom keys in `live.toml`.
pub fn write_all(victory_dir: &Path, s: &LiveSettings) -> Result<(), String> {
    const MANAGED: &[&str] = &[
        "texture_detail",
        "draw_scale",
        "crowd_density",
        "traffic_density",
        "frame_rate",
        "motion_blur",
        "motion_blur_scale",
        "fov_third_on_foot",
        "fov_third_vehicle",
        "fov_first_on_foot",
        "fov_first_vehicle",
        "vignette",
        "film_grain",
        "lens_flares",
        "panel_scale",
        "smooth_steering_ms",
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

    pairs.push(("texture_detail".to_owned(), s.texture_detail.min(2).to_string()));
    pairs.push(("draw_scale".to_owned(), draw_val));
    pairs.push(("crowd_density".to_owned(), crowd_val));
    pairs.push(("traffic_density".to_owned(), traffic_val));
    pairs.push(("frame_rate".to_owned(), fps_val));
    pairs.push(("motion_blur".to_owned(), format_bool_01(s.motion_blur)));
    pairs.push((
        "motion_blur_scale".to_owned(),
        format_motion_blur_scale(s.motion_blur_scale_pct),
    ));
    pairs.push(("fov_third_on_foot".to_owned(), format_fov_deg(s.fov_third_on_foot)));
    pairs.push(("fov_third_vehicle".to_owned(), format_fov_deg(s.fov_third_vehicle)));
    pairs.push(("fov_first_on_foot".to_owned(), format_fov_deg(s.fov_first_on_foot)));
    pairs.push(("fov_first_vehicle".to_owned(), format_fov_deg(s.fov_first_vehicle)));
    pairs.push(("vignette".to_owned(), format_bool_01(s.vignette)));
    pairs.push(("film_grain".to_owned(), format_bool_01(s.film_grain)));
    pairs.push(("lens_flares".to_owned(), format_bool_01(s.lens_flares)));
    pairs.push((
        "panel_scale".to_owned(),
        s.panel_scale.clamp(75, 200).to_string(),
    ));
    pairs.push((
        "smooth_steering_ms".to_owned(),
        format_smooth_steering(s.smooth_steering_ms),
    ));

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
    fn write_all_emits_all_sixteen_live_keys_and_preserves_custom_keys() {
        let dir = std::env::temp_dir().join(format!("victory-live-all-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            live_file(&dir),
            "custom_key = keep_me\ndraw_scale = 50%\nfov_third_on_foot = 85\n",
        )
        .unwrap();

        let settings = LiveSettings {
            texture_detail: 1,
            draw_scale_pct: 75,
            crowd_density_pct: 50,
            traffic_density_pct: 125,
            frame_rate: 40,
            motion_blur: false,
            motion_blur_scale_pct: 50,
            fov_third_on_foot: 100,
            fov_third_vehicle: 110,
            fov_first_on_foot: 95,
            fov_first_vehicle: 90,
            vignette: false,
            film_grain: false,
            lens_flares: false,
            panel_scale: 150,
            smooth_steering_ms: 160,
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
                ("fov_third_on_foot".to_owned(), "100".to_owned()),
                ("fov_third_vehicle".to_owned(), "110".to_owned()),
                ("fov_first_on_foot".to_owned(), "95".to_owned()),
                ("fov_first_vehicle".to_owned(), "90".to_owned()),
                ("vignette".to_owned(), "0".to_owned()),
                ("film_grain".to_owned(), "0".to_owned()),
                ("lens_flares".to_owned(), "0".to_owned()),
                ("panel_scale".to_owned(), "150".to_owned()),
                ("smooth_steering_ms".to_owned(), "160".to_owned()),
            ]
        );

        // Defaults write canonical values.
        write_all(&dir, &LiveSettings::default()).unwrap();
        let pairs = read(&dir);
        assert!(pairs.contains(&("draw_scale".to_owned(), "default".to_owned())));
        assert!(pairs.contains(&("frame_rate".to_owned(), "default".to_owned())));
        assert!(pairs.contains(&("motion_blur".to_owned(), "1".to_owned())));
        assert!(pairs.contains(&("motion_blur_scale".to_owned(), "default".to_owned())));
        assert!(pairs.contains(&("fov_third_on_foot".to_owned(), "default".to_owned())));
        assert!(pairs.contains(&("fov_third_vehicle".to_owned(), "default".to_owned())));
        assert!(pairs.contains(&("fov_first_on_foot".to_owned(), "default".to_owned())));
        assert!(pairs.contains(&("fov_first_vehicle".to_owned(), "default".to_owned())));
        assert!(pairs.contains(&("vignette".to_owned(), "1".to_owned())));
        assert!(pairs.contains(&("film_grain".to_owned(), "1".to_owned())));
        assert!(pairs.contains(&("lens_flares".to_owned(), "1".to_owned())));
        assert!(pairs.contains(&("panel_scale".to_owned(), "100".to_owned())));
        assert!(pairs.contains(&("smooth_steering_ms".to_owned(), "0".to_owned())));
        assert!(!target_temp(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn target_temp(dir: &Path) -> std::path::PathBuf {
        live_file(dir).with_extension("toml.tmp")
    }
}
