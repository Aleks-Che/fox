//! BCPack: lossless packing of BC1-BC7 block streams, as the console's
//! DirectStorage hardware unpacks them. Decode only; BC2 is left out (no
//! title data uses it).
//!
//! A packed stream has no header. It is 12 or 16 interleaved rANS *lanes*;
//! each lane is a run of fragments (header byte, length, payload) coded with
//! one of 128 static models, and a fixed schedule decides which lane takes
//! the next input byte. The lanes' symbols form one record per block: two
//! back references (to one of the last 256 blocks, or to a per-format
//! dictionary that stands in for blocks -1 to -255) and the residuals of the
//! endpoints and indices against them. The models, the index rank tables,
//! the BC7 control codes and the dictionaries are constants of the format,
//! read from a table file ([`Tables::parse`]) that is not part of this
//! repository: the title profile's `bcpack` table, or a file the player
//! names (`VICTORY_BCPACK_TABLES`; `docs/asset-policy.md`). Without it no
//! BCPack stream is decoded. Of that file, the models are Microsoft's, from
//! its MIT-licensed rANS reference decoder (silicon-rans; see
//! `THIRD_PARTY_NOTICES.md`).

use std::cell::RefCell;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Block references decoded since the last [`take_references`]: none, to one
/// of the last 256 blocks, into the format's dictionary. Measures how much
/// the dictionaries matter to a title's textures.
static REFERENCES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Per-thread reusable scratch buffers to avoid per-decode heap allocations.
#[derive(Default)]
struct Scratch {
    records: Vec<u8>,
    plain: Vec<Plain>,
    bc6: Vec<(Bc6Ep, Bc6Ix)>,
    bc7: Vec<(Bc7Ep, Bc7Ix)>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

/// The references counted since the last call: `[none, history, dictionary]`.
pub fn take_references() -> [u64; 3] {
    REFERENCES.each_ref().map(|r| r.swap(0, Relaxed))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(pub &'static str);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BCPack: {}", self.0)
    }
}

impl std::error::Error for Error {}

const MODELS: usize = 128;
const BUCKETS: usize = 9;
const HISTORY: usize = 256;
const DICTIONARY: usize = 255;
/// rANS: decode while the state is above this, read while below.
const LOW: u32 = 1 << 24;
/// Input bytes per schedule round.
const ROUND_BYTES: usize = 8;

/// Bytes of the table file (see [`Tables::parse`]).
pub const TABLES_SIZE: usize = MODELS * BUCKETS * 2
    + 256
    + 64
    + 256
    + 64
    + 64
    + 512 * 2
    + DICTIONARY * (6 + 16 + 8 + 32 + 2 + 16 + 4 + 32 + 25 + 33 + 50 + 66);

/// Endpoints and indices of BC1, BC3, BC4 and BC5: small unsigned values,
/// summed per element modulo the element's width.
#[derive(Clone, Copy, Default)]
struct Plain {
    ep: [u8; 8],
    ix: [u8; 32],
}

#[derive(Clone, Copy, Default)]
struct Bc6Ep {
    /// Endpoint 0 R G B, then endpoints 1-3, left-aligned and biased.
    e: [[u16; 3]; 4],
}

#[derive(Clone, Copy, Default)]
struct Bc6Ix {
    mode: u8,
    ix: [i16; 16],
}

#[derive(Clone, Copy, Default)]
struct Bc7Ep {
    ctrl: u16,
    /// Per subset: R0 R1 G0 G1 B0 B1 A0 A1, left-aligned.
    rows: [[u16; 8]; 3],
}

#[derive(Clone, Copy, Default)]
struct Bc7Ix {
    bits: [u8; 2],
    ix: [[i16; 16]; 2],
}

/// Precomputed per-bucket rANS parameters, with bucket 0's `start = 1` and
/// `freq - 1` folded in so symbol decode needs no `b == 0` branch.
#[derive(Clone, Copy, Default)]
#[repr(C, align(16))]
struct Bucket {
    start: u16,
    freq: u16,
    base: u16,
    _pad: u16,
    recip: u64,
}

/// All rANS decode tables for one model packed together so each lane only needs
/// a single pointer load per symbol.
#[derive(Clone, Copy)]
struct ModelTable {
    win: [u8; 256],
    buckets: [Bucket; BUCKETS],
    start: [u32; BUCKETS + 1],
}

impl Default for ModelTable {
    fn default() -> Self {
        Self {
            win: [0; 256],
            buckets: [Bucket::default(); BUCKETS],
            start: [0; BUCKETS + 1],
        }
    }
}

/// The format's constant tables.
pub struct Tables {
    #[cfg_attr(not(test), allow(dead_code))]
    freq: [[u32; BUCKETS]; MODELS],
    /// Each bucket's first slot; 65536 past the model's last, and one more
    /// 65536 at the end so a bucket always has a next start.
    #[cfg_attr(not(test), allow(dead_code))]
    start: [[u32; BUCKETS + 1]; MODELS],
    /// Unified per-model rANS decode tables.
    models: Box<[ModelTable; MODELS]>,
    rank1: [u8; 256],
    rank3a: [u8; 64],
    rank3c: [u8; 256],
    rank4: [u8; 64],
    rank5: [u8; 64],
    ctrl7: [u16; 512],
    bc1: Vec<Plain>,
    bc3: Vec<Plain>,
    bc4: Vec<Plain>,
    bc5: Vec<Plain>,
    bc6: Vec<(Bc6Ep, Bc6Ix)>,
    bc7: Vec<(Bc7Ep, Bc7Ix)>,
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let (head, rest) = self.0.split_at(N);
        self.0 = rest;
        head.try_into().unwrap_or([0; N])
    }
    fn u8(&mut self) -> u8 {
        self.bytes::<1>()[0]
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.bytes())
    }
}

impl Tables {
    /// Reads the table file: 128 x 9 u16 model frequencies (per bucket, the
    /// frequency of each of its symbols), the rank tables (BC1 256 B, BC3
    /// alpha 64 B and colour 256 B, BC4 64 B, BC5 64 B), 512 u16 BC7 control
    /// words, then 255 dictionary entries per format in format order: BC1
    /// 6 + 16 B, BC3 8 + 32 B, BC4 2 + 16 B, BC5 4 + 32 B, BC6H (u8 mode,
    /// 12 u16, u8 mode, 16 i16), BC7 (u16 control, 24 u16, 2 u8, 2 B,
    /// 16 + 15 i16). Little-endian, no padding. Every model must tile 65536.
    pub fn parse(bytes: &[u8]) -> Result<Tables, Error> {
        if bytes.len() != TABLES_SIZE {
            return Err(Error("table file has the wrong size"));
        }
        let mut r = Reader(bytes);
        let mut freq = [[0u32; BUCKETS]; MODELS];
        let mut start = [[0u32; BUCKETS + 1]; MODELS];
        let mut models = Box::new([ModelTable::default(); MODELS]);
        for m in 0..MODELS {
            for f in &mut freq[m] {
                *f = u32::from(r.u16());
            }
            // Model 16 g + shape has g + 2 buckets; bucket b > 0 holds 2^(b-1) symbols.
            let used = m / 16 + 2;
            let mut at = 0u32;
            for b in 0..used {
                if freq[m][b] == 0 {
                    return Err(Error("a model has an empty bucket"));
                }
                start[m][b] = at;
                models[m].buckets[b] = if b == 0 {
                    Bucket {
                        start: 1,
                        freq: (freq[m][0] - 1) as u16,
                        base: 0,
                        _pad: 0,
                        recip: 0,
                    }
                } else {
                    Bucket {
                        start: at as u16,
                        freq: freq[m][b] as u16,
                        base: 1u16 << (b - 1),
                        _pad: 0,
                        recip: (1u64 << 32).div_ceil(u64::from(freq[m][b])),
                    }
                };
                at += freq[m][b] << b.saturating_sub(1);
            }
            if at != 1 << 16 {
                return Err(Error("a model does not tile 65536"));
            }
            start[m][used..].fill(1 << 16);
            models[m].start = start[m];
            for (window, b) in models[m].win.iter_mut().enumerate() {
                let first = (window as u32) << 8;
                let idx = start[m][1..].iter().filter(|&&s| s <= first).count();
                let crosses = start[m][idx + 1] <= first + 255;
                *b = idx as u8 | if crosses { 0x80 } else { 0 };
            }
        }
        let rank1 = r.bytes();
        let rank3a = r.bytes();
        let rank3c = r.bytes();
        let rank4 = r.bytes();
        let rank5 = r.bytes();
        let mut ctrl7 = [0u16; 512];
        for c in &mut ctrl7 {
            *c = r.u16();
        }
        let mut plain = |ep: usize, ix: usize| {
            (0..DICTIONARY)
                .map(|_| {
                    let mut p = Plain::default();
                    for v in &mut p.ep[..ep] {
                        *v = r.u8();
                    }
                    for v in &mut p.ix[..ix] {
                        *v = r.u8();
                    }
                    p
                })
                .collect::<Vec<_>>()
        };
        let bc1 = plain(6, 16);
        let bc3 = plain(8, 32);
        let bc4 = plain(2, 16);
        let bc5 = plain(4, 32);
        let bc6 = (0..DICTIONARY)
            .map(|_| {
                // The endpoint entry's mode byte plays no part in decoding.
                r.u8();
                let mut ep = Bc6Ep::default();
                for v in ep.e.as_flattened_mut() {
                    *v = r.u16();
                }
                let mut ix = Bc6Ix {
                    mode: r.u8(),
                    ..Default::default()
                };
                for v in &mut ix.ix {
                    *v = r.u16() as i16;
                }
                (ep, ix)
            })
            .collect();
        let bc7 = (0..DICTIONARY)
            .map(|_| {
                let mut ep = Bc7Ep {
                    ctrl: r.u16(),
                    ..Default::default()
                };
                for v in ep.rows.as_flattened_mut() {
                    *v = r.u16();
                }
                let mut ix = Bc7Ix {
                    bits: [r.u8(), r.u8()],
                    ..Default::default()
                };
                // Unused: the widths again in all entries but the first.
                r.u16();
                // Only 15 slots for set 1, which no entry uses (0 bits).
                for v in &mut ix.ix.as_flattened_mut()[..31] {
                    *v = r.u16() as i16;
                }
                (ep, ix)
            })
            .collect();
        Ok(Tables {
            freq,
            start,
            models,
            rank1,
            rank3a,
            rank3c,
            rank4,
            rank5,
            ctrl7,
            bc1,
            bc3,
            bc4,
            bc5,
            bc6,
            bc7,
        })
    }
}

/// Unpacks `src` (BC number `bc`, 1 and 3-7) into `dst`, whose length gives
/// the block count. The stream carries no size: bytes after the last one the
/// lanes need are ignored, a stream that runs out is an error.
pub fn decode(bc: u8, src: &[u8], dst: &mut [u8], tables: &Tables) -> Result<(), Error> {
    let mut refs = [0u64; 3];
    let result = SCRATCH.with(|cell| {
        if let Ok(mut scratch) = cell.try_borrow_mut() {
            decode_counted(bc, src, dst, tables, &mut scratch, &mut refs)
        } else {
            let mut scratch = Scratch::default();
            decode_counted(bc, src, dst, tables, &mut scratch, &mut refs)
        }
    });
    for (total, n) in REFERENCES.iter().zip(refs) {
        if n != 0 {
            total.fetch_add(n, Relaxed);
        }
    }
    result
}

const BC1_WIDTHS: [u8; 12] = [7, 7, 4, 5, 4, 4, 5, 4, 7, 7, 7, 7];
const BC3_WIDTHS: [u8; 12] = [3, 3, 7, 5, 5, 5, 5, 4, 5, 4, 7, 7];
const BC4_WIDTHS: [u8; 12] = [7, 7, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5];
const BC5_WIDTHS: [u8; 12] = [3, 3, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5];
const BC6_WIDTHS: [u8; 16] = [3, 3, 7, 7, 7, 4, 4, 4, 5, 5, 5, 7, 7, 7, 7, 4];
const BC7_WIDTHS: [u8; 16] = [3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4];

fn decode_counted(
    bc: u8,
    src: &[u8],
    dst: &mut [u8],
    tables: &Tables,
    scratch: &mut Scratch,
    refs: &mut [u64; 3],
) -> Result<(), Error> {
    let block = match bc {
        1 | 4 => 8,
        3 | 5 | 6 | 7 => 16,
        _ => return Err(Error("unsupported BC format")),
    };
    if dst.is_empty() || !dst.len().is_multiple_of(block) {
        return Err(Error("destination is not a whole number of blocks"));
    }
    let blocks = dst.len() / block;
    let stride = match bc {
        1 | 4 => 12,
        3 | 5 => 24,
        _ => 32,
    };
    let needed = blocks * stride;
    if scratch.records.len() < needed {
        scratch.records.resize(needed, 0);
    }
    let records = &mut scratch.records[..needed];
    match bc {
        1 => lanes_slice::<12, 1>(tables, &BC1_WIDTHS, blocks, src, records)?,
        3 => lanes_slice::<12, 2>(tables, &BC3_WIDTHS, blocks, src, records)?,
        4 => lanes_slice::<12, 1>(tables, &BC4_WIDTHS, blocks, src, records)?,
        5 => lanes_slice::<12, 2>(tables, &BC5_WIDTHS, blocks, src, records)?,
        6 => lanes_slice::<16, 2>(tables, &BC6_WIDTHS, blocks, src, records)?,
        _ => lanes_slice::<16, 2>(tables, &BC7_WIDTHS, blocks, src, records)?,
    }
    let records = records.chunks_exact(stride);
    let out = dst.chunks_exact_mut(block);
    let t = tables;
    match bc {
        1 => plain::<6, 0, 16, false>(
            records,
            out,
            &t.bc1,
            &BC1_EP_MASK,
            &mut scratch.plain,
            refs,
            |s| bc1_residual(t, s),
            bc1_pack,
        ),
        3 => plain::<8, 16, 16, true>(
            records,
            out,
            &t.bc3,
            &BC3_EP_MASK,
            &mut scratch.plain,
            refs,
            |s| bc3_residual(t, s),
            bc3_pack,
        ),
        4 => plain::<2, 16, 0, false>(
            records,
            out,
            &t.bc4,
            &BC4_EP_MASK,
            &mut scratch.plain,
            refs,
            |s| bc4_residual(t, s),
            bc4_pack,
        ),
        5 => plain::<4, 32, 0, true>(
            records,
            out,
            &t.bc5,
            &BC5_EP_MASK,
            &mut scratch.plain,
            refs,
            |s| bc5_residual(t, s),
            bc5_pack,
        ),
        6 => bc6(records, out, &t.bc6, &mut scratch.bc6, refs),
        _ => bc7(records, out, t, &mut scratch.bc7, refs),
    }
}

