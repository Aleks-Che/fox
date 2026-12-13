//! Temporary names for placed buffer views of per-frame memory.
//!
//! Ported from VODKA (`crates/larp-gpu/src/descriptor/setnames.rs`,
//! GPL-3.0-or-later).
//!
//! A compact descriptor record carries a ring slot and 20-bit epoch under the
//! reserved [`FRAMED_SHAPE`] shape ID. A slot may be reused after [`AGE`]
//! (300) idle frames; stale records then resolve to `None`. Shapes that recur
//! across `VICTORY_VIEW_SHAPES_FRAMES` (default 8) distinct frames are promoted
//! into the permanent `VIEW_SHAPES` table.

use std::sync::{OnceLock, RwLock};
use std::sync::atomic::{
    AtomicU32, AtomicU64,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};

use super::{KIND_SHIFT, PLACED, PLACED_ADDRESS_BITS, View};

fn parse_enabled(raw: Option<&str>) -> bool {
    !raw.is_some_and(|v| matches!(v.trim(), "0" | "off"))
}

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| parse_enabled(std::env::var("VICTORY_VIEW_SHAPES").ok().as_deref()))
}

pub(super) fn is_name(generation: u32, payload: u64) -> bool {
    generation >> KIND_SHIFT == PLACED
        && (payload >> PLACED_ADDRESS_BITS) as u32 == FRAMED_SHAPE
        && enabled()
}

/// The shape number reserved for records named by the ring (never given to
/// a permanent shape while `VICTORY_VIEW_SHAPES` is enabled).
pub(super) const FRAMED_SHAPE: u32 = (super::SHAPES - 1) as u32;
const RING_BITS: u32 = 20;
/// The ring starts at 262,144 slots and doubles up to 1,048,576 slots.
const RING: usize = 1 << RING_BITS;
static LIMIT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1 << 18);
const EPOCH_BITS: u32 = PLACED_ADDRESS_BITS - RING_BITS;
const EPOCH_MASK: u64 = (1 << EPOCH_BITS) - 1;
const WRITING: u64 = 1 << EPOCH_BITS;
const FRAME_SHIFT: u32 = EPOCH_BITS + 1;
/// Frames a slot's view must be unused before the slot is taken again.
pub(super) const AGE: u64 = 300;
const PAGE: usize = 1 << 10;
/// A placed view as words: whether unordered, the resource description,
/// the view's description.
const WORDS: usize = 31;

/// Explicit graphics-heap ranges (`flags == 0x27`) if registered by the loader;
/// otherwise falls back to the title's 32-bit graphics heap (`< 4 GiB`, see
/// `crate::port::LOW`).
static GRAPHICS_HEAP_RANGES: RwLock<Vec<(u64, u64)>> = RwLock::new(Vec::new());
static HAS_EXPLICIT_GRAPHICS_HEAP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Registers a title graphics-heap range `[at, at + len)` (`flags == 0x27`).
#[allow(dead_code)]
pub(crate) fn note_graphics_heap(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let start = at as u64;
    let end = start.saturating_add(len as u64);
    let mut ranges = GRAPHICS_HEAP_RANGES.write().unwrap_or_else(|e| e.into_inner());
    ranges.push((start, end));
    HAS_EXPLICIT_GRAPHICS_HEAP.store(true, Release);
}

/// Whether `[address, address + len)` lies in the title's transient graphics
/// heap (below 4 GiB when no explicit ranges were registered).
pub(super) fn in_graphics_heap(address: u64, len: u64) -> bool {
    if address == 0 {
        return false;
    }
    let end = address.saturating_add(len.max(1));
    if HAS_EXPLICIT_GRAPHICS_HEAP.load(Acquire) {
        let ranges = GRAPHICS_HEAP_RANGES.read().unwrap_or_else(|e| e.into_inner());
        return ranges.iter().any(|&(s, e)| s <= address && end <= e);
    }
    // Below 4 GiB is the title's 32-bit graphics heap (`port.rs::LOW`), where
    // transient per-frame fed/constant/skinning buffers live; persistent static
    // asset pools live above 4 GiB.
    end <= (1u64 << 32)
}

struct Slot {
    /// Last-used frame, write flag, and epoch. Readers update the frame
    /// in the same word that a writer claims when recycling the slot.
    state: AtomicU64,
    words: [AtomicU32; WORDS],
}

