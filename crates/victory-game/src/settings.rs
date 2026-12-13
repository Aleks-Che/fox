//! Ported from VODKA / LarpCity (`crates/larp-game/src/settings.rs`, GPL-3.0-or-later).
//!
//! Lean definitions of the title's `0x6F8`-byte settings block used by the
//! `SettingsManager` hook (`crate::hooks::SettingsManager`):
//! - `DrawScale` (`lod_scale` `+0x524`, `grass_lod` `+0x518`, `small_cull_threshold` `+0x55C`)
//! - Title motion blur (`motion_blur` `+0x56C`, `motion_blur_limit` `+0x570`, `motion_blur_scale` `+0x574`)
//! - Title frame-rate cap (`frame_rate` `+0x660`)

/// The size of the title's settings block passed to `frame_settings_mgr_apply`
/// and `frame_settings_mgr_set`.
pub const BLOCK_SIZE: usize = 0x6F8;

/// Byte offsets within the `0x6F8` settings block.
pub const OFFSET_GRASS_LOD: usize = 0x518;
pub const OFFSET_LOD_SCALE: usize = 0x524;
pub const OFFSET_SMALL_CULL_THRESHOLD: usize = 0x55C;
pub const OFFSET_MOTION_BLUR: usize = 0x56C;
pub const OFFSET_MOTION_BLUR_LIMIT: usize = 0x570;
pub const OFFSET_MOTION_BLUR_SCALE: usize = 0x574;
pub const OFFSET_FRAME_RATE: usize = 0x660;

/// How a field in the settings block is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// One byte, `0` or `1`.
    Bool,
    U32,
    I32,
    F32,
}

impl Kind {
    /// Byte size of the stored field.
    pub const fn byte_len(self) -> usize {
        match self {
            Kind::Bool => 1,
            Kind::U32 | Kind::I32 | Kind::F32 => 4,
        }
    }
}

/// When a changed value reaches the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// Commits immediately via `frame_settings_mgr_set` -> pending block.
    Now,
    /// Commits at the next frame boundary via the title's clean renderer reset
    /// (`frame_settings_needs_restart_cmp`).
    Reset,
}

/// What a setting controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// A single field in the `0x6F8` settings block.
    Field { at: usize, kind: Kind },
    /// Composite draw-distance scale (`lod_scale`, `grass_lod`, inverse `small_cull_threshold`).
    DrawScale,
}

/// One offered choice for a setting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Choice {
    pub text: &'static str,
    pub value: f64,
}

/// Metadata for one `0x6F8` settings-block option.
#[derive(Debug, Clone, Copy)]
pub struct Setting {
    pub key: &'static str,
    pub label: &'static str,
    pub about: &'static str,
    pub target: Target,
    pub choices: &'static [Choice],
    pub when: When,
    pub env: Option<&'static str>,
}

const fn c(text: &'static str, value: f64) -> Choice {
    Choice { text, value }
}

const SWITCH: &[Choice] = &[c("off", 0.0), c("on", 1.0)];

pub const DRAW_SCALE_CHOICES: &[Choice] = &[
    c("20%", 0.20),
    c("30%", 0.30),
    c("40%", 0.40),
    c("50%", 0.50),
    c("60%", 0.60),
    c("70%", 0.70),
    c("80%", 0.80),
    c("90%", 0.90),
    c("100%", 1.0),
    c("125%", 1.25),
    c("150%", 1.50),
];