// Lanes.

#[derive(Clone, Copy, Default)]
struct Lane {
    /// Symbol bits - 1 at the full alphabet.
    width: u8,
    /// 0 header, 1 length (low byte), 2 length high byte, 3 payload.
    phase: u8,
    long: bool,
    reset: bool,
    model: u8,
    need: bool,
    latch: Option<u8>,
    out: Option<u8>,
    stalled: bool,
    x: u32,
    left: u32,
}

impl Lane {
    /// One step: take the latched byte (header, length or payload) and
    /// decode at most one symbol.
    fn step(&mut self, t: &Tables) -> Result<(), Error> {
        if self.phase != 3 {
            let Some(b) = self.latch.take() else {
                return Ok(());
            };
            self.need = true;
            match self.phase {
                0 => {
                    // The top two bits shrink the alphabet; width >= 3.
                    let group = self.width - (b >> 6);
                    self.model = group * 16 + (b & 15);
                    self.reset = b & 0x10 != 0;
                    self.long = b & 0x20 != 0;
                    self.left = 0;
                    self.phase = 1;
                }
                1 if self.long => {
                    self.left = b.into();
                    self.phase = 2;
                }
                1 => {
                    self.left = u32::from(b) + 1;
                    self.phase = 3;
                }
                _ => {
                    self.left = (u32::from(b) << 8 | self.left) + 257;
                    self.phase = 3;
                }
            }
            return Ok(());
        }
        let mut x = self.x;
        if x < LOW
            && let Some(b) = self.latch.take()
        {
            self.left = self.left.wrapping_sub(1);
            x = x << 8 | u32::from(b);
        }
        self.need = self.left != 0 && self.latch.is_none();
        if x > LOW {
            let (sym, next_x) = decode_symbol(t, self.model, x);
            self.x = next_x;
            self.out = Some(sym);
        } else if self.left != 0 {
            // At exactly 2^24 the lane neither reads nor decodes again; only a
            // lane that has delivered its symbols may end up there.
            self.x = x;
        } else {
            // The fragment ends; a byte read in this step does not reach the carried state.
            self.phase = 0;
            self.need = self.latch.is_none();
            if self.reset {
                self.x = 0;
            }
        }
        Ok(())
    }
}

/// The bucket holding `slot` (below 65536): the last whose start is at or
/// below it. The window table gives the bucket of the window's first slot;
/// when bit 7 is clear the entire 256-slot window belongs to that bucket.
#[cfg(test)]
#[inline(always)]
fn bucket_of(t: &Tables, model: u8, slot: u32) -> usize {
    let mt = &t.models[usize::from(model)];
    let entry = mt.win[(slot >> 8) as usize];
    if entry & 0x80 == 0 {
        return usize::from(entry);
    }
    let mut b = usize::from(entry & 0x7f);
    while mt.start[b + 1] <= slot {
        b += 1;
    }
    b
}

/// Decodes one rANS symbol using a unified per-model table and returns `(sym, next_x)`.
#[inline(always)]
fn decode_symbol_model(mt: &ModelTable, x: u32) -> (u8, u32) {
    let slot = x & 0xffff;
    let entry = mt.win[(slot >> 8) as usize];
    let b = if entry & 0x80 == 0 {
        usize::from(entry)
    } else {
        let mut b = usize::from(entry & 0x7f);
        while mt.start[b + 1] <= slot {
            b += 1;
        }
        b
    };
    let bk = &mt.buckets[b];
    let offset = slot.wrapping_sub(u32::from(bk.start));
    let q = ((u64::from(offset) * bk.recip) >> 32) as u32;
    let f = u32::from(bk.freq);
    let sym = (u32::from(bk.base) + q) as u8;
    let next_x = (x >> 16)
        .wrapping_sub(q)
        .wrapping_mul(f)
        .wrapping_add(offset);
    (sym, next_x)
}

/// Decodes one rANS symbol and returns `(sym, next_x)`.
#[inline(always)]
fn decode_symbol(t: &Tables, model: u8, x: u32) -> (u8, u32) {
    decode_symbol_model(&t.models[usize::from(model)], x)
}

/// Decodes `per` symbols per block on every lane into `records` (one record
/// of `widths.len() * per` symbols per block), taking input from `fetch`
/// (given the lane that takes the byte) in the order of the schedule: each
/// round the lanes step in order and take at most 8 bytes between them.
#[cfg_attr(not(test), allow(dead_code))]
fn lanes(
    t: &Tables,
    widths: &[u8],
    per: usize,
    blocks: usize,
    mut fetch: impl FnMut(usize) -> Option<u8>,
    records: &mut [u8],
) -> Result<(), Error> {
    let mut lanes = [Lane::default(); 16];
    let lanes = &mut lanes[..widths.len()];
    for (lane, &width) in lanes.iter_mut().zip(widths) {
        lane.width = width;
        lane.need = true;
    }
    let stride = widths.len() * per;
    let full = (1u32 << widths.len()) - 1;
    let (mut pos, mut done, mut idle) = (0, 0u32, 0);
    // Where symbol `pos` of lane 0 goes; lane j's is `per * j` further on.
    let mut at = 0;
    while pos < blocks * per {
        let (mut taken, mut moved) = (0, false);
        for (j, lane) in lanes.iter_mut().enumerate() {
            let bit = 1 << j;
            let before = taken;
            if !lane.stalled {
                lane.step(t)?;
            }
            let waiting = lane.out.is_some() && done & bit != 0;
            if lane.need && !waiting && taken < ROUND_BYTES {
                // Past the end nothing arrives; in a valid stream only finished lanes ask there.
                if let Some(b) = fetch(j) {
                    lane.latch = Some(b);
                    taken += 1;
                }
            }
            lane.stalled = (lane.need && before >= ROUND_BYTES) || waiting;
            if !lane.stalled
                && let Some(sym) = lane.out.take()
            {
                records[at + j * per] = sym;
                done |= bit;
                moved = true;
            }
        }
        if done == full {
            pos += 1;
            at += if pos.is_multiple_of(per) {
                stride - per + 1
            } else {
                1
            };
            done = 0;
            moved = true;
        }
        // Nothing read and nothing delivered for a few rounds: no lane can go on.
        idle = if taken > 0 || moved { 0 } else { idle + 1 };
        if idle > 3 {
            return Err(Error("the stream ends early or is corrupt"));
        }
    }
    Ok(())
}

/// Specialized slice-backed lane decoder for fixed `(N, PER)` layouts.
/// Tracks lane state (`need`, `latch`, `out`, `stalled`, `done`) in bitmasks
/// so each round only touches active/ready lanes with minimal branching.
fn lanes_slice<const N: usize, const PER: usize>(
    t: &Tables,
    widths: &[u8; N],
    blocks: usize,
    src: &[u8],
    records: &mut [u8],
) -> Result<(), Error> {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support.
        return unsafe { avx2::lanes_slice_avx2::<N, PER>(t, widths, blocks, src, records) };
    }
    lanes_slice_scalar::<N, PER>(t, widths, blocks, src, records)
}