impl Slot {
    fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
            words: [const { AtomicU32::new(0) }; WORDS],
        }
    }

    fn write(&self, frame: u64, words: &[u32; WORDS]) -> Option<u64> {
        let state = self.state.load(Acquire);
        let used = state >> FRAME_SHIFT;
        let epoch = (state & EPOCH_MASK) + 1;
        if state & WRITING != 0 || (used != 0 && used + AGE > frame) || epoch > EPOCH_MASK {
            return None;
        }
        self.state
            .compare_exchange(state, state | WRITING, AcqRel, Relaxed)
            .ok()?;
        for (cell, word) in self.words.iter().zip(words) {
            cell.store(*word, Release);
        }
        self.state.store(frame << FRAME_SHIFT | epoch, Release);
        Some(epoch)
    }

    fn read(&self, epoch: u64, frame: u64) -> Option<[u32; WORDS]> {
        if epoch == 0 {
            return None;
        }
        let mut state = self.state.load(Acquire);
        loop {
            if state & (EPOCH_MASK | WRITING) != epoch {
                return None;
            }
            if state >> FRAME_SHIFT >= frame {
                break;
            }
            match self.state.compare_exchange_weak(
                state,
                frame << FRAME_SHIFT | epoch,
                AcqRel,
                Acquire,
            ) {
                Ok(_) => break,
                Err(current) => state = current,
            }
        }
        let words = std::array::from_fn(|i| self.words[i].load(Acquire));
        // A reader can be suspended while a writer recycles the slot.
        // Acquiring any new word also observes that writer's claim.
        (self.state.load(Relaxed) & (EPOCH_MASK | WRITING) == epoch).then_some(words)
    }
}

static PAGES: [OnceLock<Box<[Slot]>>; RING / PAGE] = [const { OnceLock::new() }; RING / PAGE];
static CURSOR: AtomicU64 = AtomicU64::new(0);

fn page(n: usize) -> &'static [Slot] {
    PAGES[n].get_or_init(|| (0..PAGE).map(|_| Slot::new()).collect())
}

fn encode(view: &View) -> Option<[u32; WORDS]> {
    let View::Placed(unordered, resource, desc) = view else {
        return None;
    };
    let mut w = [0u32; WORDS];
    w[0] = u32::from(*unordered);
    w[1..15].copy_from_slice(resource);
    w[15..].copy_from_slice(desc);
    Some(w)
}

fn decode(w: &[u32; WORDS]) -> View {
    let mut resource = [0u32; 14];
    let mut desc = [0u32; 16];
    resource.copy_from_slice(&w[1..15]);
    desc.copy_from_slice(&w[15..]);
    View::Placed(w[0] != 0, resource, desc)
}

fn now() -> u64 {
    crate::frame::current() + 1
}

/// A ring name for `view`: the 40 bits a record holds in place of the address.
/// `None` if no slot near the cursor is idle long enough.
pub(super) fn name(view: &View) -> Option<u64> {
    let words = encode(view)?;
    let now = now();
    for tries in 0..192 {
        // No idle slot in 64 looks: double the ring up to RING (1M slots).
        if tries > 0 && tries % 64 == 0 {
            let limit = LIMIT.load(Relaxed);
            if limit >= RING {
                break;
            }
            let _ = LIMIT.compare_exchange(limit, limit * 2, Relaxed, Relaxed);
        }
        let idx = CURSOR.fetch_add(1, Relaxed) as usize % LIMIT.load(Relaxed);
        if let Some(epoch) = page(idx / PAGE)[idx % PAGE].write(now, &words) {
            return Some(epoch << RING_BITS | idx as u64);
        }
    }
    None
}

/// The view ring name `name` (40 bits) names; `None` if its slot was recycled.
pub(super) fn view(name: u64) -> Option<View> {
    let idx = (name & (RING as u64 - 1)) as usize;
    let epoch = name >> RING_BITS;
    let slot = PAGES[idx / PAGE].get()?.get(idx % PAGE)?;
    Some(decode(&slot.read(epoch, now())?))
}

