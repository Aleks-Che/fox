//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VICTORY_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, Once, OnceLock, RwLock};
use std::time::Duration;

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a block; pieces of more than half of one are not pooled (with
/// blocks made ahead, [`ahead`]: of more than one). Texture blocks in the
/// card's memory take [`texture_block`] instead.
const BLOCK: u64 = 64 << 20;

/// Bytes of a texture block in the card's memory: `VICTORY_TEXTURE_BLOCK_MB`
/// (a power of two from 4 to 256; 64, [`BLOCK`], unless given).
///
/// A block goes back to the card only when no texture is left in it. Smaller
/// blocks empty out more often when the card is near its budget.
fn texture_block() -> u64 {
    static SIZE: OnceLock<u64> = OnceLock::new();
    *SIZE.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_BLOCK_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|mb| mb.is_power_of_two() && (4..=256).contains(mb))
            .map_or(BLOCK, |mb| mb << 20)
    })
}

/// Whether a piece is cut from the fullest block it fits in, not the first
/// (`VICTORY_POOL_PACK=1`; off unless asked for): the emptiest blocks are
/// left to drain, so that they go back whole.
fn pack() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_PACK").is_some_and(|v| v == "1"))
}

/// Whether a texture goes into the newest block of the card's memory that has
/// a place for it, and into a new block when none of the newest has, while
/// the card has room (`VICTORY_POOL_ARRIVAL=1`; off unless set). Only when the
/// card has no room do the holes of older blocks take new textures.
fn arrival() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_ARRIVAL").is_some_and(|v| v == "1"))
}

/// Since the start, of the card's texture blocks: pieces put in the newest
/// block ([`arrival`]), blocks made for them, and blocks let go.
static ARRIVALS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Bytes of a PC-memory texture block; smaller so commit pressure does not
/// block pooling or force individual committed allocations.
const PC_BLOCK: u64 = 16 << 20;
/// Blocks with nothing in them that are kept. This and the other counts of
/// kept blocks ([`SPARE_KEPT`], [`kept_for`], [`ahead`], [`SPARES`]) are of
/// 64 MiB ([`BLOCK`]); a texture pool of smaller blocks keeps as many bytes in
/// more of them ([`Pool::scale`]).
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 1 GiB of them (enough for
/// `VICTORY_RIPE_BLOCKS = 12` without hoarding 4 GiB of idle heaps).
const SPARE_KEPT: usize = 16;
/// The same of blocks of staging buffers, which are the PC's memory: run
/// crash-1 held 5.2 GB of them.
const STAGING_KEPT: usize = 8;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`kept_for`] below 78 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let pressure = crate::residency::pressured();
    let limit = spares(memory, crate::host::keep_freed() && !pressure);
    SPARES.store(limit, Ordering::Relaxed);
    let tick = now();
    // A full pool can become idle while another subsystem needs the VRAM.
    // A busy allocator observes the new limit on its next allocation or tick.
    if let Ok(mut pool) = TEXTURES.try_lock() {
        pool.reclaim(tick, limit, true);
    }
    let limited = crate::residency::limited_host_ram();
    let critical = crate::residency::critical_commit();
    if let Ok(mut pool) = STAGING.try_lock() {
        let staging_limit = if critical {
            0
        } else if pressure {
            1
        } else if limited {
            // 32 GB of RAM or less: two (avoids exhausting shared L0/commit on 16-32 GB PCs).
            2
        } else {
            STAGING_KEPT.min(limit)
        };
        pool.reclaim(tick, staging_limit, true);
    }
    if let Ok(mut pool) = PC_TEXTURES.try_lock() {
        let pc_limit = if critical {
            0
        } else if pressure {
            1
        } else if limited {
            2
        } else {
            STAGING_KEPT.min(limit)
        };
        pool.reclaim(tick, pc_limit, true);
    }
}

fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 78 => kept_for(budget),
        _ => SPARE,
    }
}