fn lanes_slice_scalar<const N: usize, const PER: usize>(
    t: &Tables,
    widths: &[u8; N],
    blocks: usize,
    src: &[u8],
    records: &mut [u8],
) -> Result<(), Error> {
    let stride = N * PER;
    let total_pos = blocks * PER;
    debug_assert!(records.len() >= blocks * stride);

    let full = (1u32 << N) - 1;
    let mut xs = [0u32; N];
    let mut lefts = [0u32; N];
    let mut latches = [0u8; N];
    let mut outs = [0u8; N];
    let mut phases = [0u8; N];
    let mut cur_model: [&ModelTable; N] = [&t.models[0]; N];
    // Bit 0: long fragment length, bit 1: reset state at fragment end.
    let mut flags = [0u8; N];
    let mut need_mask = full;
    let mut latch_mask = 0u32;
    let mut out_mask = 0u32;
    let mut stalled_mask = 0u32;
    // Bit j is set iff phases[j] == 3 && lefts[j] > 1.
    let mut fast_mask = 0u32;

    let mut src_pos = 0usize;
    let mut pos = 0usize;
    let mut done = 0u32;
    let mut idle = 0u32;

    while pos < total_pos {
        // Phase A: advance every unstalled lane.
        let active_mask = full & !stalled_mask;
        if fast_mask == full {
            let mut active = active_mask;
            while active != 0 {
                let j = active.trailing_zeros() as usize;
                let bit = 1u32 << j;
                active &= active - 1;
                let mut x = xs[j];
                let refill = (x < LOW) & ((latch_mask & bit) != 0);
                let r = u32::from(refill);
                lefts[j] -= r;
                if lefts[j] <= 1 {
                    fast_mask &= !bit;
                }
                x = if refill {
                    (x << 8) | u32::from(latches[j])
                } else {
                    x
                };
                latch_mask &= !(r << j);
                if x > LOW {
                    let (sym, next_x) = decode_symbol_model(cur_model[j], x);
                    xs[j] = next_x;
                    outs[j] = sym;
                    out_mask |= bit;
                } else {
                    xs[j] = x;
                }
            }
            need_mask = (need_mask & stalled_mask) | (active_mask & !latch_mask);
        } else {
            let mut active = active_mask;
            while active != 0 {
                let j = active.trailing_zeros() as usize;
                let bit = 1u32 << j;
                active &= active - 1;
                if phases[j] != 3 {
                    if latch_mask & bit != 0 {
                        let b = latches[j];
                        latch_mask &= !bit;
                        need_mask |= bit;
                        match phases[j] {
                            0 => {
                                let group = widths[j] - (b >> 6);
                                let m = usize::from(group * 16 + (b & 15));
                                cur_model[j] = &t.models[m];
                                flags[j] = u8::from(b & 0x20 != 0) | (u8::from(b & 0x10 != 0) << 1);
                                lefts[j] = 0;
                                phases[j] = 1;
                            }
                            1 if flags[j] & 1 != 0 => {
                                lefts[j] = u32::from(b);
                                phases[j] = 2;
                            }
                            1 => {
                                lefts[j] = u32::from(b) + 1;
                                phases[j] = 3;
                                if lefts[j] > 1 {
                                    fast_mask |= bit;
                                }
                            }
                            _ => {
                                lefts[j] = (u32::from(b) << 8 | lefts[j]) + 257;
                                phases[j] = 3;
                                fast_mask |= bit;
                            }
                        }
                    }
                    continue;
                }
                let mut x = xs[j];
                if x < LOW && latch_mask & bit != 0 {
                    lefts[j] = lefts[j].wrapping_sub(1);
                    x = (x << 8) | u32::from(latches[j]);
                    latch_mask &= !bit;
                }
                if lefts[j] != 0 && latch_mask & bit == 0 {
                    need_mask |= bit;
                } else {
                    need_mask &= !bit;
                }
                if x > LOW {
                    let (sym, next_x) = decode_symbol_model(cur_model[j], x);
                    xs[j] = next_x;
                    outs[j] = sym;
                    out_mask |= bit;
                    if lefts[j] > 1 {
                        fast_mask |= bit;
                    } else {
                        fast_mask &= !bit;
                    }
                } else if lefts[j] != 0 {
                    xs[j] = x;
                    if lefts[j] > 1 {
                        fast_mask |= bit;
                    } else {
                        fast_mask &= !bit;
                    }
                } else {
                    phases[j] = 0;
                    fast_mask &= !bit;
                    if latch_mask & bit == 0 {
                        need_mask |= bit;
                    } else {
                        need_mask &= !bit;
                    }
                    if flags[j] & 2 != 0 {
                        xs[j] = 0;
                    }
                }
            }
        }

        // Phase B: distribute up to ROUND_BYTES input bytes and emit ready symbols.
        let waiting_mask = out_mask & done;
        let mut want_mask = need_mask & !waiting_mask;
        let avail = src.len() - src_pos;
        let take_n = (want_mask.count_ones() as usize)
            .min(ROUND_BYTES)
            .min(avail);
        if take_n != 0 {
            let take_bytes = &src[src_pos..src_pos + take_n];
            src_pos += take_n;
            let mut taken_mask = 0u32;
            for &b in take_bytes {
                let j = want_mask.trailing_zeros() as usize;
                want_mask &= want_mask - 1;
                taken_mask |= 1u32 << j;
                latches[j] = b;
            }
            latch_mask |= taken_mask;
        }
        stalled_mask = waiting_mask | if take_n == ROUND_BYTES { want_mask } else { 0 };

        let emit_mask = out_mask & !stalled_mask;
        if emit_mask != 0 {
            let block_base = (pos / PER) * stride;
            let sub = pos % PER;
            let rec = &mut records[block_base..block_base + stride];
            if emit_mask == full {
                for j in 0..N {
                    rec[j * PER + sub] = outs[j];
                }
            } else {
                let mut emit = emit_mask;
                while emit != 0 {
                    let j = emit.trailing_zeros() as usize;
                    emit &= emit - 1;
                    rec[j * PER + sub] = outs[j];
                }
            }
            out_mask &= !emit_mask;
            done |= emit_mask;
        }

        let mut moved = emit_mask != 0;
        if done == full {
            pos += 1;
            done = 0;
            moved = true;
        }
        idle = if take_n > 0 || moved { 0 } else { idle + 1 };
        if idle > 3 {
            return Err(Error("the stream ends early or is corrupt"));
        }
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::{Error, LOW, ModelTable, ROUND_BYTES, Tables, decode_symbol_model};
    use std::arch::x86_64::*;

    /// For each 8-bit mask `m`, `SCATTER_SHUF[m][j]` is the byte index `0..popcnt(m)`
    /// for bit `j` if set, or `0x80` (zero in `pshufb`) if clear.
    const SCATTER_SHUF: [[u8; 8]; 256] = {
        let mut table = [[0x80u8; 8]; 256];
        let mut m = 0usize;
        while m < 256 {
            let mut idx = 0u8;
            let mut bit = 0usize;
            while bit < 8 {
                if (m >> bit) & 1 != 0 {
                    table[m][bit] = idx;
                    idx += 1;
                }
                bit += 1;
            }
            m += 1;
        }
        table
    };

    /// For `k in 0..=8` and 8-bit mask `m`, keeps only the lowest `k` set bits of `m`.
    const KEEP_LOW_BITS: [[u8; 256]; 9] = {
        let mut table = [[0u8; 256]; 9];
        let mut k = 0usize;
        while k <= 8 {
            let mut m = 0usize;
            while m < 256 {
                let mut rem = m as u8;
                let mut keep = 0u8;
                let mut i = 0usize;
                while i < k && rem != 0 {
                    let lsb = rem & rem.wrapping_neg();
                    keep |= lsb;
                    rem ^= lsb;
                    i += 1;
                }
                table[k][m] = keep;
                m += 1;
            }
            k += 1;
        }
        table
    };

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn mask16_to_epi8(m: u32) -> __m128i {
        let shuf = _mm_setr_epi8(0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1);
        let v = _mm_shuffle_epi8(_mm_cvtsi32_si128(m as i32), shuf);
        let bits = _mm_setr_epi8(1, 2, 4, 8, 16, 32, 64, -128, 1, 2, 4, 8, 16, 32, 64, -128);
        _mm_cmpeq_epi8(_mm_and_si128(v, bits), bits)
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn lanes_slice_avx2<const N: usize, const PER: usize>(
        t: &Tables,
        widths: &[u8; N],
        blocks: usize,
        src: &[u8],
        records: &mut [u8],
    ) -> Result<(), Error> {
        let stride = N * PER;
        let total_pos = blocks * PER;
        debug_assert!(N <= 16);
        debug_assert!(records.len() >= blocks * stride);

        let full = (1u32 << N) - 1;
        let mut xs = [0u32; 16];
        let mut lefts = [0u32; 16];
        let mut latches = [0u8; 16];
        let mut outs = [0u8; 16];
        let mut phases = [0u8; 16];
        let mut flags = [0u8; 16];
        let mut cur_model: [&ModelTable; 16] = [&t.models[0]; 16];

        let mut need_mask = full;
        let mut latch_mask = 0u32;
        let mut out_mask = 0u32;
        let mut stalled_mask = 0u32;
        let mut fast_mask = 0u32;
        let mut safe_rounds = 0u32;

        let mut src_pos = 0usize;
        let mut pos = 0usize;
        let mut done = 0u32;
        let mut idle = 0u32;

        while pos < total_pos {
            let active_mask = full & !stalled_mask;
            if fast_mask == full {
                if safe_rounds == 0 {
                    let mut min_left = u32::MAX;
                    for j in 0..N {
                        if lefts[j] < min_left {
                            min_left = lefts[j];
                        }
                    }
                    safe_rounds = min_left.saturating_sub(1);
                }
                if safe_rounds > 0 {
                    safe_rounds -= 1;
                    let mut active = active_mask;
                    let mut refilled = 0u32;
                    let mut decoded = 0u32;
                    while active != 0 {
                        let j0 = active.trailing_zeros() as usize;
                        let bit0 = 1u32 << j0;
                        active &= active - 1;

                        let mut x0 = xs[j0];
                        let rf0 = (x0 < LOW) & ((latch_mask & bit0) != 0);
                        let r0 = u32::from(rf0);
                        lefts[j0] -= r0;
                        x0 = if rf0 {
                            (x0 << 8) | u32::from(latches[j0])
                        } else {
                            x0
                        };
                        refilled |= r0 << j0;

                        if active != 0 {
                            let j1 = active.trailing_zeros() as usize;
                            let bit1 = 1u32 << j1;
                            active &= active - 1;

                            let mut x1 = xs[j1];
                            let rf1 = (x1 < LOW) & ((latch_mask & bit1) != 0);
                            let r1 = u32::from(rf1);
                            lefts[j1] -= r1;
                            x1 = if rf1 {
                                (x1 << 8) | u32::from(latches[j1])
                            } else {
                                x1
                            };
                            refilled |= r1 << j1;

                            if x0 > LOW {
                                let (s0, nx0) = decode_symbol_model(cur_model[j0], x0);
                                xs[j0] = nx0;
                                outs[j0] = s0;
                                decoded |= bit0;
                            } else {
                                xs[j0] = x0;
                            }
                            if x1 > LOW {
                                let (s1, nx1) = decode_symbol_model(cur_model[j1], x1);
                                xs[j1] = nx1;
                                outs[j1] = s1;
                                decoded |= bit1;
                            } else {
                                xs[j1] = x1;
                            }
                        } else if x0 > LOW {
                            let (s0, nx0) = decode_symbol_model(cur_model[j0], x0);
                            xs[j0] = nx0;
                            outs[j0] = s0;
                            decoded |= bit0;
                        } else {
                            xs[j0] = x0;
                        }
                    }
                    latch_mask &= !refilled;
                    out_mask |= decoded;
                    need_mask = (need_mask & stalled_mask) | (active_mask & !latch_mask);
                    if safe_rounds == 0 {
                        for j in 0..N {
                            if lefts[j] <= 1 {
                                fast_mask &= !(1u32 << j);
                            }
                        }
                    }
                } else {
                    for j in 0..N {
                        if lefts[j] <= 1 {
                            fast_mask &= !(1u32 << j);
                        }
                    }
                    continue;
                }
            } else {
                safe_rounds = 0;
                let mut active = active_mask;
                while active != 0 {
                    let j = active.trailing_zeros() as usize;
                    let bit = 1u32 << j;
                    active &= active - 1;
                    if phases[j] != 3 {
                        if latch_mask & bit != 0 {
                            let b = latches[j];
                            latch_mask &= !bit;
                            need_mask |= bit;
                            match phases[j] {
                                0 => {
                                    let group = widths[j] - (b >> 6);
                                    let m = usize::from(group * 16 + (b & 15));
                                    cur_model[j] = &t.models[m];
                                    flags[j] =
                                        u8::from(b & 0x20 != 0) | (u8::from(b & 0x10 != 0) << 1);
                                    lefts[j] = 0;
                                    phases[j] = 1;
                                }
                                1 if flags[j] & 1 != 0 => {
                                    lefts[j] = u32::from(b);
                                    phases[j] = 2;
                                }
                                1 => {
                                    lefts[j] = u32::from(b) + 1;
                                    phases[j] = 3;
                                    if lefts[j] > 1 {
                                        fast_mask |= bit;
                                    }
                                }
                                _ => {
                                    lefts[j] = (u32::from(b) << 8 | lefts[j]) + 257;
                                    phases[j] = 3;
                                    fast_mask |= bit;
                                }
                            }
                        }
                        continue;
                    }
                    let mut x = xs[j];
                    if x < LOW && latch_mask & bit != 0 {
                        lefts[j] = lefts[j].wrapping_sub(1);
                        x = (x << 8) | u32::from(latches[j]);
                        latch_mask &= !bit;
                    }
                    if lefts[j] != 0 && latch_mask & bit == 0 {
                        need_mask |= bit;
                    } else {
                        need_mask &= !bit;
                    }
                    if x > LOW {
                        let (sym, next_x) = decode_symbol_model(cur_model[j], x);
                        xs[j] = next_x;
                        outs[j] = sym;
                        out_mask |= bit;
                        if lefts[j] > 1 {
                            fast_mask |= bit;
                        } else {
                            fast_mask &= !bit;
                        }
                    } else if lefts[j] != 0 {
                        xs[j] = x;
                        if lefts[j] > 1 {
                            fast_mask |= bit;
                        } else {
                            fast_mask &= !bit;
                        }
                    } else {
                        phases[j] = 0;
                        fast_mask &= !bit;
                        if latch_mask & bit == 0 {
                            need_mask |= bit;
                        } else {
                            need_mask &= !bit;
                        }
                        if flags[j] & 2 != 0 {
                            xs[j] = 0;
                        }
                    }
                }
            }

            // Phase B: branchless PSHUFB scatter for up to 8 input bytes.
            let waiting_mask = out_mask & done;
            let want_mask = need_mask & !waiting_mask;
            let avail = src.len() - src_pos;
            let take_n: usize;
            if want_mask == 0 || avail == 0 {
                take_n = 0;
                stalled_mask = waiting_mask;
            } else if avail >= ROUND_BYTES {
                let lo = (want_mask & 0xff) as usize;
                let cnt_lo = lo.count_ones() as usize;
                let hi = ((want_mask >> 8) & 0xff) as usize;
                let rem_budget = ROUND_BYTES - cnt_lo;
                let hi_take = usize::from(KEEP_LOW_BITS[rem_budget][hi]);
                let cnt_hi = hi_take.count_ones() as usize;
                take_n = cnt_lo + cnt_hi;
                let taken_mask = (lo as u32) | ((hi_take as u32) << 8);

                let src_u64 =
                    unsafe { u64::from_le_bytes(*(src.as_ptr().add(src_pos) as *const [u8; 8])) };
                src_pos += take_n;
                let src_lo_v = _mm_cvtsi64_si128(src_u64 as i64);
                let src_hi_v = if cnt_lo < 8 {
                    _mm_cvtsi64_si128((src_u64 >> (cnt_lo * 8)) as i64)
                } else {
                    _mm_setzero_si128()
                };
                let shuf_lo =
                    unsafe { _mm_loadl_epi64(SCATTER_SHUF[lo].as_ptr() as *const __m128i) };
                let shuf_hi =
                    unsafe { _mm_loadl_epi64(SCATTER_SHUF[hi_take].as_ptr() as *const __m128i) };
                let new_lo = _mm_shuffle_epi8(src_lo_v, shuf_lo);
                let new_hi = _mm_shuffle_epi8(src_hi_v, shuf_hi);
                let new_latches = _mm_unpacklo_epi64(new_lo, new_hi);
                let take_mask_v = unsafe { mask16_to_epi8(taken_mask) };
                let old_latches = unsafe { _mm_loadu_si128(latches.as_ptr() as *const __m128i) };
                let merged_latches = _mm_blendv_epi8(old_latches, new_latches, take_mask_v);
                unsafe { _mm_storeu_si128(latches.as_mut_ptr() as *mut __m128i, merged_latches) };
                latch_mask |= taken_mask;

                let rem_want = want_mask & !taken_mask;
                stalled_mask = waiting_mask | if take_n == ROUND_BYTES { rem_want } else { 0 };
            } else {
                let mut wm = want_mask;
                take_n = (wm.count_ones() as usize).min(ROUND_BYTES).min(avail);
                let mut taken_mask = 0u32;
                for &b in &src[src_pos..src_pos + take_n] {
                    let j = wm.trailing_zeros() as usize;
                    wm &= wm - 1;
                    taken_mask |= 1u32 << j;
                    latches[j] = b;
                }
                src_pos += take_n;
                latch_mask |= taken_mask;
                stalled_mask = waiting_mask | if take_n == ROUND_BYTES { wm } else { 0 };
            }

            // Phase B2: SIMD masked emit into records.
            let emit_mask = out_mask & !stalled_mask;
            if emit_mask != 0 {
                let block_base = (pos / PER) * stride;
                let sub = pos % PER;
                let outs_v = unsafe { _mm_loadu_si128(outs.as_ptr() as *const __m128i) };
                if PER == 1 {
                    if block_base + 16 <= records.len() {
                        let ptr = unsafe { records.as_mut_ptr().add(block_base) as *mut __m128i };
                        let old = unsafe { _mm_loadu_si128(ptr) };
                        let em_v = unsafe { mask16_to_epi8(emit_mask) };
                        let merged = _mm_blendv_epi8(old, outs_v, em_v);
                        unsafe { _mm_storeu_si128(ptr, merged) };
                    } else {
                        let rec = &mut records[block_base..block_base + stride];
                        let mut em = emit_mask;
                        while em != 0 {
                            let j = em.trailing_zeros() as usize;
                            em &= em - 1;
                            rec[j] = outs[j];
                        }
                    }
                } else if block_base + 32 <= records.len() {
                    let ptr = unsafe { records.as_mut_ptr().add(block_base) as *mut __m256i };
                    let old = unsafe { _mm256_loadu_si256(ptr) };
                    let mut vals = _mm256_cvtepu8_epi16(outs_v);
                    let mut em_v = _mm256_cvtepu8_epi16(unsafe { mask16_to_epi8(emit_mask) });
                    if sub != 0 {
                        vals = _mm256_slli_epi16(vals, 8);
                        em_v = _mm256_slli_epi16(em_v, 8);
                    }
                    let merged = _mm256_blendv_epi8(old, vals, em_v);
                    unsafe { _mm256_storeu_si256(ptr, merged) };
                } else {
                    let rec = &mut records[block_base..block_base + stride];
                    let mut em = emit_mask;
                    while em != 0 {
                        let j = em.trailing_zeros() as usize;
                        em &= em - 1;
                        rec[j * PER + sub] = outs[j];
                    }
                }
                out_mask &= !emit_mask;
                done |= emit_mask;
            }

            let mut moved = emit_mask != 0;
            if done == full {
                pos += 1;
                done = 0;
                moved = true;
            }
            idle = if take_n > 0 || moved { 0 } else { idle + 1 };
            if idle > 3 {
                return Err(Error("the stream ends early or is corrupt"));
            }
        }
        Ok(())
    }
}

// Blocks.

/// Spreads a 4-bit value's bits onto the even bit positions of a byte.
const SPREAD4: [u8; 16] = [
    0x00, 0x01, 0x04, 0x05, 0x10, 0x11, 0x14, 0x15, 0x40, 0x41, 0x44, 0x45, 0x50, 0x51, 0x54, 0x55,
];

/// The record's endpoint and index references.
#[inline(always)]
fn references(s: &[u8], paired: bool) -> (usize, usize) {
    let (d, ix) = if paired {
        (interleave(s[0], s[1]), interleave(s[2], s[3]))
    } else {
        (s[0], s[1])
    };
    let delta = (d >> 1) ^ (d & 1).wrapping_neg();
    (usize::from(ix.wrapping_add(delta)), usize::from(ix))
}

/// Two 4-bit symbols, the first on the even bits.
#[inline(always)]
fn interleave(a: u8, b: u8) -> u8 {
    SPREAD4[usize::from(a & 0xf)] | (SPREAD4[usize::from(b & 0xf)] << 1)
}

/// Block `i`'s reference `r`: 0 none, else `r` blocks back, before the first
/// block into the dictionary.
#[inline(always)]
fn pick<'a, T>(
    i: usize,
    r: usize,
    history: &'a [T],
    dictionary: &'a [T],
    zero: &'a T,
    refs: &mut [u64; 3],
) -> &'a T {
    match r {
        0 => {
            refs[0] += 1;
            zero
        }
        r if r <= i => {
            refs[1] += 1;
            &history[(i - r) % HISTORY]
        }
        r => {
            refs[2] += 1;
            &dictionary[r - i - 1]
        }
    }
}

