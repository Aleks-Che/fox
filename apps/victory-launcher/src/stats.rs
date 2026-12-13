//! Read-only reader for `<data_dir>\7952987A\{playtime.txt, achievements.txt}`
//! written by `victory-hle` (`playtime.rs` & `achievements.rs`).
//!
//! Ported from LarpCity / larp-main format specifications (GPL-3.0-or-later).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::crash_diag::TITLE_ID;

/// Aggregated offline title statistics read from `<data_dir>\7952987A\`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TitleStats {
    /// Total elapsed seconds from `playtime.txt`, when the file exists and parses.
    pub playtime_secs: Option<u64>,
    /// Number of achievements at 100% completion.
    pub achievements_unlocked: usize,
    /// Total distinct achievement IDs recorded in `achievements.txt`.
    pub achievements_total: usize,
}

impl TitleStats {
    /// Formats a compact Russian status line when at least one stat is available,
    /// e.g. `"Время в игре: 3 ч 15 м · Достижения: 4/12"`.
    pub fn format_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(secs) = self.playtime_secs {
            let total_mins = secs / 60;
            let hours = total_mins / 60;
            let mins = total_mins % 60;
            parts.push(format!("Время в игре: {hours} ч {mins} м"));
        }
        if self.achievements_total > 0 {
            parts.push(format!(
                "Достижения: {}/{}",
                self.achievements_unlocked, self.achievements_total
            ));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]));
        return char::decode_utf16(units)
            .map(|r| r.unwrap_or('\u{FFFD}'))
            .collect();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units = rest
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]));
        return char::decode_utf16(units)
            .map(|r| r.unwrap_or('\u{FFFD}'))
            .collect();
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(body).into_owned()
}

/// Parses `playtime.txt` contents (total elapsed seconds).
pub fn parse_playtime(text: &str) -> Option<u64> {
    text.trim_start_matches('\u{FEFF}').trim().parse::<u64>().ok()
}

/// Parses `achievements.txt` contents (`<id>\t<percent>` lines, `#` comments
/// ignored), returning `(unlocked_100pct, total_tracked)`.
pub fn parse_achievements(text: &str) -> (usize, usize) {
    let mut progress: BTreeMap<u32, u8> = BTreeMap::new();
    for line in text.trim_start_matches('\u{FEFF}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let (Some(id), Some(pct), None) = (
            fields.next().and_then(|t| t.parse::<u32>().ok()),
            fields.next().and_then(|t| t.parse::<u32>().ok()),
            fields.next(),
        ) else {
            continue;
        };
        let clamped = pct.min(100) as u8;
        let entry = progress.entry(id).or_insert(0);
        if clamped > *entry {
            *entry = clamped;
        }
    }
    let total = progress.len();
    let unlocked = progress.values().filter(|&&p| p >= 100).count();
    (unlocked, total)
}

/// Reads `<data_dir>\7952987A\{playtime.txt, achievements.txt}` best-effort.
pub fn read_title_stats(data_dir: &Path) -> TitleStats {
    let title_dir = data_dir.join(TITLE_ID);
    let playtime_secs = fs::read(title_dir.join("playtime.txt"))
        .ok()
        .map(|b| decode_text(&b))
        .and_then(|s| parse_playtime(&s));
    let (achievements_unlocked, achievements_total) = fs::read(title_dir.join("achievements.txt"))
        .ok()
        .map(|b| decode_text(&b))
        .map_or((0, 0), |s| parse_achievements(&s));
    TitleStats {
        playtime_secs,
        achievements_unlocked,
        achievements_total,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_playtime_and_achievements_including_boms_and_duplicates() {
        assert_eq!(parse_playtime("  5430\r\n"), Some(5430));
        assert_eq!(parse_playtime("\u{FEFF}120\n"), Some(120));
        assert_eq!(parse_playtime("not-a-number"), None);

        let ach = "\
            # victory achievement progress: <id>\\t<percent>\n\
            1\t100\n\
            2 50\n\
            2\t100\n\
            3\t40\n\
            bad line here\n\
            4\t250\n";
        assert_eq!(parse_achievements(ach), (3, 4));
    }

    #[test]
    fn reads_title_stats_from_disk_and_formats_russian_summary() {
        let dir = std::env::temp_dir().join(format!("victory-stats-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let title = dir.join(TITLE_ID);
        fs::create_dir_all(&title).unwrap();

        assert_eq!(read_title_stats(&dir).format_summary(), None);

        fs::write(title.join("playtime.txt"), "7500\n").unwrap();
        assert_eq!(
            read_title_stats(&dir).format_summary().as_deref(),
            Some("Время в игре: 2 ч 5 м")
        );

        fs::write(
            title.join("achievements.txt"),
            "# header\n10\t100\n11\t60\n12\t100\n",
        )
        .unwrap();
        assert_eq!(
            read_title_stats(&dir).format_summary().as_deref(),
            Some("Время в игре: 2 ч 5 м · Достижения: 2/3")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
