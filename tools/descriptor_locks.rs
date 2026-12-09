//! Standalone mapping benchmark. From the repository root run
//! `rustc --edition 2024 -O tools/descriptor_locks.rs -o descriptor_locks.exe`
//! and run the executable to print CSV. No GPU or game files are needed.
//!
//! Patterns 0 through 4 exercise sequential, random, colliding strides,
//! shared slots and mixed access. Compare median elapsed_ms and failed
//! try-lock counts across modes within each pattern. This measures CPU
//! lock contention only. Two warm-up rounds are excluded from the CSV.
//!
//! Mode 0 replays OUR current mapping: `Made` in
//! crates/victory-gpu/src/descriptor/host.rs keeps a fixed array of
//! LOCKS = 512 mutexes and makes slot `index` under `locks[index % 512]`
//! (low bits, no hash, 512 whatever the heap's slot count). Modes 1 and 2
//! are the hash variants of larp-main's descriptor stripes: the slot is
//! multiplied by 0x9e3779b1 and the top bits pick one of at most 1024
//! (mode 1) or 16384 (mode 2) locks. As in the real code, the mapping is
//! fixed for the whole run (per heap there).
//!
//! Every mode gets the same cache-line pitch between locks so the
//! comparison isolates the mapping, not false sharing; the real
//! `Made.locks` array is unpadded.
// Adapted from larp-main tools/descriptor_locks.rs (itself from Darner
// scripts/rtx3070/descriptor_locks.rs); their `plan::Stripes` include is
// replaced by the local `Mapping` below (plan N15, variant b).
use std::{
    hint::black_box,
    sync::{
        Barrier, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
const T: usize = 8;
const N: usize = 65536;
const S: usize = 1 << 20;
/// The slot-to-lock maps compared: our low-bit 512, and the two hash caps.
struct Mapping {
    locks: usize,
    /// 0: low-bit modulo (our `Made::lock`); >0: multiplicative hash bits.
    hash_bits: u32,
}
impl Mapping {
    fn new(count: usize, mode: u8) -> Self {
        match mode {
            1 | 2 => {
                let cap = if mode == 1 { 10 } else { 14 };
                let bits = count
                    .min(1 << cap)
                    .next_power_of_two()
                    .trailing_zeros()
                    .clamp(6, cap);
                Self {
                    locks: 1 << bits,
                    hash_bits: bits,
                }
            }
            // Our `Made`: 512 low-bit locks, whatever the heap's size.
            _ => Self {
                locks: 512,
                hash_bits: 0,
            },
        }
    }
    fn len(&self) -> usize {
        self.locks
    }
    #[inline]
    fn at(&self, index: u32) -> usize {
        if self.hash_bits > 0 {
            (index.wrapping_mul(0x9e37_79b1) >> (32 - self.hash_bits)) as usize
        } else {
            index as usize % self.locks
        }
    }
}
fn key(pattern: usize, t: usize, i: usize) -> usize {
    let z = (i as u32)
        .wrapping_mul(0x7feb352d)
        .wrapping_add((t as u32).wrapping_mul(0x846ca68b));
    let r = ((z ^ (z >> 16)).wrapping_mul(0x45d9f3b) >> 12) as usize;
    match pattern {
        0 => t * 65536 + (i & 1023),
        1 => r,
        2 => t * 65536 + ((i & 31) * 8 + t * 64) % 512,
        3 => i & 7,
        4 => {
            if i % 5 == 0 {
                r
            } else {
                t * 65536 + ((i / 64) * 2048 + i % 64) % (65536)
            }
        }
        _ => unreachable!(),
    }
}
fn run(mode: usize, pattern: usize) -> (f64, u64) {
    let mapping = Mapping::new(S, mode as u8);
    let pitch = 64 / size_of::<Mutex<()>>();
    let locks: Vec<_> = (0..mapping.len() * pitch).map(|_| Mutex::new(())).collect();
    let keys: Vec<_> = (0..S).map(|_| AtomicU64::new(0)).collect();
    let ready = Barrier::new(T + 1);
    let start = Barrier::new(T + 1);
    let end = Barrier::new(T + 1);
    let (ms, collisions) = std::thread::scope(|scope| {
        let mut hs = vec![];
        for t in 0..T {
            let seq: Vec<_> = (0..N).map(|i| key(pattern, t, i)).collect();
            let mapping = &mapping;
            let ready = &ready;
            let (start, end, locks, keys) = (&start, &end, &locks, &keys);
            hs.push(scope.spawn(move || {
                let mut misses = 0u64;
                ready.wait();
                start.wait();
                for k in seq.iter().copied() {
                    let ix = mapping.at(k as u32);
                    let m = &locks[ix * pitch];
                    let _guard = match m.try_lock() {
                        Ok(g) => g,
                        Err(_) => {
                            misses += 1;
                            m.lock().unwrap()
                        }
                    };
                    let old = keys[k].load(Ordering::Acquire);
                    let mut x = k as u64;
                    for _ in 0..16 {
                        x = x.wrapping_mul(0x2545f4914f6cdd1d).rotate_left(17);
                    }
                    black_box(x);
                    keys[k].store(old + 1, Ordering::Release);
                }
                end.wait();
                misses
            }));
        }
        ready.wait();
        let now = Instant::now();
        start.wait();
        end.wait();
        let ms = now.elapsed().as_secs_f64() * 1000.;
        (ms, hs.into_iter().map(|h| h.join().unwrap()).sum::<u64>())
    });
    assert_eq!(
        keys.iter().map(|v| v.load(Ordering::Relaxed)).sum::<u64>(),
        (N * T) as u64
    );
    (ms, collisions)
}
fn main() {
    println!("round,pattern,mode,elapsed_ms,contended,ops");
    for rep in 0..14 {
        for i in 0..5 {
            let p = (i + rep) % 5;
            let order = [
                [0, 1, 2],
                [2, 1, 0],
                [1, 2, 0],
                [0, 2, 1],
                [2, 0, 1],
                [1, 0, 2],
            ][rep % 6];
            for m in order {
                let (ms, n) = run(m, p);
                if rep >= 2 {
                    println!("{},{},{},{:.6},{},{}", rep, p, m, ms, n, N * T);
                }
            }
        }
    }
}