/// Zigzag residual (0, -1, 1, -2, ...) modulo 2^bits.
#[inline(always)]
fn zz(v: u8, bits: u32) -> u8 {
    let mask = ((1u32 << bits) - 1) as u8;
    ((v >> 1) ^ if v & 1 != 0 { mask } else { 0 }) & mask
}

const BC1_EP_MASK: [u8; 8] = [0x1f, 0x3f, 0x1f, 0x1f, 0x3f, 0x1f, 0, 0];
const BC3_EP_MASK: [u8; 8] = [0x1f, 0x3f, 0x1f, 0x1f, 0x3f, 0x1f, 0xff, 0xff];
const BC4_EP_MASK: [u8; 8] = [0xff, 0xff, 0, 0, 0, 0, 0, 0];
const BC5_EP_MASK: [u8; 8] = [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0];

#[allow(clippy::too_many_arguments)]
fn plain<'a, const EP_N: usize, const IX3: usize, const IX2: usize, const PAIRED: bool>(
    records: impl Iterator<Item = &'a [u8]>,
    out: impl Iterator<Item = &'a mut [u8]>,
    dictionary: &[Plain],
    ep_mask: &[u8; 8],
    history: &mut Vec<Plain>,
    refs: &mut [u64; 3],
    residual: impl Fn(&[u8]) -> Plain,
    pack: impl Fn(&Plain, &mut [u8]),
) -> Result<(), Error> {
    if history.len() < HISTORY {
        history.resize(HISTORY, Plain::default());
    }
    let history = &mut history[..HISTORY];
    let zero = Plain::default();
    for (i, (s, block)) in records.zip(out).enumerate() {
        let (ep_ref, ix_ref) = references(s, PAIRED);
        let ep_ref = &pick(i, ep_ref, history, dictionary, &zero, refs).ep;
        let ix_ref = &pick(i, ix_ref, history, dictionary, &zero, refs).ix;
        let mut v = residual(s);
        for k in 0..EP_N {
            v.ep[k] = v.ep[k].wrapping_add(ep_ref[k]) & ep_mask[k];
        }
        for k in 0..IX3 {
            v.ix[k] = v.ix[k].wrapping_add(ix_ref[k]) & 7;
        }
        for k in IX3..IX3 + IX2 {
            v.ix[k] = v.ix[k].wrapping_add(ix_ref[k]) & 3;
        }
        history[i % HISTORY] = v;
        pack(&v, block);
    }
    Ok(())
}

/// 2-bit index residuals: one symbol per 2x2 quad.
fn quads(rank: &[u8; 256], s: &[u8], ix: &mut [u8]) {
    for (q, &sym) in s.iter().enumerate() {
        let v = rank[usize::from(sym)];
        let base = (q >> 1) * 8 + (q & 1) * 2;
        for (k, p) in [0, 1, 4, 5].into_iter().enumerate() {
            ix[base + p] = v >> (2 * k) & 3;
        }
    }
}

/// 3-bit index residuals: one symbol per two pixels in raster order.
fn pairs(rank: &[u8; 64], s: &[u8], ix: &mut [u8]) {
    for (k, &sym) in s.iter().enumerate() {
        let v = rank[usize::from(sym & 63)];
        ix[2 * k] = v & 7;
        ix[2 * k + 1] = v >> 4 & 7;
    }
}

fn bc1_residual(t: &Tables, s: &[u8]) -> Plain {
    let mut v = Plain::default();
    for (k, bits) in [5, 6, 5, 5, 6, 5].into_iter().enumerate() {
        v.ep[k] = zz(s[2 + k], bits);
    }
    quads(&t.rank1, &s[8..12], &mut v.ix);
    v
}

fn bc3_residual(t: &Tables, s: &[u8]) -> Plain {
    // Colour lanes carry each channel's two endpoints together.
    let mut v = Plain {
        ep: [
            zz(s[14], 5),
            zz(s[16], 6),
            zz(s[18], 5),
            zz(s[15], 5),
            zz(s[17], 6),
            zz(s[19], 5),
            zz(s[4], 8),
            zz(s[5], 8),
        ],
        ..Default::default()
    };
    pairs(&t.rank3a, &s[6..14], &mut v.ix[..16]);
    quads(&t.rank3c, &s[20..24], &mut v.ix[16..]);
    v
}

fn bc4_residual(t: &Tables, s: &[u8]) -> Plain {
    let mut v = Plain::default();
    v.ep[..2].copy_from_slice(&[zz(s[2], 8), zz(s[3], 8)]);
    pairs(&t.rank4, &s[4..12], &mut v.ix[..16]);
    v
}

fn bc5_residual(t: &Tables, s: &[u8]) -> Plain {
    let mut v = Plain::default();
    for k in 0..4 {
        v.ep[k] = zz(s[4 + k], 8);
    }
    pairs(&t.rank5, &s[8..24], &mut v.ix);
    v
}

/// Indices along the endpoint line -> BC1 and BC4 codes.
const BC1_CODE: [u32; 4] = [0, 2, 3, 1];
const BC4_CODE: [u64; 8] = [0, 2, 3, 4, 5, 6, 7, 1];

#[inline(always)]
fn bc1_color(ep: &[u8], ix: &[u8], out: &mut [u8]) {
    let c0 = u64::from(ep[0]) << 11 | u64::from(ep[1]) << 5 | u64::from(ep[2]);
    let c1 = u64::from(ep[3]) << 11 | u64::from(ep[4]) << 5 | u64::from(ep[5]);
    let ix: &[u8; 16] = ix[..16].try_into().unwrap();
    let mut bits = 0u32;
    for (p, &v) in ix.iter().enumerate() {
        bits |= BC1_CODE[usize::from(v & 3)] << (2 * p);
    }
    let word = c0 | (c1 << 16) | (u64::from(bits) << 32);
    out[..8].copy_from_slice(&word.to_le_bytes());
}

/// BC4 half: endpoints are kept 128 below their stored value.
#[inline(always)]
fn bc4_alpha(e0: u8, e1: u8, ix: &[u8], out: &mut [u8]) {
    let ix: &[u8; 16] = ix[..16].try_into().unwrap();
    let mut bits = 0u64;
    for (p, &v) in ix.iter().enumerate() {
        bits |= BC4_CODE[usize::from(v & 7)] << (16 + 3 * p);
    }
    let v = u64::from(e0 ^ 0x80) | u64::from(e1 ^ 0x80) << 8 | bits;
    out[..8].copy_from_slice(&v.to_le_bytes());
}

fn bc1_pack(v: &Plain, out: &mut [u8]) {
    bc1_color(&v.ep, &v.ix, out);
}

fn bc3_pack(v: &Plain, out: &mut [u8]) {
    bc4_alpha(v.ep[6], v.ep[7], &v.ix[..16], &mut out[..8]);
    bc1_color(&v.ep, &v.ix[16..], &mut out[8..]);
}

fn bc4_pack(v: &Plain, out: &mut [u8]) {
    bc4_alpha(v.ep[0], v.ep[1], &v.ix, out);
}

fn bc5_pack(v: &Plain, out: &mut [u8]) {
    bc4_alpha(v.ep[0], v.ep[1], &v.ix[..16], &mut out[..8]);
    bc4_alpha(v.ep[2], v.ep[3], &v.ix[16..], &mut out[8..]);
}

/// Precomputed even/odd zigzag-coded 4-bit residuals for every byte value.
const NIBBLES: [[i16; 2]; 256] = {
    let mut table = [[0i16; 2]; 256];
    let mut b = 0usize;
    while b < 256 {
        let mut even = 0u8;
        let mut odd = 0u8;
        let mut k = 0usize;
        while k < 4 {
            even |= (((b >> (2 * k)) & 1) as u8) << k;
            odd |= (((b >> (2 * k + 1)) & 1) as u8) << k;
            k += 1;
        }
        let ze = (even >> 1) as i16 ^ -((even & 1) as i16);
        let zo = (odd >> 1) as i16 ^ -((odd & 1) as i16);
        table[b] = [ze, zo];
        b += 1;
    }
    table
};

/// A byte's even and odd bits as two zigzag-coded 4-bit residuals.
#[inline(always)]
fn nibbles(b: u8, odd_first: bool) -> [i16; 2] {
    let [even, odd] = NIBBLES[usize::from(b)];
    if odd_first { [odd, even] } else { [even, odd] }
}

/// Little-endian bit writer for one 128-bit block.
#[derive(Default)]
struct Bits {
    v: u128,
    at: u32,
}

impl Bits {
    #[inline(always)]
    fn put(&mut self, value: u64, n: u32) {
        if n > 0 && self.at < 128 {
            self.v |= (u128::from(value) & ((1u128 << n) - 1)) << self.at;
        }
        self.at += n;
    }

    /// Writes `n` bits (`1..=64`) from `value`, assuming upper bits are already zero
    /// and `self.at + n <= 128`.
    #[inline(always)]
    fn put_raw(&mut self, value: u64, n: u32) {
        self.v |= u128::from(value) << self.at;
        self.at += n;
    }
}

// BC7.

/// Public BC7 anchor indices: second subset of two; second and third of three.
const ANCHOR2: [u8; 64] = [
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 2, 8, 2, 2, 8, 8, 15, 2, 8,
    2, 2, 8, 8, 2, 2, 15, 15, 6, 8, 2, 8, 15, 15, 2, 8, 2, 2, 2, 15, 15, 6, 6, 2, 6, 8, 15, 15, 2,
    2, 15, 15, 15, 15, 15, 2, 2, 15,
];
const ANCHOR3A: [u8; 64] = [
    3, 3, 15, 15, 8, 3, 15, 15, 8, 8, 6, 6, 6, 5, 3, 3, 3, 3, 8, 15, 3, 3, 6, 10, 5, 8, 8, 6, 8, 5,
    15, 15, 8, 15, 3, 5, 6, 10, 8, 15, 15, 3, 15, 5, 15, 15, 15, 15, 3, 15, 5, 5, 5, 8, 5, 10, 5,
    10, 8, 13, 15, 12, 3, 3,
];
const ANCHOR3B: [u8; 64] = [
    15, 8, 8, 3, 15, 15, 3, 8, 15, 15, 15, 15, 15, 15, 15, 8, 15, 8, 15, 3, 15, 8, 15, 8, 3, 15, 6,
    10, 15, 15, 10, 8, 15, 3, 15, 10, 10, 8, 9, 10, 6, 15, 8, 15, 3, 6, 6, 8, 15, 3, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 3, 15, 15, 8,
];