/// Empty blocks kept while the card has room: [`SPARE_KEPT`], or below a
/// 12 GiB budget a tenth of it (an 8 GB card's 5.5 GB budget: 8 blocks).
fn kept_for(budget: u64) -> usize {
    if budget >= 12 << 30 {
        return SPARE_KEPT;
    }
    ((budget / 10 / BLOCK) as usize).clamp(SPARE, SPARE_KEPT)
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 2500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
fn ahead() -> usize {
    static AHEAD: OnceLock<usize> = OnceLock::new();
    *AHEAD.get_or_init(|| std::env::var("VICTORY_RIPE_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(12))
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0 };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)) }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch; their
/// total free bytes; and `max_free`, the largest contiguous free range for O(1)
/// block skip (#870).
struct Ranges {
    free: BTreeMap<u64, u64>,
    total: u64,
    max_free: u64,
}

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges {
            free: BTreeMap::from([(0, size)]),
            total: size,
            max_free: size,
        }
    }

    /// The tightest place for `len` bytes at a multiple of `align` (best fit):
    /// the free range with the least left after placing the piece. Keeps large
    /// free ranges intact for large textures instead of chipping them with
    /// small ones. Returns the free range's start and length, and the place.
    fn place(&self, len: u64, align: u64) -> Option<(u64, u64, u64)> {
        if self.max_free < len {
            return None;
        }
        let mut best: Option<(u64, u64, u64, u64)> = None;
        for (&start, &size) in &self.free {
            if size < len {
                continue;
            }
            let at = start.next_multiple_of(align);
            if at + len > start + size {
                continue;
            }
            let leftover = start + size - at - len;
            if leftover == 0 {
                return Some((start, size, at));
            }
            // Ascending starts: a strict less keeps the lowest on a tie.
            if best.is_none_or(|(left, ..)| leftover < left) {
                best = Some((leftover, start, size, at));
            }
        }
        best.map(|(_, start, size, at)| (start, size, at))
    }

    /// Takes the tightest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.place(len, align)?;
        self.total -= len;
        self.free.remove(&start);
        if at > start {
            self.free.insert(start, at - start);
        }
        if at + len < start + size {
            self.free.insert(at + len, start + size - at - len);
        }
        if size == self.max_free {
            self.max_free = self.free.values().copied().max().unwrap_or(0);
        }
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        self.total += len;
        if let Some((&before, &size)) = self.free.range(..start).next_back()
            && before + size == start
        {
            self.free.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.free.remove(&(start + len)) {
            len += size;
        }
        self.free.insert(start, len);
        self.max_free = self.max_free.max(len);
    }

    fn whole(&self, size: u64) -> bool {
        self.total == size && self.free.get(&0) == Some(&size)
    }

    /// The longest free range (O(1) via `max_free`).
    #[allow(dead_code)]
    fn longest(&self) -> u64 {
        self.max_free
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

struct Block<B> {
    memory: B,
    free: Ranges,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    since: u64,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// Bytes of the pieces resting: free in the blocks, but not to be taken
    /// until each has rested ([`REST`]).
    resting_bytes: u64,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    /// Fixed block size, or 0 for [`texture_block`] (which scales spare/ahead counts).
    block_size: u64,
    retry_growth_at: u64,
}

/// Result of trying to satisfy an allocation from existing blocks under the
/// pool mutex, before deciding whether to allocate a new block outside the lock
/// via [`crate::refill::Refill`].
enum TakeExisting<B> {
    Found {
        piece: Piece,
        memory: B,
        again: bool,
        need_ripe_ahead: bool,
    },
    /// Cannot be served from the pool right now and must not grow (too big,
    /// `allow_grow == false`, or still in failure backoff).
    Stop,
    /// Caller may grow one new block outside the pool lock.
    NeedGrow { arrival: bool },
}

impl<B: Clone> Pool<B> {
    /// `block_size` 0: [`texture_block`].
    const fn new(most: usize, block_size: u64) -> Pool<B> {
        Pool {
            blocks: Vec::new(),
            resting: VecDeque::new(),
            resting_bytes: 0,
            spare: 0,
            most,
            block_size,
            retry_growth_at: 0,
        }
    }

    fn size(&self) -> u64 {
        if self.block_size == 0 { texture_block() } else { self.block_size }
    }

    /// Blocks per [`BLOCK`] for the card texture pool (`block_size == 0`) so
    /// smaller `VICTORY_TEXTURE_BLOCK_MB` blocks keep as many bytes empty as
    /// 64 MiB blocks do. Fixed-size pools (`STAGING`, `PC_TEXTURES`) do not scale.
    fn scale(&self) -> usize {
        if self.block_size == 0 {
            (BLOCK / self.size()).max(1) as usize
        } else {
            1
        }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    #[cfg(test)]
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    #[cfg(test)]
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        self.take_with(len, align, now, ripe, pack(), !only_free(), make)
    }

    /// Attempts to allocate from existing blocks without invoking `make` (so
    /// D3D12 heap creation and residency waits never execute under the pool
    /// mutex).
    fn try_take_existing(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        pack_fullest: bool,
        allow_grow: bool,
    ) -> TakeExisting<B> {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        let block_size = self.size();
        if len == 0 || len > if ripe.ahead > 0 { block_size } else { block_size / 2 } {
            return TakeExisting::Stop;
        }
        self.rested(now);
        let mut found = None;
        // By time of arrival: the newest block with a place, else a new one
        // (while the card has room: `allow_grow`), else as below.
        let by_arrival = arrival() && allow_grow && self.block_size == 0;
        if by_arrival {
            let newest = self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| {
                    b.as_ref()
                        .filter(|b| ripe.is(b) && !b.free.whole(block_size) && b.free.place(len, align).is_some())
                        .map(|b| (b.since, i))
                })
                .max();
            found = newest.and_then(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
            if found.is_none() {
                found = self.blocks.iter_mut().enumerate().find_map(|(i, b)| {
                    let b = b.as_mut().filter(|b| ripe.is(b) && b.free.whole(block_size))?;
                    let start = b.free.take(len, align)?;
                    b.since = crate::host::now_ms();
                    Some((i, start))
                });
                if found.is_none() && now >= self.retry_growth_at {
                    return TakeExisting::NeedGrow { arrival: true };
                }
            }
            if found.is_some() {
                ARRIVALS[0].fetch_add(1, Ordering::Relaxed);
            }
        }
        if found.is_none() && pack_fullest {
            // The ripe block with the fewest free bytes that has a place.
            let fullest = self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| {
                    b.as_ref()
                        .filter(|b| ripe.is(b) && b.free.place(len, align).is_some())
                        .map(|b| (b.free.total, i))
                })
                .min();
            found = fullest.and_then(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        } else if found.is_none() {
            // Blocks in use first, the empty ones after: one cut from an empty
            // block kept ahead has another made ahead in its place, and those
            // grew the blocks while the card had no room (`fits_free`).
            'look: for empty in [false, true] {
                for (i, block) in self.blocks.iter_mut().enumerate() {
                    if let Some(block) = block
                        && ripe.is(block)
                        && block.free.whole(block_size) == empty
                        && let Some(start) = block.free.take(len, align)
                    {
                        found = Some((i, start));
                        break 'look;
                    }
                }
            }
        }
        if found.is_none() && ripe.ahead > 0 {
            // The one that has been there the longest.
            let mut unripe: Vec<(u64, usize)> =
                self.blocks.iter().enumerate().filter_map(|(i, b)| Some((b.as_ref()?.made, i))).collect();
            unripe.sort_unstable();
            found = unripe.into_iter().find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        let Some((i, start)) = found else {
            return if !allow_grow || now < self.retry_growth_at {
                TakeExisting::Stop
            } else {
                TakeExisting::NeedGrow { arrival: false }
            };
        };
        let Some((piece, memory, again)) = self.finalize_piece(i, start, len, ripe) else {
            return TakeExisting::Stop;
        };
        let need_ripe_ahead = ripe.ahead > 0
            && allow_grow
            && now >= self.retry_growth_at
            && self.empty_blocks() < ripe.ahead * self.scale();
        TakeExisting::Found { piece, memory, again, need_ripe_ahead }
    }

    fn finalize_piece(&mut self, i: usize, start: u64, len: u64, ripe: Ripe) -> Option<(Piece, B, bool)> {
        if ripe.ahead > 0 && !ripe.is(self.blocks[i].as_ref()?) {
            let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
            }
        }
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    /// Publishes a newly allocated block and immediately carves the creator's
    /// first reservation before releasing the pool lock.
    fn finish_new_block(
        &mut self,
        memory: B,
        len: u64,
        align: u64,
        ripe: Ripe,
        arrival_block: bool,
    ) -> Option<(Piece, B, bool, bool)> {
        let i = self.add(memory, ripe.started);
        if arrival_block {
            ARRIVALS[1].fetch_add(1, Ordering::Relaxed);
            ARRIVALS[0].fetch_add(1, Ordering::Relaxed);
        }
        let start = self.blocks[i].as_mut()?.free.take(len, align)?;
        let (piece, memory, again) = self.finalize_piece(i, start, len, ripe)?;
        let need_ripe_ahead = ripe.ahead > 0 && self.empty_blocks() < ripe.ahead * self.scale();
        Some((piece, memory, again, need_ripe_ahead))
    }

    /// Synchronous single-threaded helper used by unit tests.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn take_with(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        pack_fullest: bool,
        allow_grow: bool,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        match self.try_take_existing(len, align, now, ripe, pack_fullest, allow_grow) {
            TakeExisting::Found { piece, memory, again, need_ripe_ahead } => {
                if need_ripe_ahead && let Some(extra) = self.grow(now, &mut make) {
                    self.add(extra, ripe.started);
                }
                Some((piece, memory, again))
            }
            TakeExisting::Stop => None,
            TakeExisting::NeedGrow { arrival: is_arrival } => {
                let Some(memory) = self.grow(now, &mut make) else {
                    if is_arrival {
                        // Retry older non-arrival holes without growing.
                        return match self.try_take_existing(len, align, now, ripe, pack_fullest, false) {
                            TakeExisting::Found { piece, memory, again, .. } => Some((piece, memory, again)),
                            _ => None,
                        };
                    }
                    return None;
                };
                let (piece, memory, again, need_ripe_ahead) =
                    self.finish_new_block(memory, len, align, ripe, is_arrival)?;
                if need_ripe_ahead && allow_grow && let Some(extra) = self.grow(now, &mut make) {
                    self.add(extra, ripe.started);
                }
                Some((piece, memory, again))
            }
        }
    }

    #[cfg(test)]
    fn grow(&mut self, now: u64, make: &mut impl FnMut() -> Option<B>) -> Option<B> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make();
        if block.is_none() {
            self.retry_growth_at = now.saturating_add(500);
        }
        block
    }

    fn add(&mut self, memory: B, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block { memory, free: Ranges::new(self.size()), used_to: 0, made, since: crate::host::now_ms() });
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.resting_bytes += piece.len;
        self.resting.push_back((now + REST, piece));
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past [`SPARE`].
    fn rested(&mut self, now: u64) {
        self.reclaim(now, SPARES.load(Ordering::Relaxed), false);
    }

    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) {
        let block_size = self.size();
        let mut any = false;
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            self.resting_bytes -= piece.len;
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                any |= block.free.whole(block_size);
            }
        }
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most) * self.scale();
        let previous = std::mem::replace(&mut self.spare, most);
        if sweep || any || most < previous {
            let mut spare = 0;
            for block in &mut self.blocks {
                if block.as_ref().is_some_and(|b| b.free.whole(block_size)) {
                    spare += 1;
                    if spare > most {
                        *block = None;
                        if self.block_size == 0 {
                            ARRIVALS[2].fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }

    fn empty_blocks(&self) -> usize {
        let block_size = self.size();
        self.blocks.iter().flatten().filter(|b| b.free.whole(block_size)).count()
    }
}

/// Number of empty pre-resident, pre-mapped VRAM texture pool blocks kept ready
/// asynchronously in the background on `>= 12 GiB` VRAM cards so streaming into
/// new city blocks avoids synchronous `CreateHeap` + `MakeResident` + `mapped`
/// stalls on the recording thread.
const ASYNC_TEX_TARGET: usize = 2;

/// Minimum local VRAM budget (12 GiB) before speculative async texture block
/// pre-allocation activates.
const ASYNC_TEX_MIN_VRAM: u64 = 12 << 30;

/// Whether background VRAM texture block pre-allocation is enabled
/// (on by default on `>= 12 GiB` VRAM GPUs; `VICTORY_ASYNC_TEX_BLOCKS=0` disables).
fn async_tex_blocks() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ASYNC_TEX_BLOCKS").is_none_or(|v| v != "0"))
}

static TEX_BLOCK_WAKE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
static TEX_BLOCK_STARTED: Once = Once::new();
static TEX_BLOCK_BUSY: AtomicBool = AtomicBool::new(false);

fn wake_tex_blocks() {
    if !async_tex_blocks() || !on() {
        return;
    }
    TEX_BLOCK_STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("victory-tex-blocks".into())
            .spawn(fill_tex_blocks);
    });
    if TEX_BLOCK_BUSY.load(Ordering::Relaxed) {
        return;
    }
    let mut need = TEX_BLOCK_WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
    if !*need {
        *need = true;
        TEX_BLOCK_WAKE.1.notify_one();
    }
}