pub const SETTINGS: &[Setting] = &[
    Setting {
        key: "frame_rate",
        label: "Frame-rate cap",
        about: "Frames a second the title aims for (video.frameRateLimit at +0x660).",
        target: Target::Field {
            at: OFFSET_FRAME_RATE,
            kind: Kind::U32,
        },
        choices: &[c("20", 20.0), c("30", 30.0), c("40", 40.0), c("60", 60.0)],
        when: When::Now,
        env: Some("VICTORY_FRAME_RATE"),
    },
    Setting {
        key: "draw_scale",
        label: "Draw distance scale",
        about: "Scales lod_scale (+0x524), grass_lod (+0x518), and inverse small_cull_threshold (+0x55C) live.",
        target: Target::DrawScale,
        choices: DRAW_SCALE_CHOICES,
        when: When::Now,
        env: Some("VICTORY_DRAW_SCALE"),
    },
    Setting {
        key: "grass_lod",
        label: "Grass detail distance",
        about: "Distance scale of grass detail (+0x518).",
        target: Target::Field {
            at: OFFSET_GRASS_LOD,
            kind: Kind::F32,
        },
        choices: &[
            c("0.25", 0.25),
            c("0.5", 0.5),
            c("0.75", 0.75),
            c("1", 1.0),
            c("1.5", 1.5),
            c("2", 2.0),
            c("4", 4.0),
        ],
        when: When::Now,
        env: None,
    },
    Setting {
        key: "lod_scale",
        label: "Object detail distance",
        about: "Distance scale of object detail (+0x524).",
        target: Target::Field {
            at: OFFSET_LOD_SCALE,
            kind: Kind::F32,
        },
        choices: &[
            c("0.25", 0.25),
            c("0.5", 0.5),
            c("0.75", 0.75),
            c("1", 1.0),
            c("1.5", 1.5),
            c("2", 2.0),
            c("4", 4.0),
        ],
        when: When::Now,
        env: None,
    },
    Setting {
        key: "small_cull_threshold",
        label: "Small object cull size",
        about: "Size under which small objects are culled (+0x55C).",
        target: Target::Field {
            at: OFFSET_SMALL_CULL_THRESHOLD,
            kind: Kind::F32,
        },
        choices: &[
            c("0", 0.0),
            c("0.5", 0.5),
            c("1", 1.0),
            c("2", 2.0),
            c("4", 4.0),
        ],
        when: When::Now,
        env: None,
    },
    Setting {
        key: "motion_blur",
        label: "Motion blur",
        about: "Title-level motion blur enable (advancedGraphics.motionBlur at +0x56C).",
        target: Target::Field {
            at: OFFSET_MOTION_BLUR,
            kind: Kind::Bool,
        },
        choices: SWITCH,
        when: When::Reset,
        env: Some("VICTORY_MOTION_BLUR"),
    },
    Setting {
        key: "motion_blur_limit",
        label: "Motion blur limit",
        about: "Maximum motion blur length in pixels (+0x570, default 16).",
        target: Target::Field {
            at: OFFSET_MOTION_BLUR_LIMIT,
            kind: Kind::F32,
        },
        choices: &[
            c("4", 4.0),
            c("8", 8.0),
            c("12", 12.0),
            c("16", 16.0),
            c("24", 24.0),
            c("32", 32.0),
        ],
        when: When::Now,
        env: Some("VICTORY_MOTION_BLUR_LIMIT"),
    },
    Setting {
        key: "motion_blur_scale",
        label: "Motion blur scale",
        about: "Motion blur strength multiplier (+0x574, default 1.0).",
        target: Target::Field {
            at: OFFSET_MOTION_BLUR_SCALE,
            kind: Kind::F32,
        },
        choices: &[
            c("0.25", 0.25),
            c("0.5", 0.5),
            c("0.75", 0.75),
            c("1", 1.0),
            c("1.5", 1.5),
            c("2", 2.0),
        ],
        when: When::Now,
        env: Some("VICTORY_MOTION_BLUR_SCALE"),
    },
];

/// Looks up a setting definition by its key.
pub fn by_key(key: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|s| s.key == key)
}

/// Reads a typed field from a `0x6F8`-byte settings block.
pub fn read_field(block: &[u8; BLOCK_SIZE], at: usize, kind: Kind) -> f64 {
    match kind {
        Kind::Bool => f64::from(u8::from(block[at] != 0)),
        Kind::U32 => f64::from(u32::from_le_bytes(block[at..at + 4].try_into().unwrap())),
        Kind::I32 => f64::from(i32::from_le_bytes(block[at..at + 4].try_into().unwrap())),
        Kind::F32 => f64::from(f32::from_le_bytes(block[at..at + 4].try_into().unwrap())),
    }
}