/// Per hash bucket: top 32 bits of the hash, distinct-frame count (8 bits,
/// saturating), and low 24 bits of last frame seen.
const SEEN_BITS: u32 = 20;
static SEEN: [AtomicU64; 1 << SEEN_BITS] = [const { AtomicU64::new(0) }; 1 << SEEN_BITS];

fn parse_frames_to_number(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&k| k >= 2)
        .map_or(8, |k| k.min(255))
}

/// Distinct frames a shape of per-frame memory must be seen in before it is
/// permanently numbered (`VICTORY_VIEW_SHAPES_FRAMES`, default 8).
fn frames_to_number() -> u64 {
    static K: OnceLock<u64> = OnceLock::new();
    *K.get_or_init(|| parse_frames_to_number(std::env::var("VICTORY_VIEW_SHAPES_FRAMES").ok().as_deref()))
}

fn recurring_at(table: &[AtomicU64], h: u64, frame: u64, threshold: u64) -> bool {
    let place = &table[(h >> 8) as usize & (table.len() - 1)];
    let frame = frame & 0xFF_FFFF;
    let mine = h >> 32 << 32;
    let mut was = place.load(Relaxed);
    loop {
        let count = if was >> 32 << 32 != mine {
            1
        } else if was & 0xFF_FFFF == frame {
            (was >> 24) & 0xFF
        } else {
            (((was >> 24) & 0xFF) + 1).min(255)
        };
        match place.compare_exchange_weak(was, mine | count << 24 | frame, Relaxed, Relaxed) {
            Ok(_) => return count >= threshold,
            Err(cur) => was = cur,
        }
    }
}

/// Whether the shape whose hash is `h` has been seen in
/// [`frames_to_number`] distinct frames (this one included); notes it seen in
/// this frame.
pub(super) fn recurring(h: u64) -> bool {
    recurring_at(&SEEN, h, crate::frame::current(), frames_to_number())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_reads_extend_slot_life_and_recycling_invalidates_the_old_epoch() {
        let slot = Slot::new();
        let first = slot.write(1, &[1; WORDS]).unwrap();
        assert_eq!(slot.read(first, 10), Some([1; WORDS]));
        assert_eq!(slot.write(9 + AGE, &[2; WORDS]), None);
        let second = slot.write(10 + AGE, &[2; WORDS]).unwrap();
        assert_ne!(first, second);
        assert_eq!(slot.read(first, 10 + AGE), None);
        assert_eq!(slot.read(second, 10 + AGE), Some([2; WORDS]));
    }

    #[test]
    fn recurrence_requires_distinct_frames_before_promotion() {
        let table: Vec<AtomicU64> = (0..64).map(|_| AtomicU64::new(0)).collect();
        let h = 0x1234_5678_9abc_def0;
        // Repeated hits within the same frame do not advance the distinct-frame count.
        for _ in 0..20 {
            assert!(!recurring_at(&table, h, 100, 8));
        }
        // Frames 101..=106 reach counts 2..=7 (< 8).
        for f in 101..=106 {
            assert!(!recurring_at(&table, h, f, 8));
        }
        // Frame 107 reaches count 8 -> promoted!
        assert!(recurring_at(&table, h, 107, 8));
        assert!(recurring_at(&table, h, 107, 8));
    }

    #[test]
    fn ring_name_and_view_roundtrip_placed_buffer_view() {
        let mut resource = [0u32; 14];
        resource[0] = 1;
        resource[4] = 4096;
        let mut desc = [0u32; 16];
        desc[1] = 1;
        desc[6] = 1024;
        desc[10] = 0x34e1_0000;
        let v = View::Placed(false, resource, desc);
        let n = name(&v).expect("ring slot");
        assert_eq!(n >> PLACED_ADDRESS_BITS, 0);
        assert_eq!(view(n), Some(v));
    }

    #[test]
    fn env_parsing_defaults_and_bounds() {
        assert!(parse_enabled(None));
        assert!(parse_enabled(Some("1")));
        assert!(!parse_enabled(Some("0")));
        assert!(!parse_enabled(Some("off")));
        assert_eq!(parse_frames_to_number(None), 8);
        assert_eq!(parse_frames_to_number(Some("1")), 8);
        assert_eq!(parse_frames_to_number(Some("2")), 2);
        assert_eq!(parse_frames_to_number(Some("999")), 255);
    }
}