/// Endpoint bits of R G B A per mode (public), before p-bits and rotation.
const BC7_BITS: [[u8; 4]; 8] = [
    [4, 4, 4, 0],
    [6, 6, 6, 0],
    [5, 5, 5, 0],
    [7, 7, 7, 0],
    [5, 5, 5, 6],
    [7, 7, 7, 8],
    [7, 7, 7, 7],
    [5, 5, 5, 5],
];
/// Index bits of the primary and secondary sets per mode.
const BC7_INDEX: [[u8; 2]; 8] = [
    [3, 0],
    [3, 0],
    [2, 0],
    [2, 0],
    [3, 2],
    [2, 2],
    [4, 0],
    [2, 0],
];

fn pbits(mode: u16) -> bool {
    matches!(mode, 0 | 1 | 3 | 6 | 7)
}

/// Channel rotation bits; only BC7 modes 4 and 5 have a rotation field.
fn rotation(ctrl: u16) -> usize {
    if matches!(ctrl & 7, 4 | 5) {
        usize::from(ctrl >> 3 & 3)
    } else {
        0
    }
}

/// Channel precisions: the p-bit is red's lowest bit; rotation swaps alpha
/// with the rotated channel.
fn bc7_precision(ctrl: u16) -> [u8; 4] {
    let (mode, rot) = (ctrl & 7, rotation(ctrl));
    let mut p = BC7_BITS[usize::from(mode)];
    if rot != 0 {
        p.swap(3, rot - 1);
    } else if pbits(mode) {
        p[0] += 1;
    }
    p
}

fn bc7<'a>(
    records: impl Iterator<Item = &'a [u8]>,
    out: impl Iterator<Item = &'a mut [u8]>,
    t: &Tables,
    history: &mut Vec<(Bc7Ep, Bc7Ix)>,
    refs: &mut [u64; 3],
) -> Result<(), Error> {
    if history.len() < HISTORY {
        history.resize(HISTORY, (Bc7Ep::default(), Bc7Ix::default()));
    }
    let history = &mut history[..HISTORY];
    let zero = (Bc7Ep::default(), Bc7Ix::default());
    for (i, (s, block)) in records.zip(out).enumerate() {
        let (ep_ref, ix_ref) = references(s, true);
        let ctrl = t.ctrl7[usize::from(s[31] & 15) << 5 | usize::from(s[30] & 31)];
        if ctrl == 0 {
            return Err(Error("unused BC7 control code"));
        }
        let mode = usize::from(ctrl & 7);
        let subsets = usize::from((ctrl & 0xff) >> 6);
        let prec = bc7_precision(ctrl);
        let slot = i % HISTORY;
        // Compute endpoints into local row storage, then write only active rows into history.
        let r_ep = pick(i, ep_ref, history, &t.bc7, &zero, refs).0;
        let common = subsets.min(usize::from((r_ep.ctrl & 0xff) >> 6));
        let columns = if prec[3] > 0 { 8 } else { 6 };
        let dst_ep = &mut history[slot].0;
        dst_ep.ctrl = ctrl;
        if columns == 6 {
            // Clear alpha columns so a later mode-4..7 block referencing this
            // history slot sees 0 instead of stale alpha from 256 blocks ago.
            for row in 0..subsets {
                dst_ep.rows[row][6] = 0;
                dst_ep.rows[row][7] = 0;
            }
        }
        if subsets == 1 {
            let st0 = [s[4], s[5], s[6], s[7], s[8], s[9], s[10], s[11]];
            for c in 0..columns {
                let p = prec[c / 2];
                if p == 0 {
                    continue;
                }
                let sh = 16 - p;
                let mask = 0xffffu16 << sh;
                let v = st0[c];
                let residual = (u16::from(v >> 1) ^ (v & 1).wrapping_neg() as i8 as u16) << sh;
                dst_ep.rows[0][c] = (r_ep.rows[0][c] & mask).wrapping_add(residual);
            }
        } else {
            let three = subsets == 3;
            let or0 = |v: u8| if three { 0 } else { v };
            let if3 = |v: u8| if three { v } else { 0 };
            let stored = [
                [s[4], s[5], s[6], s[7], s[8], s[9], or0(s[10]), or0(s[11])],
                [
                    s[12],
                    s[13],
                    s[14],
                    s[15],
                    s[16],
                    s[17],
                    or0(s[18]),
                    or0(s[19]),
                ],
                [
                    s[20],
                    s[21],
                    if3(s[10]),
                    if3(s[11]),
                    if3(s[18]),
                    if3(s[19]),
                    0,
                    0,
                ],
            ];
            for c in 0..columns {
                let p = prec[c / 2];
                if p == 0 {
                    continue;
                }
                let sh = 16 - p;
                let mask = 0xffffu16 << sh;
                for (row, st) in stored.iter().enumerate().take(subsets) {
                    let v = st[c];
                    let residual = (u16::from(v >> 1) ^ (v & 1).wrapping_neg() as i8 as u16) << sh;
                    let base = r_ep.rows[if row < common { row } else { 0 }][c] & mask;
                    dst_ep.rows[row][c] = base.wrapping_add(residual);
                }
            }
        }
        let bits = BC7_INDEX[mode];
        let rx_bits = pick(i, ix_ref, history, &t.bc7, &zero, refs).1.bits;
        let rx_ix0 = if rx_bits[0] != 0 {
            match ix_ref {
                0 => [0i16; 16],
                r if r <= i => history[(i - r) % HISTORY].1.ix[0],
                r => t.bc7[r - i - 1].1.ix[0],
            }
        } else {
            [0i16; 16]
        };
        let rx_ix1 = if bits[1] != 0 && rx_bits[1] != 0 {
            match ix_ref {
                0 => [0i16; 16],
                r if r <= i => history[(i - r) % HISTORY].1.ix[1],
                r => t.bc7[r - i - 1].1.ix[1],
            }
        } else {
            [0i16; 16]
        };
        let dst_ix = &mut history[slot].1;
        dst_ix.bits = bits;
        let sets: [(usize, [usize; 4], &[i16; 16]); 2] = [
            (0, [22, 24, 26, 28], &rx_ix0),
            (1, [12, 14, 16, 20], &rx_ix1),
        ];
        for (set, offsets, r_set) in sets {
            let cur_bits = bits[set];
            if cur_bits == 0 {
                continue;
            }
            let cur_sh = 16 - cur_bits;
            let ref_bits = rx_bits[set];
            let has_ref = ref_bits != 0 && ref_bits <= 16;
            let ref_sh = if has_ref { 16 - ref_bits } else { 0 };
            let d_set = &mut dst_ix.ix[set];
            for (k, o) in offsets.into_iter().enumerate() {
                let odd_first = k < 3;
                let [a0, a1] = nibbles(s[o], odd_first);
                let [b0, b1] = nibbles(s[o + 1], odd_first);
                let base = 4 * k;
                if has_ref {
                    d_set[base] = (((a0 as u16) << cur_sh)
                        .wrapping_add((r_set[base] as u16) << ref_sh)
                        as i16)
                        >> cur_sh;
                    d_set[base + 1] = (((a1 as u16) << cur_sh)
                        .wrapping_add((r_set[base + 1] as u16) << ref_sh)
                        as i16)
                        >> cur_sh;
                    d_set[base + 2] = (((b0 as u16) << cur_sh)
                        .wrapping_add((r_set[base + 2] as u16) << ref_sh)
                        as i16)
                        >> cur_sh;
                    d_set[base + 3] = (((b1 as u16) << cur_sh)
                        .wrapping_add((r_set[base + 3] as u16) << ref_sh)
                        as i16)
                        >> cur_sh;
                } else {
                    d_set[base] = (((a0 as u16) << cur_sh) as i16) >> cur_sh;
                    d_set[base + 1] = (((a1 as u16) << cur_sh) as i16) >> cur_sh;
                    d_set[base + 2] = (((b0 as u16) << cur_sh) as i16) >> cur_sh;
                    d_set[base + 3] = (((b1 as u16) << cur_sh) as i16) >> cur_sh;
                }
            }
        }
        let (ep, ix) = &history[slot];
        bc7_pack(ep, ix, prec, block);
    }
    Ok(())
}

fn bc7_pack(ep: &Bc7Ep, ix: &Bc7Ix, prec: [u8; 4], out: &mut [u8]) {
    let ctrl = ep.ctrl;
    let mode = ctrl & 7;
    let subsets = usize::from((ctrl & 0xff) >> 6);
    let part = usize::from(ctrl >> 8 & 63);
    let rot = rotation(ctrl);
    let mut w = Bits::default();
    w.put_raw(1 << mode, u32::from(mode) + 1);
    match mode {
        0 => w.put_raw((part & 15) as u64, 4),
        1 | 2 | 3 | 7 => w.put_raw(part as u64, 6),
        4 => {
            w.put_raw(rot as u64, 2);
            w.put_raw(u64::from(ctrl >> 5 & 1), 1);
        }
        5 => w.put_raw(rot as u64, 2),
        _ => {}
    }
    let ends = 2 * subsets;
    let field = |row: usize, col: usize, p: u8| u64::from(ep.rows[row][col] >> (16 - p));
    let mut order = [0, 1, 2, 3];
    if rot != 0 {
        order.swap(3, rot - 1);
    }
    for ch in order {
        let p = prec[ch];
        if p == 0 {
            continue;
        }
        let drop = u32::from(ch == 0 && pbits(mode));
        let n = u32::from(p) - drop;
        for e in 0..ends {
            w.put_raw(field(e / 2, 2 * ch + e % 2, p) >> drop, n);
        }
    }
    match mode {
        1 => (0..subsets).for_each(|row| w.put_raw(field(row, 0, prec[0]) & 1, 1)),
        m if pbits(m) => (0..ends).for_each(|e| w.put_raw(field(e / 2, e % 2, prec[0]) & 1, 1)),
        _ => {}
    }
    let anchor_mask: u16 = match subsets {
        2 => 1u16 | (1u16 << ANCHOR2[part]),
        3 => 1u16 | (1u16 << ANCHOR3A[part]) | (1u16 << ANCHOR3B[part]),
        _ => 1u16,
    };
    let mut indices = |set: usize| {
        // Pack all 16 indices into one u64 (at most 63 bits) before one u128 shift.
        let bits = u32::from(ix.bits[set]);
        let vals = &ix.ix[set];
        if anchor_mask == 1 {
            let n0 = bits - 1;
            let mask0 = (1u64 << n0) - 1;
            let mask = (1u64 << bits) - 1;
            let mut packed = u64::from(vals[0] as u16) & mask0;
            let mut shift = n0;
            for &v in &vals[1..] {
                packed |= (u64::from(v as u16) & mask) << shift;
                shift += bits;
            }
            w.put_raw(packed, shift);
        } else {
            let mut packed = 0u64;
            let mut shift = 0u32;
            for (p, &v) in vals.iter().enumerate() {
                let n = bits - u32::from((anchor_mask >> p) & 1);
                let mask = (1u64 << n) - 1;
                packed |= (u64::from(v as u16) & mask) << shift;
                shift += n;
            }
            w.put_raw(packed, shift);
        }
    };
    match mode {
        4 => {
            indices(1);
            indices(0);
        }
        5 => {
            indices(0);
            indices(1);
        }
        _ => indices(0),
    }
    out.copy_from_slice(&w.v.to_le_bytes());
}

// BC6H.

/// Bits of endpoint 0, then of the other endpoints' R, G, B, per mode 1-14.
const BC6_BITS: [[u8; 4]; 15] = [
    [0; 4],
    [10, 5, 5, 5],
    [7, 6, 6, 6],
    [11, 5, 4, 4],
    [11, 4, 5, 4],
    [11, 4, 4, 5],
    [9, 5, 5, 5],
    [8, 6, 5, 5],
    [8, 5, 6, 5],
    [8, 5, 5, 6],
    [6, 6, 6, 6],
    [10, 10, 10, 10],
    [11, 9, 9, 9],
    [12, 8, 8, 8],
    [16, 4, 4, 4],
];
/// Mode code and its width, modes 1-14.
const BC6_CODE: [(u64, u32); 15] = [
    (0, 0),
    (0, 2),
    (1, 2),
    (2, 5),
    (6, 5),
    (10, 5),
    (14, 5),
    (18, 5),
    (22, 5),
    (26, 5),
    (30, 5),
    (3, 5),
    (7, 5),
    (11, 5),
    (15, 5),
];

/// A run of the public BC6H layout: `len` bits of channel `ch` (0-2; 3 is
/// the partition) of endpoint `ep`, from bit `first` up.
#[derive(Clone, Copy)]
struct Run {
    ch: u8,
    ep: u8,
    first: u8,
    len: u8,
}

const fn r(ch: u8, ep: u8, first: u8, len: u8) -> Run {
    Run { ch, ep, first, len }
}

const R: u8 = 0;
const G: u8 = 1;
const B: u8 = 2;
const D: Run = r(3, 0, 0, 5);

