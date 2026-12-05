//! Reads BCPack streams saved with `VICTORY_BCPACK_SAMPLES` (files named
//! `bc<N>-<bytes out>-<n>.bin`) and reports, per BC format, how many block
//! references come from the recent blocks and how many from the format's
//! dictionary, and how many streams use the dictionary at all.
//!
//! `cargo run --release -p victory-formats --example bcpack_study -- <folder> <table file>`
//! (the format's table file is not part of the repository).

use std::collections::BTreeMap;

use victory_formats::bcpack::{TABLES_SIZE, Tables, decode, take_references};

#[derive(Default)]
struct Sum {
    streams: u64,
    failed: u64,
    with_dictionary: u64,
    refs: [u64; 3],
    /// Blocks that come out different with the dictionaries zeroed.
    blocks: u64,
    changed_blocks: u64,
    changed_streams: u64,
}

/// Where the dictionaries start in the table file: models, rank tables and
/// BC7 control codes come first.
const DICTIONARIES_AT: usize = 128 * 9 * 2 + 256 + 64 + 256 + 64 + 64 + 512 * 2;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage = "usage: bcpack_study <folder> <table file>";
    let dir = std::env::args().nth(1).ok_or(usage)?;
    let blob = std::fs::read(std::env::args().nth(2).ok_or(usage)?)?;
    assert_eq!(blob.len(), TABLES_SIZE);
    let tables = Tables::parse(&blob)?;
    let mut zeroed = blob.clone();
    zeroed[DICTIONARIES_AT..].fill(0);
    let without = Tables::parse(&zeroed)?;
    let mut sums: BTreeMap<u8, Sum> = BTreeMap::new();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        let Some(name) = path.file_stem().and_then(|n| n.to_str()) else { continue };
        let mut parts = name.split('-');
        let (Some(bc), Some(size)) = (parts.next(), parts.next()) else { continue };
        let (Some(bc), Ok(size)) = (bc.strip_prefix("bc").and_then(|b| b.parse::<u8>().ok()), size.parse::<usize>())
        else {
            continue;
        };
        let source = std::fs::read(&path)?;
        let mut out = vec![0u8; size];
        let _ = take_references();
        let ok = decode(bc, &source, &mut out, &tables).is_ok();
        let refs = take_references();
        let sum = sums.entry(bc).or_default();
        sum.streams += 1;
        if !ok {
            sum.failed += 1;
            continue;
        }
        if refs[2] > 0 {
            sum.with_dictionary += 1;
        }
        for (total, n) in sum.refs.iter_mut().zip(refs) {
            *total += n;
        }
        let mut other = vec![0u8; size];
        let _ = decode(bc, &source, &mut other, &without);
        let _ = take_references();
        let block = if matches!(bc, 1 | 4) { 8 } else { 16 };
        let changed = out.chunks(block).zip(other.chunks(block)).filter(|(a, b)| a != b).count() as u64;
        sum.blocks += (size / block) as u64;
        sum.changed_blocks += changed;
        sum.changed_streams += u64::from(changed > 0);
    }
    println!("format  streams  failed  with-dict  none        history     dictionary  dict-share  blocks-changed-without-dict  streams-changed");
    for (bc, s) in &sums {
        let all = s.refs.iter().sum::<u64>().max(1);
        println!(
            "BC{bc:<5} {:>7}  {:>6}  {:>9}  {:>10}  {:>10}  {:>10}  {:>8.3} %  {:>10} ({:.3} %)  {:>6}",
            s.streams,
            s.failed,
            s.with_dictionary,
            s.refs[0],
            s.refs[1],
            s.refs[2],
            s.refs[2] as f64 * 100.0 / all as f64,
            s.changed_blocks,
            s.changed_blocks as f64 * 100.0 / s.blocks.max(1) as f64,
            s.changed_streams
        );
    }
    Ok(())
}