fn fill_tex_blocks() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        // SAFETY: lowers only this background pre-allocator thread's priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
    let heap_props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    loop {
        {
            let mut need = TEX_BLOCK_WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*need {
                need = TEX_BLOCK_WAKE.1.wait(need).unwrap_or_else(|e| e.into_inner());
            }
            *need = false;
        }
        let Some(host) = crate::host::host() else {
            continue;
        };
        TEX_BLOCK_BUSY.store(true, Ordering::Relaxed);
        let block_size = texture_block();
        loop {
            if crate::residency::pressured() || crate::residency::critical_commit() {
                break;
            }
            let room_ok = match host.video_memory() {
                Some([budget, used, ..]) => {
                    budget >= ASYNC_TEX_MIN_VRAM && used.saturating_add(block_size) <= budget / 100 * 75
                }
                None => false,
            };
            if !room_ok {
                break;
            }
            let target = ASYNC_TEX_TARGET.min(SPARES.load(Ordering::Relaxed));
            let Some(_growth) = TEXTURES_REFILL.begin(REFILL_WAIT) else {
                break;
            };
            let empty = lock(&TEXTURES).empty_blocks();
            if empty >= target {
                break;
            }
            let started = crate::host::submissions().0;
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: block_size,
                Properties: heap_props,
                Alignment: 0,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
            };
            let mut heap: Option<ID3D12Heap> = None;
            // SAFETY: plain heap creation outside `TEXTURES` lock.
            if let Err(e) = unsafe { host.device.CreateHeap(&desc, &mut heap) } {
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, "async texture block creation failed");
                std::thread::sleep(std::time::Duration::from_millis(500));
                break;
            }
            let Some(h) = heap else {
                break;
            };
            if let Err(e) = crate::host::resident(&host.device, &h).and_then(|()| crate::host::mapped(&host.device)) {
                tracing::warn!(error = %e, "async texture block residency failed");
                std::thread::sleep(std::time::Duration::from_millis(500));
                break;
            }
            lock(&TEXTURES).add(h, started);
        }
        TEX_BLOCK_BUSY.store(false, Ordering::Relaxed);
    }
}

