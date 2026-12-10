//! The launcher side of the live settings channel: a small `live.toml` beside
//! `victory.exe` that a running title reads about twice a second
//! (`victory_hle::live`). Written atomically (a temporary file, then renamed),
//! so the title never reads half a file.
//!
//! Only settings whose effect is live go in here. The texture-detail slider is
//! the first; everything else the launcher changes is applied at launch.

use std::path::Path;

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

/// Writes the live file with `texture_detail` (0..=2 levels below the title's
/// choice) and keeps any other key the file already carries.
pub fn write_texture_detail(victory_dir: &Path, levels: u32) -> Result<(), String> {
    let mut pairs = read(victory_dir);
    pairs.retain(|(key, _)| key != "texture_detail");
    pairs.push(("texture_detail".to_owned(), levels.min(2).to_string()));
    let mut text = String::from("# Live settings; a running victory.exe reads this file.\n");
    for (key, value) in &pairs {
        text.push_str(&format!("{key} = {value}\n"));
    }
    let target = live_file(victory_dir);
    let temp = target.with_extension("toml.tmp");
    std::fs::write(&temp, text).map_err(|e| format!("{}: {e}", temp.display()))?;
    std::fs::rename(&temp, &target).map_err(|e| format!("{}: {e}", target.display()))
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
        assert_eq!(read(&dir), vec![("texture_detail".to_owned(), "2".to_owned())]);
        // A second write replaces the value, and clamps.
        write_texture_detail(&dir, 9).unwrap();
        assert_eq!(read(&dir), vec![("texture_detail".to_owned(), "2".to_owned())]);
        write_texture_detail(&dir, 1).unwrap();
        assert_eq!(read(&dir), vec![("texture_detail".to_owned(), "1".to_owned())]);
        // Another key survives.
        std::fs::write(
            live_file(&dir),
            "texture_detail = 1\nother = x\n",
        )
        .unwrap();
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

    fn target_temp(dir: &Path) -> std::path::PathBuf {
        live_file(dir).with_extension("toml.tmp")
    }
}