/// Writes a typed field into a `0x6F8`-byte settings block.
pub fn write_field(block: &mut [u8; BLOCK_SIZE], at: usize, kind: Kind, value: f64) {
    match kind {
        Kind::Bool => block[at] = u8::from(value != 0.0),
        Kind::U32 => block[at..at + 4].copy_from_slice(&(value.round() as u32).to_le_bytes()),
        Kind::I32 => block[at..at + 4].copy_from_slice(&(value.round() as i32).to_le_bytes()),
        Kind::F32 => block[at..at + 4].copy_from_slice(&(value as f32).to_le_bytes()),
    }
}

/// Computes the scaled `(lod_scale, grass_lod, small_cull_threshold)` values
/// relative to captured title defaults for `scale` (`0.20..=1.50`), matching
/// VODKA's `DrawScale` semantics.
pub fn compute_draw_scale(
    base_lod: f32,
    base_grass: f32,
    base_cull: f32,
    scale: f32,
) -> (f32, f32, f32) {
    let lod = if base_lod > 0.0 {
        (base_lod * scale).clamp(0.15, 4.0)
    } else {
        base_lod
    };
    let grass = if base_grass > 0.0 {
        (base_grass * scale).clamp(0.10, 4.0)
    } else {
        base_grass
    };
    let cull = if scale < 1.0 {
        if base_cull > 0.0 {
            (base_cull / scale).min(4.0)
        } else {
            ((1.0 - scale) * 2.5).clamp(0.0, 4.0)
        }
    } else {
        base_cull
    };
    (lod, grass, cull)
}

/// Applies `compute_draw_scale` directly into a `0x6F8` settings block.
pub fn apply_draw_scale(
    block: &mut [u8; BLOCK_SIZE],
    base_lod: f32,
    base_grass: f32,
    base_cull: f32,
    scale: f32,
) {
    let (lod, grass, cull) = compute_draw_scale(base_lod, base_grass, base_cull, scale);
    write_field(block, OFFSET_LOD_SCALE, Kind::F32, f64::from(lod));
    write_field(block, OFFSET_GRASS_LOD, Kind::F32, f64::from(grass));
    write_field(
        block,
        OFFSET_SMALL_CULL_THRESHOLD,
        Kind::F32,
        f64::from(cull),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_field_offsets_fit_within_settings_block() {
        for s in SETTINGS {
            if let Target::Field { at, kind } = s.target {
                assert!(
                    at + kind.byte_len() <= BLOCK_SIZE,
                    "{} at {at:#x} exceeds BLOCK_SIZE",
                    s.key
                );
            }
        }
    }

    #[test]
    fn read_write_and_draw_scale_round_trip() {
        let mut block = [0u8; BLOCK_SIZE];
        write_field(&mut block, OFFSET_FRAME_RATE, Kind::U32, 60.0);
        write_field(&mut block, OFFSET_MOTION_BLUR, Kind::Bool, 1.0);
        write_field(&mut block, OFFSET_MOTION_BLUR_LIMIT, Kind::F32, 16.0);
        write_field(&mut block, OFFSET_MOTION_BLUR_SCALE, Kind::F32, 0.75);
        assert_eq!(read_field(&block, OFFSET_FRAME_RATE, Kind::U32), 60.0);
        assert_eq!(read_field(&block, OFFSET_MOTION_BLUR, Kind::Bool), 1.0);
        assert_eq!(read_field(&block, OFFSET_MOTION_BLUR_LIMIT, Kind::F32), 16.0);
        assert_eq!(read_field(&block, OFFSET_MOTION_BLUR_SCALE, Kind::F32), 0.75);

        apply_draw_scale(&mut block, 1.0, 1.0, 0.0, 0.5);
        assert_eq!(read_field(&block, OFFSET_LOD_SCALE, Kind::F32), 0.5);
        assert_eq!(read_field(&block, OFFSET_GRASS_LOD, Kind::F32), 0.5);
        assert_eq!(
            read_field(&block, OFFSET_SMALL_CULL_THRESHOLD, Kind::F32),
            1.25
        );

        apply_draw_scale(&mut block, 1.0, 1.0, 0.5, 1.25);
        assert_eq!(read_field(&block, OFFSET_LOD_SCALE, Kind::F32), 1.25);
        assert_eq!(read_field(&block, OFFSET_GRASS_LOD, Kind::F32), 1.25);
        assert_eq!(
            read_field(&block, OFFSET_SMALL_CULL_THRESHOLD, Kind::F32),
            0.5
        );
    }
}