/// Bounded wait before a second thread gives up waiting for an in-flight pool
/// block allocation and falls back to its own committed resource (#677).
const REFILL_WAIT: Duration = Duration::from_secs(2);

/// Takes a piece from `pool`, running `make` **outside** the pool mutex under
/// `refill`'s bounded single-owner gate so concurrent misses never hold the
/// pool lock across `CreateHeap`/`upload_buffer`/`MakeResident` and never race
/// duplicate 64 MiB blocks (#677).
#[allow(clippy::too_many_arguments)]
fn take_pooled<B: Clone>(
    pool: &'static Mutex<Pool<B>>,
    refill: &crate::refill::Refill,
    len: u64,
    align: u64,
    now: u64,
    ripe: Ripe,
    pack_fullest: bool,
    allow_grow: bool,
    mut make: impl FnMut() -> Option<B>,
) -> Option<(Piece, B, bool)> {
    let need_ahead = std::cell::Cell::new(false);
    let is_arrival = std::cell::Cell::new(false);
    let res = refill.get_or_grow(
        REFILL_WAIT,
        || {
            let mut guard = lock(pool);
            match guard.try_take_existing(len, align, now, ripe, pack_fullest, allow_grow) {
                TakeExisting::Found { piece, memory, again, need_ripe_ahead } => {
                    need_ahead.set(need_ripe_ahead);
                    Some(Some((piece, memory, again)))
                }
                TakeExisting::Stop => Some(None),
                TakeExisting::NeedGrow { arrival } => {
                    is_arrival.set(arrival);
                    None
                }
            }
        },
        || {
            let arrival_block = is_arrival.get();
            let Some(memory) = make() else {
                let mut guard = lock(pool);
                guard.retry_growth_at = now.saturating_add(500);
                if arrival_block {
                    // Retry older non-arrival holes without growing.
                    return match guard.try_take_existing(len, align, now, ripe, pack_fullest, false) {
                        TakeExisting::Found { piece, memory, again, .. } => Some((piece, memory, again)),
                        _ => None,
                    };
                }
                return None;
            };
            let taken = {
                let mut guard = lock(pool);
                guard.finish_new_block(memory, len, align, ripe, arrival_block)
            };
            let (piece, memory, again, more_ahead) = taken?;
            if more_ahead && allow_grow {
                if let Some(extra) = make() {
                    lock(pool).add(extra, ripe.started);
                } else {
                    lock(pool).retry_growth_at = now.saturating_add(500);
                }
            }
            Some((piece, memory, again))
        },
    )?;
    if need_ahead.get()
        && allow_grow
        && let Some(_permit) = refill.begin(Duration::ZERO)
    {
        let still_needed = {
            let guard = lock(pool);
            now >= guard.retry_growth_at && guard.empty_blocks() < ripe.ahead * guard.scale()
        };
        if still_needed {
            if let Some(extra) = make() {
                lock(pool).add(extra, ripe.started);
            } else {
                lock(pool).retry_growth_at = now.saturating_add(500);
            }
        }
    }
    Some(res)
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT, 0));
static PC_TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(STAGING_KEPT, PC_BLOCK));
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::new(STAGING_KEPT, BLOCK));

static TEXTURES_REFILL: crate::refill::Refill = crate::refill::Refill::new();
static PC_TEXTURES_REFILL: crate::refill::Refill = crate::refill::Refill::new();
static STAGING_REFILL: crate::refill::Refill = crate::refill::Refill::new();

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes of the texture blocks no texture holds and no piece lies resting
/// in: the card's memory in use by us that new textures take first. Resting
/// pieces are not counted: they are free only once each has rested ([`REST`]),
/// and crediting them as room let the queue fill the card past its budget
/// while the holes they left could not be taken yet.
pub(crate) fn texture_room() -> u64 {
    let pool = lock(&TEXTURES);
    (pool.blocks() as u64 * texture_block())
        .saturating_sub(HELD.load(Ordering::Relaxed))
        .saturating_sub(pool.resting_bytes)
}

