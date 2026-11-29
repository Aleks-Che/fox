//! A captured frame's textures as they were at the frame's start, read from
//! the capture's files alone (no device: `victory replay` lost the card on
//! every capture on 2026-11-29).
//!
//!     cargo run --release -p victory-gpu --example capture_image -- <capture-n folder> <out folder> <id>...
//!
//! For each texture id (`victory replay <folder> --listing` names them): its
//! description, how much of its first level is not zero, and for 8-bit
//! formats of one to four channels the level as `<id>.ppm` (binary P6; the
//! alpha channel as `<id>-alpha.ppm`). Written to see what the title's
//! phone-screen targets held (512x1024 and 736x1280, both black on screen).
#![allow(dead_code)]
#[path = "../src/replay/wire.rs"]
mod wire;

use std::io::{Read, Seek, SeekFrom, Write};
use wire::*;

/// Bytes a texel, and the channels' order (r, g, b, a places; 4: none).
fn layout(format: i32) -> Option<(usize, [usize; 4])> {
    match format {
        // R8G8B8A8 (typeless, unorm, srgb, uint, snorm, sint)
        27..=32 => Some((4, [0, 1, 2, 3])),
        // B8G8R8A8, B8G8R8X8 and their srgb
        87 | 88 | 90..=93 => Some((4, [2, 1, 0, 3])),
        // R8G8
        48..=52 => Some((2, [0, 1, 4, 4])),
        // R8, A8
        60..=65 => Some((1, [0, 0, 0, 4])),
        _ => None,
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    anyhow::ensure!(args.len() >= 4, "capture_image <capture folder> <out folder> <id>...");
    let folder = std::path::PathBuf::from(&args[1]);
    let out = std::path::PathBuf::from(&args[2]);
    std::fs::create_dir_all(&out)?;
    let frame = Frame::read(&folder.join("frame.bin"))?;
    let mut contents = std::fs::File::open(folder.join("contents.bin"))?;
    for id in args[3..].iter().filter_map(|a| a.parse::<u32>().ok()) {
        let Some(r) = frame.resources.iter().find(|r| r.id == id) else {
            println!("{id}: no such resource");
            continue;
        };
        let d = &r.desc;
        println!("{id}: {:?} {:?} state {:?}", r.place, r.desc, r.state);
        // Where the title's heaps show it (a slot's first words are the view's
        // format and dimension), at the frame's start and by a later submission.
        for h in &frame.descriptor_heaps {
            for (first, count, slot) in h.runs.iter().filter(|run| run.2.res == id) {
                let word = |i: usize| u32::from_le_bytes(slot.desc[4 * i..4 * i + 4].try_into().unwrap_or_default());
                println!("{id}: heap {} (kind {}, {} slots) slots {first}..{} kind {} format {} dimension {} mapping {:#x}", h.id, h.kind, h.count, first + count, slot.kind, word(0), word(1), word(2));
            }
        }
        for (n, s) in frame.submits.iter().enumerate() {
            for (heap, at, slot) in s.views.iter().filter(|v| v.2.res == id) {
                println!("{id}: submission {n} puts a view of it (kind {}) into heap {heap} slot {at}", slot.kind);
            }
        }
        print!("{id} '{}' {}x{}x{} mips {} format {} flags {:#x}: ", r.name, d.width, d.height, d.depth, d.mips, d.format, d.flags);
        let Some(c) = frame.contents.iter().find(|c| c.res == id && c.first == 0) else {
            println!("no contents in the capture");
            continue;
        };
        if c.file == ZERO {
            println!("all zero ({} bytes)", c.len);
            continue;
        }
        let Some((texel, order)) = layout(d.format) else {
            println!("{} bytes at {} (format not written as a picture)", c.len, c.file);
            continue;
        };
        let (w, h) = (d.width as usize, d.height as usize);
        // The first subresource as `GetCopyableFootprints` lays it out: rows of
        // the width, each starting at a multiple of 256 bytes.
        let pitch = (w * texel).next_multiple_of(256);
        let size = pitch * (h - 1) + w * texel;
        anyhow::ensure!(size as u64 <= c.len, "the level is {size} bytes, the capture holds {}", c.len);
        let mut level = vec![0u8; size];
        contents.seek(SeekFrom::Start(c.file))?;
        contents.read_exact(&mut level)?;
        let (mut rgb, mut alpha) = (Vec::with_capacity(w * h * 3), Vec::with_capacity(w * h * 3));
        let (mut lit, mut sum, mut most) = (0u64, [0u64; 4], [0u8; 4]);
        for y in 0..h {
            for x in 0..w {
                let p = &level[y * pitch + x * texel..][..texel];
                let v: [u8; 4] = std::array::from_fn(|i| if order[i] < texel { p[order[i]] } else { 0 });
                if v[0] | v[1] | v[2] != 0 {
                    lit += 1;
                }
                for i in 0..4 {
                    sum[i] += u64::from(v[i]);
                    most[i] = most[i].max(v[i]);
                }
                rgb.extend_from_slice(&v[..3]);
                alpha.extend_from_slice(&[v[3]; 3]);
            }
        }
        let n = (w * h) as f64;
        println!(
            "{:.1} % of texels have colour; mean r g b a {:.1} {:.1} {:.1} {:.1}, greatest {} {} {} {}",
            100.0 * lit as f64 / n,
            sum[0] as f64 / n,
            sum[1] as f64 / n,
            sum[2] as f64 / n,
            sum[3] as f64 / n,
            most[0],
            most[1],
            most[2],
            most[3]
        );
        for (name, data) in [(format!("{id}.ppm"), &rgb), (format!("{id}-alpha.ppm"), &alpha)] {
            let mut f = std::fs::File::create(out.join(name))?;
            write!(f, "P6\n{w} {h}\n255\n")?;
            f.write_all(data)?;
        }
    }
    Ok(())
}
