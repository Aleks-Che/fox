//! A small in-game frame-rate overlay, copied into the presented image.

use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::{Host, HostList};

const EVERY: Duration = Duration::from_millis(500);
const GLYPH: (u32, u32) = (5, 7);
const CELL: (u32, u32) = (6, 9);
const COLUMNS: u32 = 14;
const LINES: u32 = 2;
const RIM: u32 = 3;
const UPLOADS: usize = 4;

#[rustfmt::skip]
const fn glyph(c: u8) -> [u8; 7] {
    match c {
        b'0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        b'1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        b'2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        b'3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        b'4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        b'5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        b'6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        b'7' => [0b11111, 0b00001, 0b00010, 0b00010, 0b00100, 0b00100, 0b00100],
        b'8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        b'9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        b'A' => [0b00100, 0b01010, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001],
        b'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        b'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        b'G' => [0b01111, 0b10000, 0b10000, 0b10011, 0b10001, 0b10001, 0b01111],
        b'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        b'N' => [0b10001, 0b11001, 0b11001, 0b10101, 0b10011, 0b10011, 0b10001],
        b'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        b'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        b'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        b'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        b' ' => [0; 7],
        _ => [0b11111, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11111],
    }
}

fn size(scale: u32) -> (u32, u32) {
    (
        (COLUMNS * CELL.0 + 2 * RIM) * scale,
        (LINES * CELL.1 + 2 * RIM) * scale,
    )
}

fn scale(height: u32) -> u32 {
    (height / 540).max(1)
}

fn colours(format: DXGI_FORMAT) -> Option<[&'static [u8]; 2]> {
    Some(match format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM => [&[0, 0, 0, 0xFF], &[0xFF; 4]],
        DXGI_FORMAT_R10G10B10A2_UNORM => [&[0, 0, 0, 0xC0], &[0xFF; 4]],
        DXGI_FORMAT_R16G16B16A16_FLOAT => [
            &[0, 0, 0, 0, 0, 0, 0, 0x3C],
            &[0, 0x3C, 0, 0x3C, 0, 0x3C, 0, 0x3C],
        ],
        _ => return None,
    })
}

fn painted(lines: &[String], scale: u32, colours: [&[u8]; 2], pitch: usize) -> Vec<u8> {
    let (width, height) = size(scale);
    let pixel_bytes = colours[0].len();
    let mut out = vec![0; pitch * height as usize];
    for y in 0..height / scale {
        let inside_y = y.checked_sub(RIM);
        for x in 0..width / scale {
            let lit = match (x.checked_sub(RIM), inside_y) {
                (Some(x), Some(y))
                    if x % CELL.0 < GLYPH.0 && y % CELL.1 < GLYPH.1 && x / CELL.0 < COLUMNS =>
                {
                    let line = (y / CELL.1) as usize;
                    lines
                        .get(line)
                        .and_then(|text| text.as_bytes().get((x / CELL.0) as usize))
                        .is_some_and(|c| {
                            (glyph(c.to_ascii_uppercase())[(y % CELL.1) as usize]
                                >> (GLYPH.0 - 1 - x % CELL.0))
                                & 1
                                != 0
                        })
                }
                _ => false,
            };
            let color = colours[usize::from(lit)];
            let row = pitch * (y * scale) as usize;
            for sy in 0..scale as usize {
                for sx in 0..scale as usize {
                    let at = row + sy * pitch + ((x * scale) as usize + sx) * pixel_bytes;
                    out[at..at + pixel_bytes].copy_from_slice(color);
                }
            }
        }
    }
    out
}

struct Buffers {
    format: DXGI_FORMAT,
    scale: u32,
    pitch: u32,
    uploads: Vec<(
        windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        *mut u8,
    )>,
    turn: usize,
}

// SAFETY: mapped upload resources are only written while the presenter lock
// is held; each upload slot is reused after several hundred milliseconds.
unsafe impl Send for Buffers {}

impl Buffers {
    fn new(host: &Host, format: DXGI_FORMAT, scale: u32) -> Option<Self> {
        let (width, height) = size(scale);
        let pixel_bytes = colours(format)?[0].len() as u32;
        let pitch = (width * pixel_bytes).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let uploads = (0..UPLOADS)
            .map(|_| host.upload_buffer(bytes))
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            format,
            scale,
            pitch,
            uploads,
            turn: 0,
        })
    }

    fn write(&mut self, lines: &[String]) {
        let Some(colours) = colours(self.format) else {
            return;
        };
        let picture = painted(lines, self.scale, colours, self.pitch as usize);
        self.turn = (self.turn + 1) % UPLOADS;
        // SAFETY: this upload slot is not used by the GPU after its rotation.
        unsafe {
            std::ptr::copy_nonoverlapping(
                picture.as_ptr(),
                self.uploads[self.turn].1,
                picture.len(),
            )
        };
    }
}

pub(super) struct Overlay {
    last: Instant,
    frames: u32,
    generated: Option<(u64, Instant)>,
    lines: Vec<String>,
    changed: bool,
    buffers: Option<Buffers>,
    failed: bool,
    /// Buffers of an earlier format or scale, with the draw they were let go
    /// at: lists still in flight may read them, so they go [`RETIRE_AFTER`]
    /// draws later (they were forgotten, four leaked at every change).
    retired: Vec<(u64, Buffers)>,
    draws: u64,
}