thread_local! {
    /// While set ([`only_free_pieces`]), textures on this thread are cut only
    /// from the free ranges of blocks there are: no block is made, and a
    /// texture that finds none is not made at all (`resource.rs` makes no
    /// texture of its own in its place).
    static ONLY_FREE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Textures made on this thread until the guard is dropped take no more of the
/// card: see [`ONLY_FREE`]. For `VICTORY_FILL_FREE_PIECES` on a card over its
/// budget.
#[allow(dead_code)]
pub(crate) fn only_free_pieces() -> OnlyFree {
    OnlyFree(ONLY_FREE.with(|f| f.replace(true)))
}

/// Whether [`only_free_pieces`] holds on this thread.
pub(crate) fn only_free() -> bool {
    ONLY_FREE.with(std::cell::Cell::get)
}

/// See [`only_free_pieces`]; what was set before.
#[allow(dead_code)]
pub(crate) struct OnlyFree(bool);

impl Drop for OnlyFree {
    fn drop(&mut self) {
        ONLY_FREE.with(|f| f.set(self.0));
    }
}

/// Whether a texture of `len` bytes (at 64 KiB) fits in a free range of a
/// block in use now (not one of the empty ones kept ahead): made there, it
/// takes none of the card's memory that is not ours already.
#[allow(dead_code)]
pub(crate) fn fits_free(len: u64) -> bool {
    const ALIGN: u64 = 64 << 10;
    let mut pool = lock(&TEXTURES);
    pool.rested(now());
    let size = pool.size();
    pool.blocks.iter().flatten().filter(|b| !b.free.whole(size) && b.free.max_free >= len).any(|b| {
        b.free.free.iter().any(|(&start, &len_free)| start.next_multiple_of(ALIGN) + len <= start + len_free)
    })
}

/// Bytes of the card's memory in texture blocks.
#[allow(dead_code)]
pub(crate) fn texture_block_bytes() -> u64 {
    let pool = lock(&TEXTURES);
    pool.blocks() as u64 * pool.size()
}

/// For the frame-rate line: the texture blocks in the card's memory and what
/// lies free in them ([`texture_block`], [`pack`]).
#[allow(dead_code)]
pub(crate) fn log() {
    let (blocks, empty, resting, free, longest, thin) = {
        let pool = lock(&TEXTURES);
        let size = pool.size();
        let live: Vec<&Block<ID3D12Heap>> = pool.blocks.iter().flatten().collect();
        let empty = live.iter().filter(|b| b.free.whole(size)).count();
        let free: u64 = live.iter().map(|b| b.free.total).sum();
        let longest = live.iter().map(|b| b.free.longest()).sum::<u64>() / live.len().max(1) as u64;
        let thin = live.iter().filter(|b| !b.free.whole(size) && b.free.total > size / 4 * 3).count();
        (live.len(), empty, pool.resting_bytes, free, longest, thin)
    };
    tracing::info!(
        "texture blocks: {blocks} of {} MB ({}), {} MB held by textures, {} MB free in them and {} MB resting before reuse; {empty} blocks \
         empty, {thin} under a quarter used; longest free range {} KB a block on average; since the start {} textures put in free \
         space of card blocks for want of room, {} found none (VICTORY_PC_HOLES={}); {} put in the newest block, {} blocks made for \
         them (VICTORY_POOL_ARRIVAL={}), {} blocks given back",
        texture_block() >> 20,
        if pack() { "pieces from the fullest block, VICTORY_POOL_PACK=1" } else { "pieces from the first block with room" },
        HELD.load(Ordering::Relaxed) >> 20,
        free >> 20,
        resting >> 20,
        longest >> 10,
        HOLES_USED[0].load(Ordering::Relaxed),
        HOLES_USED[1].load(Ordering::Relaxed),
        u8::from(holes_first()),
        ARRIVALS[0].load(Ordering::Relaxed),
        ARRIVALS[1].load(Ordering::Relaxed),
        u8::from(arrival()),
        ARRIVALS[2].load(Ordering::Relaxed),
    );
}

/// For the memory by holder: the bytes of the blocks of textures (the card's)
/// and of staging buffers (the PC's, shared).
#[allow(dead_code)]
pub(crate) fn blocks_bytes() -> [u64; 2] {
    [lock(&TEXTURES).blocks() as u64 * texture_block(), lock(&STAGING).blocks() as u64 * BLOCK]
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 2] {
    [lock(&TEXTURES).blocks() as u64 * (texture_block() >> 20), lock(&STAGING).blocks() as u64 * (BLOCK >> 20)]
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    if !on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.next_multiple_of(512);
    let (piece, memory, again) = take_pooled(
        &STAGING,
        &STAGING_REFILL,
        bytes,
        512,
        now(),
        Ripe::ALL,
        pack(),
        !only_free(),
        || {
            // Only gate speculative bindless prefetch on staging-pool growth
            // headroom; table-bound textures and decoration bakes are sampled
            // immediately and would otherwise read uninitialized/reused VRAM.
            let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
            if speculative && !crate::residency::allow_staging_growth(false) {
                return None;
            }
            let (buffer, data) = host.upload_buffer(BLOCK)?;
            crate::host::name(&buffer, || "staging of textures (a block)".into());
            Some(Upload(buffer, data))
        },
    )?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
    pc: bool,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            if gone.pc {
                lock(&PC_TEXTURES).give(gone.piece, now());
            } else {
                HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
                lock(&TEXTURES).give(gone.piece, now());
            }
        }
        left
    }
}

/// Whether textures of 64 KiB and less are placed at multiples of 4 KiB in
/// their block (`VICTORY_POOL_SMALL=0`: at multiples of 64 KiB, avoiding a
/// small-placement page fault on some GPUs).
fn small_placement() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_SMALL") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SMALL").is_none_or(|v| v != "0"))
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Pooled textures made while submissions begun before them may still run
/// (`VICTORY_SHOW_NEW_LATER=1`).
static UNSEEN: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, u64>>> =
    std::sync::LazyLock::new(Default::default);
static NEWEST_BEGUN: AtomicU64 = AtomicU64::new(0);

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().take_while(|r| r.1 >= since).any(|r| r.0 == raw)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let raw = texture.as_raw() as usize;
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        while recent.front().is_some_and(|r| r.1 + 1000 < now) {
            recent.pop_front();
        }
        recent.push_back((raw, now));
    }
    if !crate::descriptor::host::show_new_later() {
        return;
    }
    let begun = crate::host::submissions().0;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::submissions().1;
    unseen.retain(|_, b| *b > finished);
    unseen.insert(raw, begun);
}

/// The submissions begun when `texture` was made in a block, if one of those
/// may still be on the card (`crate::descriptor::host::show_new_later`).
pub(crate) fn begun_before(texture: &ID3D12Resource) -> Option<u64> {
    if NEWEST_BEGUN.load(Ordering::Relaxed) <= crate::host::submissions().1 {
        return None;
    }
    let finished = crate::host::submissions().1;
    let raw = texture.as_raw() as usize;
    let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    unseen.get(&raw).copied().filter(|&begun| begun > finished)
}

/// The private data of a texture cut from a block ([`give_back_with`]).
const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);

/// Whether `texture` was cut from a block (a placed resource), not an
/// allocation of its own: only those may get an aliasing barrier.
pub(crate) fn pooled(texture: &ID3D12Resource) -> bool {
    let mut size = 0u32;
    // SAFETY: a size query of private data, nothing written but `size`.
    unsafe { texture.GetPrivateData(&KEY, &mut size, None) }.is_ok()
}

/// Alias of [`pooled`] for callers checking whether a texture is placed in a
/// pool block before emitting an aliasing barrier.
#[allow(dead_code)]
pub(crate) fn in_block(texture: &ID3D12Resource) -> bool {
    pooled(texture)
}

/// Publishes only textures that can return their piece on destruction.
fn give_back_with(texture: ID3D12Resource, piece: Piece, pc: bool) -> Option<ID3D12Resource> {
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece, pc }));
    // SAFETY: a COM object of ours with one reference, which this takes.
    let object = unsafe { IUnknown::from_raw(made.cast()) };
    // SAFETY: both objects are live; on success the texture takes a reference.
    if let Err(error) = unsafe { texture.SetPrivateDataInterface(&KEY, &object) } {
        static WARNED: Once = Once::new();
        WARNED.call_once(|| tracing::warn!(%error, pc, "could not attach texture pool reclamation; discarding the placed texture"));
        // The texture has not been published or submitted. Destroy it before
        // dropping the callback, which returns the piece to the pool.
        drop(texture);
        return None;
    }
    Some(texture)
}