/// The header after the mode bits, per mode 1-14. Modes 13 and 14 write the
/// high base bits in ascending order (what the console's packer does).
#[rustfmt::skip]
const BC6_LAYOUT: [&[Run]; 15] = [
    &[],
    &[
        r(G, 2, 4, 1), r(B, 2, 4, 1), r(B, 3, 4, 1), r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10),
        r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4), r(G, 1, 0, 5), r(B, 3, 0, 1), r(G, 3, 0, 4),
        r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5), r(B, 3, 2, 1), r(R, 3, 0, 5),
        r(B, 3, 3, 1), D,
    ],
    &[
        r(G, 2, 5, 1), r(G, 3, 4, 1), r(G, 3, 5, 1), r(R, 0, 0, 7), r(B, 3, 0, 1), r(B, 3, 1, 1),
        r(B, 2, 4, 1), r(G, 0, 0, 7), r(B, 2, 5, 1), r(B, 3, 2, 1), r(G, 2, 4, 1), r(B, 0, 0, 7),
        r(B, 3, 3, 1), r(B, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 6), r(G, 2, 0, 4), r(G, 1, 0, 6),
        r(G, 3, 0, 4), r(B, 1, 0, 6), r(B, 2, 0, 4), r(R, 2, 0, 6), r(R, 3, 0, 6), D,
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 5), r(R, 0, 10, 1), r(G, 2, 0, 4),
        r(G, 1, 0, 4), r(G, 0, 10, 1), r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 4), r(B, 0, 10, 1),
        r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5), r(B, 3, 2, 1), r(R, 3, 0, 5), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 4), r(R, 0, 10, 1), r(G, 3, 4, 1),
        r(G, 2, 0, 4), r(G, 1, 0, 5), r(G, 0, 10, 1), r(G, 3, 0, 4), r(B, 1, 0, 4), r(B, 0, 10, 1),
        r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 4), r(B, 3, 0, 1), r(B, 3, 2, 1), r(R, 3, 0, 4),
        r(G, 2, 4, 1), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 4), r(R, 0, 10, 1), r(B, 2, 4, 1),
        r(G, 2, 0, 4), r(G, 1, 0, 4), r(G, 0, 10, 1), r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 5),
        r(B, 0, 10, 1), r(B, 2, 0, 4), r(R, 2, 0, 4), r(B, 3, 1, 1), r(B, 3, 2, 1), r(R, 3, 0, 4),
        r(B, 3, 4, 1), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 9), r(B, 2, 4, 1), r(G, 0, 0, 9), r(G, 2, 4, 1), r(B, 0, 0, 9), r(B, 3, 4, 1),
        r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4), r(G, 1, 0, 5), r(B, 3, 0, 1), r(G, 3, 0, 4),
        r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5), r(B, 3, 2, 1), r(R, 3, 0, 5),
        r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 8), r(G, 3, 4, 1), r(B, 2, 4, 1), r(G, 0, 0, 8), r(B, 3, 2, 1), r(G, 2, 4, 1),
        r(B, 0, 0, 8), r(B, 3, 3, 1), r(B, 3, 4, 1), r(R, 1, 0, 6), r(G, 2, 0, 4), r(G, 1, 0, 5),
        r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 6),
        r(R, 3, 0, 6), D,
    ],
    &[
        r(R, 0, 0, 8), r(B, 3, 0, 1), r(B, 2, 4, 1), r(G, 0, 0, 8), r(G, 2, 5, 1), r(G, 2, 4, 1),
        r(B, 0, 0, 8), r(G, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4),
        r(G, 1, 0, 6), r(G, 3, 0, 4), r(B, 1, 0, 5), r(B, 3, 1, 1), r(B, 2, 0, 4), r(R, 2, 0, 5),
        r(B, 3, 2, 1), r(R, 3, 0, 5), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 8), r(B, 3, 1, 1), r(B, 2, 4, 1), r(G, 0, 0, 8), r(B, 2, 5, 1), r(G, 2, 4, 1),
        r(B, 0, 0, 8), r(B, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 5), r(G, 3, 4, 1), r(G, 2, 0, 4),
        r(G, 1, 0, 5), r(B, 3, 0, 1), r(G, 3, 0, 4), r(B, 1, 0, 6), r(B, 2, 0, 4), r(R, 2, 0, 5),
        r(B, 3, 2, 1), r(R, 3, 0, 5), r(B, 3, 3, 1), D,
    ],
    &[
        r(R, 0, 0, 6), r(G, 3, 4, 1), r(B, 3, 0, 1), r(B, 3, 1, 1), r(B, 2, 4, 1), r(G, 0, 0, 6),
        r(G, 2, 5, 1), r(B, 2, 5, 1), r(B, 3, 2, 1), r(G, 2, 4, 1), r(B, 0, 0, 6), r(G, 3, 5, 1),
        r(B, 3, 3, 1), r(B, 3, 5, 1), r(B, 3, 4, 1), r(R, 1, 0, 6), r(G, 2, 0, 4), r(G, 1, 0, 6),
        r(G, 3, 0, 4), r(B, 1, 0, 6), r(B, 2, 0, 4), r(R, 2, 0, 6), r(R, 3, 0, 6), D,
    ],
    &[r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 10), r(G, 1, 0, 10), r(B, 1, 0, 10)],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 9), r(R, 0, 10, 1), r(G, 1, 0, 9),
        r(G, 0, 10, 1), r(B, 1, 0, 9), r(B, 0, 10, 1),
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 8), r(R, 0, 10, 2), r(G, 1, 0, 8),
        r(G, 0, 10, 2), r(B, 1, 0, 8), r(B, 0, 10, 2),
    ],
    &[
        r(R, 0, 0, 10), r(G, 0, 0, 10), r(B, 0, 0, 10), r(R, 1, 0, 4), r(R, 0, 10, 6), r(G, 1, 0, 4),
        r(G, 0, 10, 6), r(B, 1, 0, 4), r(B, 0, 10, 6),
    ],
];

fn bc6_index_bits(mode: u8) -> u8 {
    match mode {
        1..=10 => 3,
        11..=14 => 4,
        _ => 0,
    }
}

/// Spreads a byte's 8 bits onto the even bit positions of a `u16`.
const SPREAD8: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut b = 0usize;
    while b < 256 {
        let mut out = 0u16;
        let mut k = 0usize;
        while k < 8 {
            out |= (((b >> k) & 1) as u16) << (2 * k);
            k += 1;
        }
        table[b] = out;
        b += 1;
    }
    table
};