/// Draws after which buffers of an earlier format or scale are let go: more
/// than the presents that can be in flight.
const RETIRE_AFTER: u64 = 16;

/// The counter is shown with the launcher's "Statistics on screen" row only
/// (`VICTORY_FPS_OVERLAY=1`, or `VICTORY_PANEL=1`, which that row sets); off
/// by default, so nothing is drawn over the picture unasked.
fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_FPS_OVERLAY") || crate::switch::on("VICTORY_PANEL"))
}

impl Overlay {
    pub(super) fn new() -> Self {
        Self {
            last: Instant::now(),
            frames: 0,
            generated: None,
            lines: vec!["NATIVE   0 FPS".to_owned()],
            changed: true,
            buffers: None,
            failed: false,
            retired: Vec::new(),
            draws: 0,
        }
    }

    pub(super) fn frame(&mut self, generated_total: Option<u64>) {
        if !on() {
            return;
        }
        self.frames += 1;
        let now = Instant::now();
        if let Some(total) = generated_total {
            self.generated.get_or_insert((total, now));
        } else {
            self.generated = None;
        }
        let elapsed = now - self.last;
        if elapsed < EVERY {
            return;
        }
        let native_fps = f64::from(self.frames) / elapsed.as_secs_f64();
        let generated_fps = generated_total.and_then(|total| {
            self.generated.replace((total, now)).map(|(before, at)| {
                (total.saturating_sub(before) as f64) / (now - at).as_secs_f64()
            })
        });
        self.lines.clear();
        self.lines.push(format!(
            "NATIVE {:>3} FPS",
            native_fps.round().clamp(0.0, 999.0) as u32
        ));
        if let Some(generated_fps) = generated_fps {
            let shown_fps = native_fps + generated_fps;
            self.lines.push(format!(
                "FG {:>3} FPS",
                shown_fps.round().clamp(0.0, 999.0) as u32
            ));
        }
        self.changed = true;
        self.frames = 0;
        self.last = now;
    }

    pub(super) fn draw(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
    ) {
        if self.failed || !on() {
            return;
        }
        self.draws += 1;
        let now = self.draws;
        self.retired.retain(|(at, _)| now < at + RETIRE_AFTER);
        let scale = scale(height);
        if self
            .buffers
            .as_ref()
            .is_none_or(|b| (b.format, b.scale) != (format, scale))
        {
            if let Some(buffers) = self.buffers.take() {
                self.retired.push((self.draws, buffers));
            }
            if colours(format).is_none() {
                tracing::warn!(format = format.0, "the FPS counter cannot draw into this display format: not shown");
                self.failed = true;
                return;
            }
            self.buffers = Buffers::new(host, format, scale);
            if self.buffers.is_none() {
                tracing::warn!(format = format.0, "could not allocate the FPS counter's upload buffers: not shown");
                self.failed = true;
                return;
            }
            self.changed = true;
        }
        let Some(buffers) = &mut self.buffers else {
            return;
        };
        if self.changed {
            buffers.write(&self.lines);
            self.changed = false;
        }
        let (overlay_width, _) = size(scale);
        let overlay_height = (2 * RIM + self.lines.len() as u32 * CELL.1) * scale;
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: the location borrows the upload resource; its owner
            // remains in `buffers` for the whole submission.
            pResource: unsafe { std::mem::transmute_copy(&buffers.uploads[buffers.turn].0) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: format,
                        Width: overlay_width,
                        Height: size(scale).1,
                        Depth: 1,
                        RowPitch: buffers.pitch,
                    },
                },
            },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: `back` remains owned by the caller through submission.
            pResource: unsafe { std::mem::transmute_copy(back) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let part = D3D12_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: overlay_width.min(width),
            bottom: overlay_height.min(height),
            back: 1,
        };
        // The statistics panel takes the top left corner: with it shown the
        // counter goes to the top right (it drew over the panel's lines).
        let x = if super::panel::shown_now() { width.saturating_sub(overlay_width) } else { 0 };
        // SAFETY: the upload buffer holds a correctly pitched footprint and
        // the destination is in COPY_DEST for this presentation.
        unsafe {
            list.list
                .CopyTextureRegion(&to, x, 0, 0, &from, Some(&part))
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fps_overlay_text_fits_its_box_and_uses_supported_glyphs() {
        for line in ["NATIVE 999 FPS", "FG 999 FPS"] {
            assert!(line.len() <= COLUMNS as usize);
            assert!(
                line.bytes()
                    .all(|c| c == b' ' || !glyph(c).iter().all(|row| *row == 0))
            );
        }
        let lines = ["NATIVE 999 FPS".to_owned(), "FG 999 FPS".to_owned()];
        let (width, height) = size(1);
        assert_eq!(
            painted(
                &lines,
                1,
                colours(DXGI_FORMAT_R8G8B8A8_UNORM).unwrap(),
                width as usize * 4
            )
            .len(),
            width as usize * height as usize * 4
        );
    }
}