/// A texture of `desc` (no target, depth or unordered access) in a block;
/// `None`: not pooled, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    let heap_props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    // SAFETY: caller's contract.
    unsafe { texture_in(&TEXTURES, heap_props, false, device, desc, state) }
}

/// Like [`texture`], but only in free space of blocks already made: no
/// block is made for it, so the card's memory in use does not grow. For a
/// texture that would go to the PC's memory for want of room
/// ([`holes_first`]). `None`: no block has a place for it.
///
/// # Safety
/// `desc` is a valid description.
#[allow(dead_code)]
pub(crate) unsafe fn texture_in_holes(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    let heap_props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    // SAFETY: caller's contract.
    let made = unsafe { texture_in_with(&TEXTURES, heap_props, false, false, device, desc, state) };
    HOLES_USED[usize::from(made.is_none())].fetch_add(1, Ordering::Relaxed);
    made
}

/// Textures that went into free space of card blocks in place of the PC's
/// memory, and those that found no place there ([`texture_in_holes`]).
pub(crate) static HOLES_USED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether a texture the card has no room for tries the free space in card
/// blocks before the PC's memory (`VICTORY_PC_HOLES=0`: straight to the
/// PC's memory, as before).
#[allow(dead_code)]
pub(crate) fn holes_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PC_HOLES").is_none_or(|v| v != "0"))
}

/// Like [`texture`], but backed by PC system memory (L0) in 16 MiB blocks.
///
/// # Safety
/// `desc` is a valid description.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) unsafe fn texture_pc(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    };
    // SAFETY: caller's contract.
    unsafe { texture_in(&PC_TEXTURES, heap_props, true, device, desc, state) }
}

/// Allocates a placed texture from `pool` using `heap_props`.
///
/// # Safety
/// `desc` is a valid description.
unsafe fn texture_in(
    pool: &'static Mutex<Pool<ID3D12Heap>>,
    heap_props: D3D12_HEAP_PROPERTIES,
    pc: bool,
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    // SAFETY: caller's contract.
    unsafe { texture_in_with(pool, heap_props, pc, !only_free(), device, desc, state) }
}

/// Whether `GetResourceAllocationInfo` results for pooled texture descriptions
/// are memoized (`VICTORY_TEXTURE_ALLOC_INFO_CACHE=0` disables; default ON, #758).
fn alloc_info_cache_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_ALLOC_INFO_CACHE").is_none_or(|v| v != "0"))
}

const ALLOC_INFO_CACHE_CAP: usize = 16_384;

static ALLOC_INFO_CACHE: LazyLock<RwLock<HashMap<[u64; 6], D3D12_RESOURCE_ALLOCATION_INFO>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Lossless key for `D3D12_RESOURCE_DESC` fields that determine
/// `GetResourceAllocationInfo`, plus whether 4 KiB small placement was asked.
fn alloc_info_key(d: &D3D12_RESOURCE_DESC, small: bool) -> [u64; 6] {
    [
        d.Width,
        (u64::from(d.Height) << 32)
            | u64::from(d.DepthOrArraySize)
            | (u64::from(d.MipLevels) << 16),
        (u64::from(d.Dimension.0 as u32) << 32) | u64::from(d.Format.0 as u32),
        (u64::from(d.SampleDesc.Count) << 32) | u64::from(d.SampleDesc.Quality),
        (u64::from(d.Layout.0 as u32) << 32) | u64::from(d.Flags.0 as u32),
        u64::from(small),
    ]
}

fn cache_alloc_info_insert(
    cache: &mut HashMap<[u64; 6], D3D12_RESOURCE_ALLOCATION_INFO>,
    key: [u64; 6],
    info: D3D12_RESOURCE_ALLOCATION_INFO,
) {
    if info.SizeInBytes == u64::MAX || info.Alignment == 0 || cache.len() >= ALLOC_INFO_CACHE_CAP {
        return;
    }
    cache.insert(key, info);
}

fn query_alloc_info(
    device: &ID3D12Device,
    d: &mut D3D12_RESOURCE_DESC,
    small: bool,
) -> Option<D3D12_RESOURCE_ALLOCATION_INFO> {
    let small_align = u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT);
    let key = alloc_info_key(d, small);
    let use_cache = alloc_info_cache_on();
    if use_cache
        && let Some(&info) = ALLOC_INFO_CACHE
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
    {
        d.Alignment = if small && info.Alignment == small_align { small_align } else { 0 };
        return Some(info);
    }
    d.Alignment = if small { small_align } else { 0 };
    // SAFETY: plain queries.
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[*d]) };
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        // SAFETY: plain query.
        info = unsafe { device.GetResourceAllocationInfo(0, &[*d]) };
    }
    if info.SizeInBytes == u64::MAX || info.Alignment == 0 {
        return None;
    }
    if use_cache {
        let mut cache = ALLOC_INFO_CACHE.write().unwrap_or_else(|e| e.into_inner());
        cache_alloc_info_insert(&mut cache, key, info);
    }
    Some(info)
}