fn bc6<'a>(
    records: impl Iterator<Item = &'a [u8]>,
    out: impl Iterator<Item = &'a mut [u8]>,
    dictionary: &[(Bc6Ep, Bc6Ix)],
    history: &mut Vec<(Bc6Ep, Bc6Ix)>,
    refs: &mut [u64; 3],
) -> Result<(), Error> {
    if history.len() < HISTORY {
        history.resize(HISTORY, (Bc6Ep::default(), Bc6Ix::default()));
    }
    let history = &mut history[..HISTORY];
    let zero = (
        Bc6Ep::default(),
        Bc6Ix {
            mode: 11,
            ..Default::default()
        },
    );
    let z = |v: u16| (v >> 1) ^ (v & 1).wrapping_neg();
    let wide = |a: u8, b: u8| SPREAD8[usize::from(a)] | (SPREAD8[usize::from(b)] << 1);
    for (i, (s, block)) in records.zip(out).enumerate() {
        let (ep_ref, ix_ref) = references(s, true);
        let mode = s[30].wrapping_add(1);
        if !(1..=14).contains(&mode) {
            return Err(Error("BC6H mode out of range"));
        }
        let two = mode < 11;
        let shift = BC6_BITS[usize::from(mode)].map(|b| 16 - u32::from(b));
        let e0 = [wide(s[4], s[5]), wide(s[6], s[7]), wide(s[8], s[9])].map(z);
        let e1 = [wide(s[10], s[11]), wide(s[12], s[13]), wide(s[14], s[15])].map(z);
        let (e2, e3) = if two {
            (
                [s[16], s[18], s[20]].map(|v| z(v.into())),
                [s[17], s[19], s[21]].map(|v| z(v.into())),
            )
        } else {
            (e0, e1)
        };
        let r = &pick(i, ep_ref, history, dictionary, &zero, refs).0;
        let mut ep = Bc6Ep::default();
        // Endpoint 0 at the base precision, the others per channel; the
        // reference is cut by the mask after the sum.
        let mask = |sh: u32| 0xffffu16 << sh;
        for ((e, &r), res) in ep.e[0].iter_mut().zip(&r.e[0]).zip(e0) {
            *e = r.wrapping_add(res << shift[0]) & mask(shift[0]);
        }
        for (k, res) in [e1, e2, e3]
            .iter()
            .enumerate()
            .take(if two { 3 } else { 1 })
        {
            for c in 0..3 {
                ep.e[k + 1][c] =
                    r.e[k + 1][c].wrapping_add(res[c] << shift[1 + c]) & mask(shift[1 + c]);
            }
        }
        if !two {
            for c in 0..3 {
                ep.e[2][c] = (ep.e[0][c] >> shift[0]) << shift[1];
            }
            ep.e[3] = ep.e[1];
        }
        let rx = &pick(i, ix_ref, history, dictionary, &zero, refs).1;
        let bits = bc6_index_bits(mode);
        let cur_sh = 16 - bits;
        let ref_bits = bc6_index_bits(rx.mode);
        let has_ref = ref_bits != 0;
        let ref_sh = if has_ref { 16 - ref_bits } else { 0 };
        let mut ix = Bc6Ix {
            mode,
            ..Default::default()
        };
        for k in 0..8 {
            let [v0, v1] = nibbles(s[22 + k], k < 6);
            let p = 2 * k;
            if has_ref {
                ix.ix[p] = (((v0 as u16) << cur_sh).wrapping_add((rx.ix[p] as u16) << ref_sh)
                    as i16)
                    >> cur_sh;
                ix.ix[p + 1] =
                    (((v1 as u16) << cur_sh).wrapping_add((rx.ix[p + 1] as u16) << ref_sh) as i16)
                        >> cur_sh;
            } else {
                ix.ix[p] = (((v0 as u16) << cur_sh) as i16) >> cur_sh;
                ix.ix[p + 1] = (((v1 as u16) << cur_sh) as i16) >> cur_sh;
            }
        }
        history[i % HISTORY] = (ep, ix);
        // Fields: the working value has its top bit flipped.
        let field = |k: usize, c: usize| {
            let sh = if k == 0 { shift[0] } else { shift[1 + c] };
            u64::from((ep.e[k][c] ^ 0x8000) >> sh)
        };
        let mut w = Bits::default();
        let (code, n) = BC6_CODE[usize::from(mode)];
        w.put(code, n);
        let part = s[31] & 31;
        for run in BC6_LAYOUT[usize::from(mode)] {
            if run.ch == 3 {
                w.put(part.into(), 5);
            } else {
                w.put(
                    field(run.ep.into(), run.ch.into()) >> run.first,
                    run.len.into(),
                );
            }
        }
        let anchor = if two { ANCHOR2[usize::from(part)] } else { 0 };
        for (p, &v) in ix.ix.iter().enumerate() {
            let short = p == 0 || p == usize::from(anchor);
            let v = (v as u16).wrapping_add(1 << (bits - 1));
            w.put(v.into(), u32::from(bits) - u32::from(short));
        }
        block.copy_from_slice(&w.v.to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The format's own tables, from the file `VICTORY_BCPACK_TABLES` names
    /// (they are not part of the repository); none if it is not set, and the
    /// tests that want them check only the tables we made.
    fn named() -> Option<Tables> {
        let path = std::env::var_os("VICTORY_BCPACK_TABLES")?;
        Some(Tables::parse(&std::fs::read(path).expect("VICTORY_BCPACK_TABLES")).expect("the named tables parse"))
    }

    #[test]
    fn the_named_tables_parse() {
        let _ = named();
    }

    /// Tables we made: uniform models, identity ranks, a BC7 code per mode,
    /// empty dictionaries.
    fn tables() -> Vec<u8> {
        let mut t = Vec::new();
        for m in 0..MODELS {
            let g = m / 16;
            for b in 0..BUCKETS {
                let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
                t.extend_from_slice(&f.to_le_bytes());
            }
        }
        t.extend((0..=255u8).map(|v| v & 0x77)); // rank1 (unused by the tests beyond 2-bit fields)
        t.extend(0..64u8); // rank3a
        t.extend(0..=255u8); // rank3c
        t.extend((0..64u8).map(|v| (v & 7) | (v >> 3) << 4)); // rank4: low 3 bits, next 3 bits
        t.extend(0..64u8); // rank5
        for code in 0..512u16 {
            // Code c: mode 6 (one subset), the only one the tests use.
            let ctrl: u16 = if code == 0 { 0x46 } else { 0 };
            t.extend_from_slice(&ctrl.to_le_bytes());
        }
        t.resize(TABLES_SIZE, 0);
        t
    }

    /// A lane's symbols as one fragment: uniform model, rANS from 2^24, no
    /// reset, so the lane keeps 2^24 when it ends.
    fn fragment(width: u8, symbols: &[u8]) -> Vec<u8> {
        let f = 1u32 << (15 - width);
        let mut x = LOW;
        let mut bytes = Vec::new();
        for &s in symbols.iter().rev() {
            let (freq, start) = if s == 0 {
                (f - 1, 1)
            } else {
                (f, u32::from(s) * f)
            };
            while x >= (freq << 16) {
                bytes.push(x as u8);
                x >>= 8;
            }
            x = ((x / freq) << 16) + x % freq + start;
        }
        bytes.extend_from_slice(&x.to_le_bytes());
        bytes.reverse();
        let mut out = vec![0];
        if bytes.len() > 256 {
            out[0] |= 0x20;
            let n = bytes.len() - 257;
            out.extend_from_slice(&[n as u8, (n >> 8) as u8]);
        } else {
            out.push((bytes.len() - 1) as u8);
        }
        out.extend(bytes);
        out
    }

    /// Interleaves per-lane fragments the way the decoder takes bytes. A lane
    /// that has finished still asks: a filler fragment (two payload bytes)
    /// brings its state to 2^24 with a byte latched, which parks it for good.
    fn stream(t: &Tables, widths: &[u8], per: usize, records: &[Vec<u8>]) -> Vec<u8> {
        let stride = widths.len() * per;
        let mut queues: Vec<std::collections::VecDeque<u8>> = (0..widths.len())
            .map(|j| {
                let syms: Vec<u8> = records
                    .iter()
                    .flat_map(|r| r[j * per..j * per + per].to_vec())
                    .collect();
                let mut bytes = fragment(widths[j], &syms);
                bytes.extend([0, 1, 0, 0]);
                bytes.into()
            })
            .collect();
        let mut out = Vec::new();
        let mut check = vec![0; records.len() * stride];
        let fetch = |j: usize| {
            let b = queues[j]
                .pop_front()
                .expect("a parked lane asked for input");
            out.push(b);
            Some(b)
        };
        lanes(t, widths, per, records.len(), fetch, &mut check).unwrap();
        assert_eq!(check, records.concat());
        out
    }

    const BC4_LANES: [u8; 12] = [7, 7, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5];

    fn zigzag(v: i32) -> u8 {
        if v >= 0 {
            (2 * v) as u8
        } else {
            (-2 * v - 1) as u8
        }
    }

    #[test]
    fn bc4_blocks_with_and_without_references() {
        let t = Tables::parse(&tables()).unwrap();
        // Block 0: endpoints 10, -3 (+128 stored), indices p -> p & 7.
        let mut b0 = vec![0, 0, zigzag(10), zigzag(-3)];
        b0.extend((0..8).map(|k| ((2 * k) & 7) | ((2 * k + 1) & 7) << 3));
        // Block 1 refers to block 0 for both: residual endpoints +1, +1; indices +1.
        let mut b1 = vec![0, 1, zigzag(1), zigzag(1)];
        b1.extend((0..8).map(|_| 1 | 1 << 3));
        let src = stream(&t, &BC4_LANES, 1, &[b0, b1]);
        let mut dst = [0u8; 16];
        decode(4, &src, &mut dst, &t).unwrap();
        let block = |e0: u8, e1: u8, ix: &dyn Fn(usize) -> usize| {
            let bits = (0..16).fold(0u64, |a, p| a | BC4_CODE[ix(p)] << (16 + 3 * p));
            (u64::from(e0) | u64::from(e1) << 8 | bits).to_le_bytes()
        };
        assert_eq!(dst[..8], block(138, 125, &|p| p & 7));
        assert_eq!(dst[8..], block(139, 126, &|p| (p + 1) & 7));
    }

    #[test]
    fn lanes_take_bytes_in_schedule_order_and_long_fragments() {
        let t = Tables::parse(&tables()).unwrap();
        // Many blocks: long fragments (over 256 payload bytes) on the wide lanes.
        let records: Vec<Vec<u8>> = (0..400u32)
            .map(|i| {
                let mut r = vec![0, 0, (i * 7) as u8, (i * 13) as u8];
                r.extend((0..8).map(|k| ((i + k) * 5 % 64) as u8));
                r
            })
            .collect();
        let src = stream(&t, &BC4_LANES, 1, &records);
        let mut got = vec![0u8; records.len() * 12];
        let mut next = src.iter().copied();
        lanes(&t, &BC4_LANES, 1, records.len(), |_| next.next(), &mut got).unwrap();
        assert_eq!(got, records.concat());
    }

    #[test]
    fn bc7_mode6_block() {
        let t = Tables::parse(&tables()).unwrap();
        // Control code 0 -> mode 6; endpoints R 8 bits (p-bit low), G B A 7 bits.
        let mut s = vec![0u8; 32];
        s[4] = zigzag(0x55); // R0 = 0x55: field 0x2a, p-bit 1
        s[5] = zigzag(-1); // R1 = 0xff (8 bits)
        s[6] = zigzag(3);
        s[10] = zigzag(0x7f >> 1);
        let src = stream(
            &t,
            &[3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4],
            2,
            &[s],
        );
        let mut dst = [0u8; 16];
        decode(7, &src, &mut dst, &t).unwrap();
        let mut w = Bits::default();
        w.put(1 << 6, 7);
        for (v, n) in [
            (0x2a, 7),
            (0x7f, 7),
            (3, 7),
            (0, 7),
            (0, 7),
            (0, 7),
            (0x3f, 7),
            (0, 7),
        ] {
            w.put(v, n);
        }
        w.put(1, 1);
        w.put(1, 1);
        assert_eq!(dst, w.v.to_le_bytes());
    }

    #[test]
    fn bc7_rotation_applies_only_to_modes_4_and_5() {
        const BC7_WIDTHS: [u8; 16] = [3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4];
        const CTRL7_OFFSET: usize = MODELS * BUCKETS * 2 + 256 + 64 + 256 + 64 + 64;
        let tables_for = |ctrl: u16| {
            let mut raw = tables();
            raw[CTRL7_OFFSET..CTRL7_OFFSET + 2].copy_from_slice(&ctrl.to_le_bytes());
            let t = Tables::parse(&raw).unwrap();
            assert_eq!(t.ctrl7[0], ctrl);
            t
        };

        let mut record = vec![0u8; 32];
        for (i, &val) in [11, 23, 5, 19, 13, 29, 7, 17, 3, 25, 9, 21, 15, 31, 1, 12]
            .iter()
            .enumerate()
        {
            record[4 + i] = zigzag(val);
        }
        record[20] = zigzag(6);
        record[21] = zigzag(14);

        // Modes without a BC7 rotation field must ignore ctrl bits 4:3 instead of
        // panicking on shift overflow (modes 0/1/3 with rot=1) or corrupting channels.
        for (mode, subsets) in [(0u16, 3u16), (1, 2), (2, 3), (3, 2), (6, 1), (7, 2)] {
            let base_ctrl = (subsets << 6) | mode;
            let base_tables = tables_for(base_ctrl);
            let base_src = stream(&base_tables, &BC7_WIDTHS, 2, std::slice::from_ref(&record));
            let mut want = [0u8; 16];
            decode(7, &base_src, &mut want, &base_tables).unwrap();

            for rot in 1..=3u16 {
                let ctrl = base_ctrl | (rot << 3);
                let t = tables_for(ctrl);
                let src = stream(&t, &BC7_WIDTHS, 2, std::slice::from_ref(&record));
                let mut got = [0u8; 16];
                decode(7, &src, &mut got, &t).unwrap();
                assert_eq!(got, want, "mode {mode} rot {rot}");
                assert_eq!(
                    bc7_precision(ctrl),
                    bc7_precision(base_ctrl),
                    "mode {mode} rot {rot}"
                );
            }
        }

        // Modes 4 and 5 do have a 2-bit rotation field: rotation swaps alpha with channel rot-1.
        for (mode, base_bits) in [(4u16, [5u8, 5, 5, 6]), (5u16, [7u8, 7, 7, 8])] {
            for rot in 1..=3usize {
                let ctrl = (1 << 6) | ((rot as u16) << 3) | mode;
                let mut expected_prec = base_bits;
                expected_prec.swap(3, rot - 1);
                assert_eq!(bc7_precision(ctrl), expected_prec, "mode {mode} rot {rot}");
            }

            // Decode mode 4/5 with rot=1 (swap R and A) and check the packed BC7 block.
            let ctrl = (1 << 6) | (1 << 3) | mode;
            let t = tables_for(ctrl);
            let mut s = vec![0u8; 32];
            s[4] = zigzag(0x21); // stored R0 (holds alpha precision after rot=1)
            s[5] = zigzag(0x12); // stored R1
            s[6] = zigzag(0x05); // stored G0
            s[7] = zigzag(0x06); // stored G1
            s[8] = zigzag(0x09); // stored B0
            s[9] = zigzag(0x0a); // stored B1
            s[10] = zigzag(0x0d); // stored A0 (holds color precision after rot=1)
            s[11] = zigzag(0x0e); // stored A1
            let src = stream(&t, &BC7_WIDTHS, 2, &[s]);
            let mut dst = [0u8; 16];
            decode(7, &src, &mut dst, &t).unwrap();

            let color_bits = u32::from(base_bits[0]);
            let alpha_bits = u32::from(base_bits[3]);
            let mut w = Bits::default();
            w.put(1 << mode, u32::from(mode) + 1);
            w.put(1, 2); // rotation = 1
            if mode == 4 {
                w.put(0, 1); // indexSelectionBit = 0
            }
            // Endpoint order after rot=1 swaps indices 3 and 0: [3 (R), 1 (G), 2 (B), 0 (A)].
            for (v, n) in [
                (0x0d, color_bits),
                (0x0e, color_bits),
                (0x05, color_bits),
                (0x06, color_bits),
                (0x09, color_bits),
                (0x0a, color_bits),
                (0x21, alpha_bits),
                (0x12, alpha_bits),
            ] {
                w.put(v, n);
            }
            assert_eq!(dst, w.v.to_le_bytes(), "mode {mode} rot 1");
        }
    }

    #[test]
    fn malformed_input_is_an_error() {
        let t = Tables::parse(&tables()).unwrap();
        let records: Vec<Vec<u8>> = (0..64u8)
            .map(|i| vec![0, 0, i, i, 1, 2, 3, 4, 5, 6, 7, 8])
            .collect();
        let src = stream(&t, &BC4_LANES, 1, &records);
        let mut dst = vec![0u8; 64 * 8];
        decode(4, &src, &mut dst, &t).unwrap();
        // Truncated.
        assert!(decode(4, &src[..src.len() / 2], &mut dst, &t).is_err());
        // Headers promising more payload than the stream holds. (Other corrupt
        // headers decode to garbage: the format has no redundancy.)
        let headers = [[0x30; 8], [0xff; 8]].concat();
        assert!(decode(4, &headers, &mut dst[..8], &t).is_err());
        assert!(decode(4, &[], &mut dst, &t).is_err());
        // Destination not a whole number of blocks, empty, more blocks than coded.
        assert!(decode(4, &src, &mut dst[..12], &t).is_err());
        assert!(decode(4, &src, &mut [], &t).is_err());
        assert!(decode(4, &src, &mut vec![0u8; 65 * 8], &t).is_err());
        // Unsupported formats, bad tables.
        assert!(decode(2, &src, &mut dst, &t).is_err());
        assert!(Tables::parse(&[0; 16]).is_err());
        let mut no_tiling = tables();
        no_tiling[0] = 1;
        assert!(Tables::parse(&no_tiling).is_err());
    }

    #[test]
    fn noise_never_panics() {
        let t = Tables::parse(&tables()).unwrap();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for round in 0..300 {
            let len = round * 7 % 900;
            let src: Vec<u8> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            for bc in [1, 3, 4, 5, 6, 7] {
                let mut dst = vec![0u8; 16 * (1 + round % 40)];
                let _ = decode(bc, &src, &mut dst, &t);
            }
        }
    }

    /// The window table finds the bucket a scan of the starts finds, for
    /// every slot of every model, in the shipped tables and in ours (whose
    /// buckets are wide) and in tables whose buckets are one slot wide.
    #[test]
    fn bucket_lookup_matches_a_scan_of_the_starts() {
        let mut narrow = tables();
        for m in 0..MODELS {
            // Buckets 1.. of one slot each where they fit; bucket 0 takes the rest.
            let used = m / 16 + 2;
            let rest = (1u32 << 16) - (1..used).map(|b| 1u32 << (b - 1)).sum::<u32>();
            for b in 0..used {
                let f = if b == 0 { rest } else { 1 };
                narrow[(m * BUCKETS + b) * 2..][..2].copy_from_slice(&(f as u16).to_le_bytes());
            }
        }
        for t in named()
            .into_iter()
            .chain([Tables::parse(&tables()).unwrap(), Tables::parse(&narrow).unwrap()])
        {
            for model in 0..MODELS as u8 {
                let start = &t.start[usize::from(model)];
                for slot in 0..1u32 << 16 {
                    let scan = start[1..].iter().filter(|&&s| s <= slot).count();
                    assert_eq!(
                        bucket_of(&t, model, slot),
                        scan,
                        "model {model} slot {slot}"
                    );
                }
            }
        }
    }

    /// One rANS decode as first written: scan for the bucket, divide for the
    /// symbol, rebuild its frequency and start from the symbol.
    fn reference_decode(t: &Tables, model: u8, x: u32) -> (u8, u32) {
        let (freq, start) = (&t.freq[usize::from(model)], &t.start[usize::from(model)]);
        let slot = x & 0xffff;
        let b = start[1..BUCKETS].iter().filter(|&&s| s <= slot).count();
        let sym = match b {
            0 => 0,
            1 => 1,
            _ => (1u32 << (b - 1)) + (slot - start[b]) / freq[b],
        } as u8;
        let (f, c) = if sym == 0 {
            (freq[0] - 1, 1)
        } else {
            let k = (8 - sym.leading_zeros()) as usize;
            let f = freq[k];
            (
                f,
                ((u32::from(sym) - (1 << (k - 1))) * f + start[k]) & 0xffff,
            )
        };
        (
            sym,
            (x >> 16).wrapping_mul(f).wrapping_sub(c).wrapping_add(slot),
        )
    }

    /// A payload step decodes the symbol and state the first version did, for
    /// every model and slot of the shipped tables and ours, at assorted states.
    #[test]
    fn payload_step_matches_the_reference_decode() {
        for t in named().into_iter().chain([Tables::parse(&tables()).unwrap()]) {
            for model in 0..MODELS as u8 {
                for high in [0x100u32, 0x1234, 0xffff] {
                    for slot in 0..1u32 << 16 {
                        let x = high << 16 | slot;
                        if x <= LOW {
                            continue;
                        }
                        let mut lane = Lane {
                            phase: 3,
                            model,
                            x,
                            left: 1,
                            ..Default::default()
                        };
                        lane.step(&t).unwrap();
                        let (sym, next) = reference_decode(&t, model, x);
                        assert_eq!(
                            (lane.out, lane.x),
                            (Some(sym), next),
                            "model {model} x {x:#x}"
                        );
                    }
                }
            }
        }
    }

    /// Pseudo-random records that fit each lane's alphabet; BC7 keeps control
    /// code 0 (mode 6), the only one the synthetic tables define.
    fn random_records(widths: &[u8], per: usize, blocks: usize, bc7: bool) -> Vec<Vec<u8>> {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        (0..blocks)
            .map(|_| {
                let mut r: Vec<u8> = (0..widths.len() * per)
                    .map(|k| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        let alphabet = 1u32 << (widths[k / per] + 1);
                        (seed as u32 % alphabet) as u8
                    })
                    .collect();
                if bc7 {
                    r[30] = 0;
                    r[31] = 0;
                }
                r
            })
            .collect()
    }

    /// The fast paths decode exactly what one lane step at a time does, on
    /// every format's lane layout, with short and long fragments.
    #[test]
    fn every_layout_round_trips_through_the_lanes() {
        let t = Tables::parse(&tables()).unwrap();
        let layouts: [(&[u8], usize); 6] = [
            (&[7, 7, 4, 5, 4, 4, 5, 4, 7, 7, 7, 7], 1),
            (&[3, 3, 7, 5, 5, 5, 5, 4, 5, 4, 7, 7], 2),
            (&BC4_LANES, 1),
            (&[3, 3, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5], 2),
            (&[3, 3, 7, 7, 7, 4, 4, 4, 5, 5, 5, 7, 7, 7, 7, 4], 2),
            (&[3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4], 2),
        ];
        for (widths, per) in layouts {
            for blocks in [1, 2, 17, 300, 1000] {
                let records = random_records(widths, per, blocks, false);
                let src = stream(&t, widths, per, &records);
                let mut got = vec![0u8; records.concat().len()];
                let mut next = src.iter().copied();
                lanes(&t, widths, per, blocks, |_| next.next(), &mut got).unwrap();
                assert_eq!(got, records.concat(), "{widths:?} x{per}, {blocks} blocks");
            }
        }
    }

    /// Both the scalar and AVX2 specialized slice lane decoders match the
    /// reference `lanes` decoder bit-for-bit across every BC1/3/4/5/6/7 layout.
    #[test]
    fn fast_lane_decoders_match_reference_across_every_layout() {
        let t = Tables::parse(&tables()).unwrap();
        for blocks in [1, 2, 17, 300, 1000] {
            for (widths, per) in [
                (&BC1_WIDTHS[..], 1usize),
                (&BC3_WIDTHS[..], 2),
                (&BC4_WIDTHS[..], 1),
                (&BC5_WIDTHS[..], 2),
                (&BC6_WIDTHS[..], 2),
                (&BC7_WIDTHS[..], 2),
            ] {
                let records = random_records(widths, per, blocks, false);
                let want = records.concat();
                let src = stream(&t, widths, per, &records);
                let mut got_fast = vec![0u8; want.len()];
                let mut got_scalar = vec![0u8; want.len()];
                match (widths.len(), per) {
                    (12, 1) => {
                        let w: &[u8; 12] = widths.try_into().unwrap();
                        lanes_slice::<12, 1>(&t, w, blocks, &src, &mut got_fast).unwrap();
                        lanes_slice_scalar::<12, 1>(&t, w, blocks, &src, &mut got_scalar).unwrap();
                    }
                    (12, 2) => {
                        let w: &[u8; 12] = widths.try_into().unwrap();
                        lanes_slice::<12, 2>(&t, w, blocks, &src, &mut got_fast).unwrap();
                        lanes_slice_scalar::<12, 2>(&t, w, blocks, &src, &mut got_scalar).unwrap();
                    }
                    (16, 2) => {
                        let w: &[u8; 16] = widths.try_into().unwrap();
                        lanes_slice::<16, 2>(&t, w, blocks, &src, &mut got_fast).unwrap();
                        lanes_slice_scalar::<16, 2>(&t, w, blocks, &src, &mut got_scalar).unwrap();
                    }
                    _ => unreachable!(),
                }
                assert_eq!(got_fast, want, "fast {widths:?} x{per}, {blocks} blocks");
                assert_eq!(
                    got_scalar, want,
                    "scalar {widths:?} x{per}, {blocks} blocks"
                );
            }
        }
    }

    /// Regression test: when a no-alpha BC7 mode (0..3) overwrites a history
    /// slot previously occupied by an alpha mode (4..7) 256 blocks earlier, a
    /// subsequent alpha mode referencing that slot must see zero alpha rather
    /// than stale alpha from the earlier occupant.
    #[test]
    fn bc7_history_wrap_clears_alpha_across_all_modes() {
        // (It needs a control code for every BC7 mode: the format's tables,
        // from VICTORY_BCPACK_TABLES. Ours hold one, so without them it does
        // not run.)
        let Some(t) = named() else {
            return;
        };
        // Find one valid ctrl7 code for each of the 8 BC7 modes (0..8).
        let mut mode_code = [0usize; 8];
        for (code, &ctrl) in t.ctrl7.iter().enumerate() {
            if ctrl != 0 {
                let m = usize::from(ctrl & 7);
                if mode_code[m] == 0 {
                    mode_code[m] = code;
                }
            }
        }
        assert!(mode_code.iter().all(|&c| t.ctrl7[c] != 0));

        let blocks = 520usize;
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        let mut records = Vec::with_capacity(blocks);
        for i in 0..blocks {
            let mut r = vec![0u8; 32];
            for b in &mut r {
                *b = next();
            }
            // Block 0..255: alpha modes (4..7). Block 256..300: no-alpha modes (0..3)
            // overwriting the same history slots. Block 301..519: alpha modes referencing
            // the recently overwritten no-alpha slots (ep_ref = 1..40).
            let m = if i < 256 {
                4 + (i % 4)
            } else if i < 300 {
                i % 4
            } else {
                4 + (i % 4)
            };
            let code = mode_code[m];
            r[30] = (code & 31) as u8;
            r[31] = ((code >> 5) & 15) as u8;
            if i >= 300 {
                // Force ix_ref = 1, delta = 0 -> ep_ref = 1 (pointing at a recent slot).
                r[0] = 0;
                r[1] = 0;
                r[2] = 1;
                r[3] = 0;
            }
            records.push(r);
        }

        // Reference decode using fresh zeroed Bc7Ep per block.
        let mut want = vec![0u8; blocks * 16];
        {
            let mut history = vec![(Bc7Ep::default(), Bc7Ix::default()); HISTORY];
            let zero = (Bc7Ep::default(), Bc7Ix::default());
            let mut refs = [0u64; 3];
            for (i, (s, block)) in records.iter().zip(want.chunks_exact_mut(16)).enumerate() {
                let (ep_ref, ix_ref) = references(s, true);
                let ctrl = t.ctrl7[usize::from(s[31] & 15) << 5 | usize::from(s[30] & 31)];
                let mode = usize::from(ctrl & 7);
                let subsets = usize::from((ctrl & 0xff) >> 6);
                let prec = bc7_precision(ctrl);
                let three = subsets == 3;
                let or0 = |v: u8| if three { 0 } else { v };
                let if3 = |v: u8| if three { v } else { 0 };
                let stored = [
                    [s[4], s[5], s[6], s[7], s[8], s[9], or0(s[10]), or0(s[11])],
                    [
                        s[12],
                        s[13],
                        s[14],
                        s[15],
                        s[16],
                        s[17],
                        or0(s[18]),
                        or0(s[19]),
                    ],
                    [
                        s[20],
                        s[21],
                        if3(s[10]),
                        if3(s[11]),
                        if3(s[18]),
                        if3(s[19]),
                        0,
                        0,
                    ],
                ];
                let r = &pick(i, ep_ref, &history, &t.bc7, &zero, &mut refs).0;
                let mut ep = Bc7Ep {
                    ctrl,
                    ..Default::default()
                };
                let common = subsets.min(usize::from((r.ctrl & 0xff) >> 6));
                let columns = if prec[3] > 0 { 8 } else { 6 };
                for c in 0..columns {
                    let p = prec[c / 2];
                    if p == 0 {
                        continue;
                    }
                    let mask = 0xffffu16 << (16 - p);
                    for (row, st) in stored.iter().enumerate().take(subsets) {
                        let v = st[c];
                        let residual =
                            (u16::from(v >> 1) ^ (v & 1).wrapping_neg() as i8 as u16) << (16 - p);
                        let base = r.rows[if row < common { row } else { 0 }][c] & mask;
                        ep.rows[row][c] = base.wrapping_add(residual);
                    }
                }
                let bits = BC7_INDEX[mode];
                let rx = &pick(i, ix_ref, &history, &t.bc7, &zero, &mut refs).1;
                let mut ix = Bc7Ix {
                    bits,
                    ..Default::default()
                };
                for (set, offsets) in [[22, 24, 26, 28], [12, 14, 16, 20]].into_iter().enumerate() {
                    if bits[set] == 0 {
                        continue;
                    }
                    for (k, o) in offsets.into_iter().enumerate() {
                        for (b, &byte) in s[o..o + 2].iter().enumerate() {
                            let pair = nibbles(byte, k < 3);
                            for (h, &v) in pair.iter().enumerate() {
                                let p = 4 * k + 2 * b + h;
                                let cur_sh = 16 - bits[set];
                                let ref_up = if rx.bits[set] == 0 {
                                    0u16
                                } else {
                                    (rx.ix[set][p] as u16) << (16 - rx.bits[set])
                                };
                                let sum = ((v as u16) << cur_sh).wrapping_add(ref_up) as i16;
                                ix.ix[set][p] = sum >> cur_sh;
                            }
                        }
                    }
                }
                history[i % HISTORY] = (ep, ix);
                bc7_pack(&ep, &ix, prec, block);
            }
        }

        // Fast `bc7` with reused history buffer, run twice to verify scratch reuse.
        let mut scratch_hist = Vec::new();
        for run in 0..2 {
            let mut got = vec![0u8; blocks * 16];
            let mut refs = [0u64; 3];
            bc7(
                records.iter().map(Vec::as_slice),
                got.chunks_exact_mut(16),
                &t,
                &mut scratch_hist,
                &mut refs,
            )
            .unwrap();
            assert_eq!(got, want, "BC7 mismatch on run {run}");
        }
    }

    /// Decode throughput on synthetic streams (no game data):
    /// `cargo test --release -p victory-formats bcpack_throughput -- --ignored --nocapture`.
    #[test]
    #[ignore = "benchmark"]
    fn bcpack_throughput() {
        let t = Tables::parse(&tables()).unwrap();
        let cases: [(u8, &[u8], usize, usize); 3] = [
            (1, &[7, 7, 4, 5, 4, 4, 5, 4, 7, 7, 7, 7], 1, 8),
            (4, &BC4_LANES, 1, 8),
            (7, &[3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4], 2, 16),
        ];
        for (bc, widths, per, block) in cases {
            // One fragment per lane holds at most 65792 bytes.
            let blocks = 1 << 14;
            let records = random_records(widths, per, blocks, bc == 7);
            let src = stream(&t, widths, per, &records);
            let mut dst = vec![0u8; blocks * block];
            decode(bc, &src, &mut dst, &t).unwrap();
            let runs = 40;
            let started = std::time::Instant::now();
            for _ in 0..runs {
                decode(bc, std::hint::black_box(&src), &mut dst, &t).unwrap();
            }
            let secs = started.elapsed().as_secs_f64() / f64::from(runs);
            println!(
                "BC{bc}: {blocks} blocks, {:.1} MB out/s, {:.1} ns/block",
                (blocks * block) as f64 / secs / 1e6,
                secs * 1e9 / blocks as f64
            );
        }
    }

    /// Compares with reference outputs made outside the repository:
    /// `VICTORY_BCPACK_TABLES` (the table file) and `VICTORY_BCPACK_CASES`, a
    /// directory of `<name>.bc<n>` packed chunks with `<name>.out` beside them.
    #[test]
    #[ignore = "needs the format tables and reference chunks"]
    fn reference_chunks() {
        let tables = std::env::var_os("VICTORY_BCPACK_TABLES").expect("VICTORY_BCPACK_TABLES");
        let cases = std::env::var_os("VICTORY_BCPACK_CASES").expect("VICTORY_BCPACK_CASES");
        let t = Tables::parse(&std::fs::read(tables).unwrap()).unwrap();
        let mut n = 0;
        for entry in std::fs::read_dir(cases).unwrap() {
            let path = entry.unwrap().path();
            let Some(bc) = path
                .extension()
                .and_then(|e| e.to_str()?.strip_prefix("bc")?.parse().ok())
            else {
                continue;
            };
            let want = std::fs::read(path.with_extension("out")).unwrap();
            let mut got = vec![0u8; want.len()];
            decode(bc, &std::fs::read(&path).unwrap(), &mut got, &t).unwrap();
            assert!(got == want, "{}", path.display());
            n += 1;
        }
        assert!(n > 0);
    }

    /// A dictionary entry stands in for a block the decoder made: a set with
    /// 0 index bits holds no indices, and pixel 0 is the anchor (top bit clear).
    #[test]
    fn bc7_dictionary_indices_line_up() {
        // (Ours have empty dictionaries: only the format's say anything.)
        let Some(t) = named() else {
            return;
        };
        for (k, (_, ix)) in t.bc7.iter().enumerate() {
            let anchor = 0..1 << (ix.bits[0] - 1);
            let ok = (ix.bits[1] != 0 || ix.ix[1] == [0; 16]) && anchor.contains(&ix.ix[0][0]);
            assert!(ok, "entry {k}: {:?}", ix.ix);
        }
    }
}
