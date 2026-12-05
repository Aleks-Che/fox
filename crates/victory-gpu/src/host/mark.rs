//! F8 while playing, with our window in front: a mark. The frame being presented is saved as a
//! picture (`%LOCALAPPDATA%\foxhound\marks\mark-<n>-f<frame>.png`, half size) and the log says
//! "MARK <n>" at that moment, so the lines around it tell what was happening. For test drives:
//! the player presses it at anything that looks wrong. F3 stays the statistics panel.
//! `VICTORY_MARK_KEY=0` turns the key off (for a keyboard mapping that wants F8).

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F8};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// Marks so far.
static MARKS: AtomicU64 = AtomicU64::new(0);

/// F8 went down since the last call, with one of our windows in front.
pub(super) fn pressed() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_MARK_KEY").is_none_or(|v| v != "0")) {
        return false;
    }
    static DOWN: AtomicBool = AtomicBool::new(false);
    // SAFETY: a plain query.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F8)) } < 0;
    if DOWN.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

fn folder() -> Option<&'static PathBuf> {
    static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOLDER
        .get_or_init(|| {
            let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("foxhound").join("marks");
            std::fs::create_dir_all(&dir).ok()?;
            Some(dir)
        })
        .as_ref()
}

/// A mark taken: its number and the frame's copy on its way.
pub(super) struct Taken {
    n: u64,
    buffer: ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
}

/// After [`pressed`]: the mark's line, and a copy of `texture` (in the copy-source state)
/// recorded into `list`.
pub(super) fn take(device: &ID3D12Device, list: &ID3D12GraphicsCommandList, texture: &ID3D12Resource, frame: u64) -> Option<Taken> {
    let n = MARKS.fetch_add(1, Ordering::Relaxed) + 1;
    tracing::warn!("MARK {n} (F8) at frame {frame}: the player marked this moment; the picture follows as mark-{n}-f{frame}.png in the marks folder");
    let (buffer, footprint) = read_back(device, list, texture)?;
    Some(Taken { n, buffer, footprint })
}

/// The list with `taken` went to the card as submission `flown` (0: it has run): saved on a
/// thread of its own once it has run.
pub(super) fn sent(taken: Taken, flown: u64, frame: u64) {
    let _ = std::thread::Builder::new().name("victory-mark".into()).spawn(move || {
        while crate::host::submissions().1 < flown {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let Some(dir) = folder() else { return };
        let path = dir.join(format!("mark-{}-f{frame}.png", taken.n));
        save(&path, &taken.buffer, &taken.footprint);
    });
}

/// A copy of `texture` (in the copy-source state, one subresource) recorded into a read-back buffer.
fn read_back(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
) -> Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> {
    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total = 0;
    // SAFETY: a live texture; outputs for one subresource.
    unsafe {
        let desc = texture.GetDesc();
        device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut footprint), None, None, Some(&mut total));
    }
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: total,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation; an open list; locations naming live resources, never released by them.
    unsafe {
        device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut buffer)
            .ok()?;
        let buffer = buffer?;
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        Some((buffer, footprint))
    }
}

/// The read-back (its copy run) saved as the PNG `path`, at half size; 8-bit color only.
fn save(path: &std::path::Path, buffer: &ID3D12Resource, footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT) {
    let f = footprint.Footprint;
    let bgra = match f.Format {
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => false,
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => true,
        other => {
            tracing::warn!(format = other.0, "mark: picture not saved, the shown image is not 8-bit color");
            return;
        }
    };
    let (width, height, pitch) = (f.Width as usize, f.Height as usize, f.RowPitch as usize);
    let (w, h) = ((width / 2).max(1), (height / 2).max(1));
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy has run (the caller waited for it); the mapping spans the footprint's rows.
    let raw = unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() {
            return;
        }
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), pitch * height);
        // Filter byte 0 per row, then RGB of every other pixel of every other row.
        let mut raw = Vec::with_capacity((w * 3 + 1) * h);
        for y in 0..h {
            raw.push(0);
            let row = &rows[(2 * y).min(height - 1) * pitch..];
            for x in 0..w {
                let p = &row[(2 * x).min(width - 1) * 4..][..3];
                if bgra { raw.extend([p[2], p[1], p[0]]) } else { raw.extend_from_slice(p) }
            }
        }
        buffer.Unmap(0, None);
        raw
    };
    match std::fs::write(path, png(w as u32, h as u32, &raw)) {
        Ok(()) => tracing::info!(path = %path.display(), "mark: picture saved"),
        Err(e) => tracing::warn!(error = %e, path = %path.display(), "mark: picture not saved"),
    }
}

/// A PNG of rows of 8-bit RGB, each behind its filter byte.
fn png(w: u32, h: u32, raw: &[u8]) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend(w.to_be_bytes());
    header.extend(h.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &header);
    let mut compressed = vec![0u8; zlib_rs::compress_bound(raw.len())];
    let (idat, _) = zlib_rs::compress_slice(&mut compressed, raw, zlib_rs::DeflateConfig::new(3));
    chunk(&mut png, b"IDAT", idat);
    chunk(&mut png, b"IEND", &[]);
    png
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend((data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend(kind);
    png.extend(data);
    let mut crc = !0u32;
    for &b in &png[start..] {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    png.extend((!crc).to_be_bytes());
}

#[cfg(test)]
mod tests {
    /// A 1x1 picture is a well-formed PNG: signature, IHDR of 13 bytes, IEND last.
    #[test]
    fn a_tiny_png_is_well_formed() {
        let png = super::png(1, 1, &[0, 10, 20, 30]);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[8..16], &[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }
}