/// [`texture_in`]; `grow`: a block may be made when none has a place.
///
/// # Safety
/// `desc` is a valid description.
#[allow(clippy::too_many_arguments)]
unsafe fn texture_in_with(
    pool: &'static Mutex<Pool<ID3D12Heap>>,
    heap_props: D3D12_HEAP_PROPERTIES,
    pc: bool,
    grow: bool,
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    if !on() {
        return None;
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most) and [`small_placement`] says so: 64 KiB
    // each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    let info = query_alloc_info(device, &mut d, small_placement())?;
    let ripe = if pc { Ripe::ALL } else { Ripe::now() };
    let block_size = if pc { PC_BLOCK } else { texture_block() };
    let pack_fullest = if grow { pack() } else { true };
    let refill = if pc { &PC_TEXTURES_REFILL } else { &TEXTURES_REFILL };
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = take_pooled(
        pool,
        refill,
        info.SizeInBytes,
        info.Alignment.max(1),
        now(),
        ripe,
        pack_fullest,
        grow,
        || {
            if pc && crate::residency::upload_refused() {
                return None;
            }
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: block_size,
                Properties: heap_props,
                Alignment: 0,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
            };
            let mut heap: Option<ID3D12Heap> = None;
            // SAFETY: plain creation outside pool mutex.
            if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, pc, "no block of texture memory");
            }
            if let Some(h) = &heap
                && let Err(e) = crate::host::resident(device, h).and_then(|()| crate::host::mapped(device))
            {
                tracing::warn!(error = %e, pc, "a block of texture memory is not resident");
                return None;
            }
            heap
        },
    )?;
    let need_async = !pc
        && grow
        && lock(pool).empty_blocks() < ASYNC_TEX_TARGET.min(SPARES.load(Ordering::Relaxed));
    if need_async {
        wake_tex_blocks();
    }
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            if !pc {
                HELD.fetch_add(piece.len, Ordering::Relaxed);
            }
            let made = give_back_with(made, piece, pc)?;
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || if pc { "a texture in a PC block" } else { "a texture in a block" }.into());
                crate::book::block(&heap, &made, piece.start, block_size);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(pool).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some(made)
        }
        _ => {
            lock(pool).give(piece, now());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(100, 64), Some(256));
        assert_eq!(r.take(64, 64), Some(384));
        // Give the middle back, then the sides: they join into the whole block.
        r.give(128, 100);
        assert!(!r.whole(1024));
        r.give(0, 100);
        r.give(256, 100);
        r.give(384, 64);
        // The alignment gaps were still free, so all joined into one.
        assert!(r.whole(1024));
    }

    #[test]
    fn ranges_use_best_fit_and_break_ties_by_lowest_start() {
        let mut r = Ranges::new(4096);
        assert_eq!(r.take(2048, 1), Some(0));
        assert_eq!(r.take(512, 1), Some(2048));
        assert_eq!(r.take(512, 1), Some(2560));
        assert_eq!(r.take(512, 1), Some(3072));
        // Free a large hole at 0..2048 and a small hole at 2560..3072.
        r.give(0, 2048);
        r.give(2560, 512);
        // A 512-byte piece fits tightly into 2560..3072, leaving 0..2048 intact.
        assert_eq!(r.take(512, 1), Some(2560));
        assert_eq!(r.take(2048, 1), Some(0));
        // A tie goes to the lowest: two equal holes, the first taken.
        let mut t = Ranges::new(1024);
        for _ in 0..3 {
            t.take(256, 1);
        }
        t.give(0, 256);
        t.give(512, 256);
        assert_eq!(t.take(128, 1), Some(0));
    }

    #[test]
    fn resting_pieces_are_not_room_until_they_have_rested() {
        let mut pool: Pool<u32> = Pool::new(SPARE, BLOCK);
        let (p, _, _) = pool.take(BLOCK / 4, 1, 0, || Some(1)).unwrap();
        assert_eq!(pool.resting_bytes, 0);
        pool.give(p, 0);
        assert_eq!(pool.resting_bytes, BLOCK / 4);
        pool.reclaim(REST - 1, SPARE, false);
        assert_eq!(pool.resting_bytes, BLOCK / 4);
        pool.reclaim(REST, SPARE, false);
        assert_eq!(pool.resting_bytes, 0);
    }

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        const GB: u64 = 1 << 30;
        assert_eq!(spares(Some([100 * GB, 77 * GB, 0, 0]), true), SPARE_KEPT);
        assert_eq!(spares(Some([100 * GB, 78 * GB, 0, 0]), true), SPARE);
        assert_eq!(spares(Some([100 * GB, 10 * GB, 0, 0]), false), SPARE);
        assert_eq!(spares(None, true), SPARE);
        // A small card keeps a tenth of its budget empty, capped at SPARE_KEPT.
        assert_eq!(spares(Some([5 * GB + GB / 2, GB, 0, 0]), true), 8);
        assert_eq!(spares(Some([GB, 0, 0, 0]), true), SPARE);
    }

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2, BLOCK);
        let calls = std::cell::Cell::new(0);
        let refuse = || { calls.set(calls.get() + 1); None };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 100, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(65536, 512, 599, refuse).is_none());
        assert_eq!(calls.get(), 1);
        assert!(pool.take(65536, 512, 600, refuse).is_none());
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
        let mut pool = Pool::new(STAGING_KEPT, BLOCK);
        let (held, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
        let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0);
        pool.add(3, 0);
        pool.add(4, 0);
        pool.reclaim(0, 1, true);
        assert_eq!(pool.blocks(), 2);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        pool.give(held, REST);
        pool.reclaim(2 * REST - 1, 0, true);
        assert_eq!(pool.blocks(), 1);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE, BLOCK);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let (a, block_a, again) = pool.take(BLOCK / 4, 65536, 0, make).unwrap();
        assert!(!again);
        let (b, block_b, _) = pool.take(BLOCK / 4, 65536, 0, make).unwrap();
        assert_eq!(block_a, block_b);
        assert_ne!(a.start, b.start);
        pool.give(a, 10);
        // Before `REST` has passed, `a`'s place is not taken.
        let (c, _, again) = pool.take(BLOCK / 4, 65536, 10 + REST - 1, make).unwrap();
        assert!(!again && c.start != a.start);
        // Once it has, it is (and marked used before).
        let (d, _, again) = pool.take(BLOCK / 4, 65536, 10 + REST, make).unwrap();
        assert!(again && d.start == a.start);
        // Give everything back and let it rest: only `SPARE` empty blocks stay.
        let mut more = vec![b, c, d];
        for _ in 0..8 {
            more.push(pool.take(BLOCK / 2, 65536, 10 + REST, make).unwrap().0);
        }
        let blocks = pool.blocks();
        assert!(blocks > SPARE);
        for p in more {
            pool.give(p, 20 + REST);
        }
        pool.rested(20 + 2 * REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE, BLOCK);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT, BLOCK);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        // First take makes a block (unripe: submission 5 is running) and one
        // ahead, both made at 5.
        let (_, first, _) = pool.take_ripe(BLOCK / 2, 65536, 0, Ripe { started: 5, finished: 4, ahead: 1 }, make).unwrap();
        assert_eq!(first, 1);
        assert_eq!(pool.blocks(), 2);
        // Submission 5 finishes: both blocks are ripe; a piece takes the second
        // (empty) after the first fills, and a third is made ahead at 9.
        let (_, _, _) = pool.take_ripe(BLOCK / 2, 65536, 0, Ripe { started: 9, finished: 5, ahead: 1 }, make).unwrap();
        let (_, second, _) = pool.take_ripe(BLOCK / 2, 65536, 0, Ripe { started: 9, finished: 5, ahead: 1 }, make).unwrap();
        assert_eq!(second, 2);
        assert_eq!(pool.blocks(), 3);
        // A piece of the whole block fits when blocks are made ahead.
        assert!(pool.take_ripe(BLOCK, 65536, 0, Ripe { started: 9, finished: 9, ahead: 1 }, make).is_some());
        assert!(pool.take(BLOCK, 65536, 0, make).is_none());
    }

    #[test]
    fn hole_packing_prefers_fullest_block_and_does_not_poison_growth_backoff() {
        let mut pool: Pool<u32> = Pool::new(SPARE, BLOCK);
        let (p0a, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
        let (p0b, _, _) = pool.take(BLOCK / 4, 1, 0, || Some(1)).unwrap();
        let (_p1, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        pool.give(p0a, 0);
        pool.reclaim(REST, SPARE, false);
        assert_eq!(p0b.block, 0);
        let ripe = Ripe { started: 1, finished: 1, ahead: 2 };
        let (chosen, _, _) = pool.take_with(BLOCK / 4, 1, REST, ripe, true, false, || panic!("must not grow")).unwrap();
        assert_eq!(chosen.block, 1);
        assert_eq!(pool.retry_growth_at, 0);
        assert!(pool.take_with(BLOCK * 3 / 4, 1, REST, ripe, true, false, || panic!("must not grow")).is_none());
        assert_eq!(pool.retry_growth_at, 0);
    }

    #[test]
    fn non_empty_blocks_are_preferred_before_empty_blocks() {
        let mut pool: Pool<u32> = Pool::new(SPARE, BLOCK);
        pool.add(1, 0);
        pool.add(2, 0);
        let (first, b1, _) = pool.take_with(BLOCK / 4, 1, 0, Ripe::ALL, false, false, || panic!("no grow")).unwrap();
        assert_eq!(b1, 1);
        // Swap block 1 and block 2 positions by giving back block 0's piece isn't needed:
        // block 0 is non-empty, block 1 is empty. Next piece goes to block 0 (non-empty) even if an empty block precedes it.
        let mut p2: Pool<u32> = Pool::new(SPARE, BLOCK);
        p2.add(10, 0); // block 0: empty
        p2.add(20, 0); // block 1: will be non-empty
        let _ = p2.blocks[1].as_mut().unwrap().free.take(BLOCK / 4, 1);
        let (_, chosen, _) = p2.take_with(BLOCK / 4, 1, 0, Ripe::ALL, false, false, || panic!("no grow")).unwrap();
        assert_eq!(chosen, 20, "non-empty block must be chosen before empty block");
        let _ = first;
    }

    /// A pooled texture's piece comes back when its last reference goes, not
    /// before; its staging piece begins as zeros.
    #[test]
    fn a_pooled_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }) else { return };
        assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
        assert!(pooled(&t) && in_block(&t) && crate::host::in_card_heap(&t));
        let blocks = lock(&TEXTURES).blocks();
        // SAFETY: a valid description.
        let in_hole = unsafe { texture_in_holes(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) };
        assert!(in_hole.as_ref().is_some_and(pooled), "placed in free space of a card block");
        assert_eq!(lock(&TEXTURES).blocks(), blocks, "no block made for it");
        drop(in_hole);
        let resting = || lock(&TEXTURES).resting.len();
        let before = resting();
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        let (_piece, _buffer, _, data) = staging(host, 1024).unwrap();
        // SAFETY: the piece's mapping.
        assert!(unsafe { std::slice::from_raw_parts(data, 1024) }.iter().all(|&b| b == 0));
        // SAFETY: plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    #[test]
    fn a_pc_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let held_before = HELD.load(Ordering::Relaxed);
        let resting = || lock(&PC_TEXTURES).resting.len();
        let before = resting();
        // SAFETY: a valid description.
        let t = unsafe { texture_pc(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }
            .expect("texture_pc must allocate from PC_TEXTURES pool");
        assert_eq!(crate::host::references(&t), 1, "what the PC texture holds is no reference to it");
        assert_eq!(HELD.load(Ordering::Relaxed), held_before, "PC texture must not increment VRAM HELD");
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        // SAFETY: plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    #[test]
    fn ranges_max_free_tracks_largest_hole_across_splits_and_coalescing() {
        let mut r = Ranges::new(4096);
        assert_eq!(r.max_free, 4096);
        assert_eq!(r.take(1024, 64), Some(0));
        assert_eq!(r.max_free, 3072);
        assert_eq!(r.take(1024, 64), Some(1024));
        assert_eq!(r.max_free, 2048);
        assert_eq!(r.take(2048, 64), Some(2048));
        assert_eq!(r.max_free, 0);
        assert_eq!(r.place(64, 64), None);

        r.give(0, 1024);
        assert_eq!(r.max_free, 1024);
        r.give(2048, 2048);
        assert_eq!(r.max_free, 2048);
        // Consuming smaller hole must not disturb max_free.
        assert_eq!(r.take(1024, 64), Some(0));
        assert_eq!(r.max_free, 2048);
        // Coalescing back to whole block updates max_free.
        r.give(0, 1024);
        r.give(1024, 1024);
        assert_eq!(r.max_free, 4096);
        assert!(r.whole(4096));
    }

    #[test]
    fn alloc_info_cache_rejects_error_sentinel_and_respects_cap() {
        let mut map = HashMap::new();
        let bad = D3D12_RESOURCE_ALLOCATION_INFO { SizeInBytes: u64::MAX, Alignment: 65536 };
        let zero_align = D3D12_RESOURCE_ALLOCATION_INFO { SizeInBytes: 65536, Alignment: 0 };
        let good = D3D12_RESOURCE_ALLOCATION_INFO { SizeInBytes: 65536, Alignment: 65536 };
        cache_alloc_info_insert(&mut map, [1, 0, 0, 0, 0, 0], bad);
        cache_alloc_info_insert(&mut map, [2, 0, 0, 0, 0, 0], zero_align);
        assert!(map.is_empty());
        cache_alloc_info_insert(&mut map, [3, 0, 0, 0, 0, 0], good);
        assert_eq!(map.len(), 1);
    }
}
