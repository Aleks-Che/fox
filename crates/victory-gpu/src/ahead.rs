//! Buffers of 64 KiB made ahead of the title's need for them.
//!
//! Every title buffer gets a copy of the host's, rounded up to 64 KiB, and with
//! `VICTORY_CARD_BUFFERS` a second one in the card's memory. Making one pair takes about
//! 0.8 ms (two committed resources, each waited for until its memory is there), and the title
//! asks for thousands when a scene loads or streams in.
//!
//! A thread of low priority makes them while the title shows its logos and keeps some in
//! store afterwards (`VICTORY_BUFFERS_AHEAD=<n>`: that many at first, at most 1024 kept
//! afterwards; default 4096; `0`: none, every buffer is made when it is asked for, as before).
//! A buffer taken from here is what [`crate::host::Host::shared_buffer`] or
//! [`crate::host::Host::uav_buffer`] would have made then: new, zeroed, its memory there.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

/// The size of the buffers made ahead: what a title buffer of up to 64 KiB is rounded to.
pub(crate) const SIZE: u64 = 1 << 16;

/// Kept in store once the first lot is made.
const KEPT: usize = 1024;

/// A buffer the CPU maps, and where.
struct Shared(ID3D12Resource, usize);

// SAFETY: D3D12 objects are free-threaded; the address is of the buffer's own mapping, which
// lives as long as it does.
unsafe impl Send for Shared {}

struct Card(ID3D12Resource);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Card {}

static SHARED: Mutex<Vec<Shared>> = Mutex::new(Vec::new());
static CARD: Mutex<Vec<Card>> = Mutex::new(Vec::new());
/// Whether the title's buffers get a side in the card's memory (seen by `crate::shadow`).
static CARD_WANTED: AtomicBool = AtomicBool::new(false);
/// Taken from the store: buffers the CPU maps, buffers on the card.
static TAKEN: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

fn first() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        crate::residency::scaled_default(
            std::env::var("VICTORY_BUFFERS_AHEAD").ok().and_then(|v| v.trim().parse::<u64>().ok()),
            512,
            4096,
        )
        .min(16384) as usize
    })
}

/// Starts the thread that makes the buffers, once. Called when the first title buffer of any
/// size gets a copy in the card's memory ([`want_card`]), which is in a run's first second.
pub(crate) fn start() {
    if first() == 0 {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if std::thread::Builder::new().name("victory-ahead".into()).spawn(fill).is_err() {
            tracing::warn!("no thread for the buffers made ahead: each is made when it is asked for");
        }
    });
}

/// Says that the title's buffers get a side in the card's memory, so such buffers are made
/// ahead from now on.
pub(crate) fn want_card() {
    CARD_WANTED.store(true, Ordering::Relaxed);
    start();
}

/// A buffer of [`SIZE`] the CPU maps, if one is in store.
pub(crate) fn shared() -> Option<(ID3D12Resource, *mut u8)> {
    if first() == 0 {
        return None;
    }
    let made = SHARED.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[0].fetch_add(1, Ordering::Relaxed);
    Some((made.0, made.1 as *mut u8))
}

/// A buffer of [`SIZE`] in the card's memory, if one is in store. Asking says that the
/// title's buffers get such a side, so they are made ahead from now on.
pub(crate) fn card() -> Option<ID3D12Resource> {
    if first() == 0 {
        return None;
    }
    CARD_WANTED.store(true, Ordering::Relaxed);
    let made = CARD.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[1].fetch_add(1, Ordering::Relaxed);
    Some(made.0)
}

/// A buffer of [`SIZE`] in the card's memory, if [`CARD_WANTED`] is already set and one is
/// in store. Never starts [`fill`], so tools like `victory warm` do not spawn it.
pub(crate) fn card_if_ready() -> Option<ID3D12Resource> {
    if first() == 0 || !CARD_WANTED.load(Ordering::Relaxed) {
        return None;
    }
    let made = CARD.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[1].fetch_add(1, Ordering::Relaxed);
    Some(made.0)
}

/// Buffers the CPU maps kept in store under host memory pressure.
const SHARED_PRESSURE_FLOOR: usize = 64;

/// Whether the store of buffers the CPU maps is trimmed and not refilled
/// under host memory pressure (`VICTORY_AHEAD_PRESSURE=0`: not).
fn ahead_pressure() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AHEAD_PRESSURE").is_none_or(|v| v != "0"))
}

fn should_refill_shared(shared: usize, want: usize, pressured: bool, critical: bool) -> bool {
    !pressured && !critical && shared < want
}

fn shared_trim_len(len: usize, pressured: bool, critical: bool) -> usize {
    if critical {
        0
    } else if pressured {
        len.min(SHARED_PRESSURE_FLOOR)
    } else {
        len
    }
}

// A failing speculative allocation must not turn the refill worker into a
// tight retry loop. Keep the CPU-visible and card-local lanes independent.
const RETRY_DELAY: Duration = Duration::from_millis(50);

#[derive(Default)]
struct RetryGate(Option<Instant>);

impl RetryGate {
    fn ready(&self, needed: bool, now: Instant) -> bool {
        needed && self.0.is_none_or(|at| now >= at)
    }

    fn completed(&mut self, now: Instant, success: bool) {
        self.0 = if success { None } else { Some(now + RETRY_DELAY) };
    }
}

/// Maximum buffers created per batched `MakeResident` + `mapped` round-trip.
const BATCH: usize = 64;

/// Computes how many buffers to allocate in the next batch for a lane holding
/// `have` buffers toward target `want`. During initial fill (`!steady`), fills
/// up to `want` in chunks of [`BATCH`]; once steady, waits until `have` drops
/// by at least `hysteresis` before refilling a full batch so steady-state
/// driving avoids calling `MakeResident` + `mapped` for 1-2 buffers at a time.
fn batch_need(have: usize, want: usize, steady: bool) -> usize {
    if have >= want {
        return 0;
    }
    let missing = want - have;
    if !steady {
        return missing.min(BATCH);
    }
    let hysteresis = (want / 4).clamp(1, BATCH);
    if missing < hysteresis {
        0
    } else {
        missing.min(BATCH)
    }
}

fn fill() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        // SAFETY: this thread's own priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
    let mut waited = 0;
    let host = loop {
        if let Some(host) = crate::host::host() {
            break host;
        }
        waited += 1;
        if waited > 1200 {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let began = Instant::now();
    let mut want = first();
    let mut said = false;
    let mut shared_retry = RetryGate::default();
    let mut card_retry = RetryGate::default();
    loop {
        // With commit close to running out the store of buffers the CPU maps
        // is not filled again and is cut to [`SHARED_PRESSURE_FLOOR`], with
        // commit critically short to none (`VICTORY_AHEAD_PRESSURE=0`: never).
        let (pressured, critical) = if ahead_pressure() {
            (crate::residency::commit_close(), crate::residency::critical_commit())
        } else {
            (false, false)
        };
        let shared = {
            let mut pool = SHARED.lock().unwrap_or_else(|e| e.into_inner());
            let target = shared_trim_len(pool.len(), pressured, critical);
            let dropped: Vec<_> = if target < pool.len() { pool.drain(target..).collect() } else { Vec::new() };
            let len = pool.len();
            drop(pool);
            drop(dropped);
            len
        };
        let card = CARD.lock().unwrap_or_else(|e| e.into_inner()).len();
        let card_wanted = CARD_WANTED.load(Ordering::Relaxed);
        let shared_need = if should_refill_shared(shared, want, pressured, critical) {
            batch_need(shared, want, said)
        } else {
            0
        };
        let mut card_need = if card_wanted && !critical { batch_need(card, want, said) } else { 0 };
        if card_need > 0
            && let Some([budget, used, ..]) = host.video_memory()
        {
            let cap = budget / 100 * 70;
            let room_count = cap.saturating_sub(used) / SIZE;
            card_need = card_need.min(room_count as usize);
        }
        let card_room = card_wanted
            && host.video_memory().is_none_or(|[budget, used, ..]| used + SIZE <= budget / 100 * 70);
        if shared_need == 0 && card_need == 0 {
            if !said && shared >= want && (card >= want || !card_room) && card_wanted {
                said = true;
                tracing::info!(
                    "buffers of 64 KiB made ahead (VICTORY_BUFFERS_AHEAD={}): {} the CPU maps, {} on the card, in store {:.1} s after \
                     the first title buffer got its copy on the card; taken meanwhile {} and {}; from now on {} are kept",
                    first(),
                    shared,
                    card,
                    began.elapsed().as_secs_f64(),
                    TAKEN[0].load(Ordering::Relaxed),
                    TAKEN[1].load(Ordering::Relaxed),
                    first().min(KEPT)
                );
                want = first().min(KEPT);
            }
            let sleep_ms = if pressured || critical {
                200
            } else if said {
                20
            } else {
                50
            };
            std::thread::sleep(Duration::from_millis(sleep_ms));
            continue;
        }
        let now = Instant::now();
        let ask_shared = if shared_retry.ready(shared_need > 0, now) { shared_need } else { 0 };
        let ask_card = if card_retry.ready(card_need > 0, now) { card_need } else { 0 };
        if ask_shared == 0 && ask_card == 0 {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let (made_shared, made_card) = host.ahead_buffers_batch(SIZE, ask_shared, ask_card);
        let done_at = Instant::now();
        if ask_shared > 0 {
            shared_retry.completed(done_at, !made_shared.is_empty());
            if !made_shared.is_empty() {
                let mut pool = SHARED.lock().unwrap_or_else(|e| e.into_inner());
                pool.extend(made_shared.into_iter().map(|(buffer, data)| Shared(buffer, data as usize)));
            }
        }
        if ask_card > 0 {
            card_retry.completed(done_at, !made_card.is_empty());
            if !made_card.is_empty() {
                let mut pool = CARD.lock().unwrap_or_else(|e| e.into_inner());
                pool.extend(made_card.into_iter().map(Card));
            }
        }
    }
}

#[cfg(test)]
mod card_tests {
    use super::*;

    #[test]
    fn card_if_ready_stays_inert_without_starting_ahead_thread() {
        if !CARD_WANTED.load(Ordering::Relaxed) {
            assert!(card_if_ready().is_none());
            assert!(!CARD_WANTED.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn batch_need_fills_fast_initially_and_uses_hysteresis_when_steady() {
        assert_eq!(batch_need(0, 4096, false), BATCH);
        assert_eq!(batch_need(4090, 4096, false), 6);
        assert_eq!(batch_need(4096, 4096, false), 0);
        // Steady state with want=1024: hysteresis is 64, so small dips do not
        // trigger single-buffer MakeResident + mapped() calls.
        assert_eq!(batch_need(1023, 1024, true), 0);
        assert_eq!(batch_need(961, 1024, true), 0);
        assert_eq!(batch_need(960, 1024, true), 64);
        assert_eq!(batch_need(500, 1024, true), 64);
        // Small target scales hysteresis down cleanly.
        assert_eq!(batch_need(25, 32, true), 0);
        assert_eq!(batch_need(24, 32, true), 8);
    }

    #[test]
    fn ahead_buffers_batch_creates_mapped_shared_and_card_buffers() {
        let Some(host) = crate::host::host() else { return };
        let (shared, card) = host.ahead_buffers_batch(SIZE, 4, 4);
        assert_eq!(shared.len(), 4);
        assert_eq!(card.len(), 4);
        for (buf, ptr) in &shared {
            assert!(!ptr.is_null());
            // SAFETY: valid mapped 64 KiB CPU-visible buffer.
            unsafe { ptr.write_bytes(0x5a, 64) };
            assert_eq!(unsafe { buf.GetDesc().Width }, SIZE);
        }
        for buf in &card {
            assert_eq!(unsafe { buf.GetDesc().Width }, SIZE);
        }
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn failed_refills_are_rate_limited_and_success_clears_the_gate() {
        let start = Instant::now();
        let mut gate = RetryGate::default();
        let mut calls = 0;
        for ms in 0..1000 {
            let now = start + Duration::from_millis(ms);
            if gate.ready(true, now) {
                calls += 1;
                gate.completed(now, false);
            }
        }
        assert_eq!(calls, 20);
        let now = start + Duration::from_secs(1);
        assert!(gate.ready(true, now));
        gate.completed(now, true);
        assert!(gate.ready(true, now));
        assert!(!gate.ready(false, now));
    }

    #[test]
    fn failing_one_refill_lane_does_not_throttle_the_other() {
        let start = Instant::now();
        let mut shared = RetryGate::default();
        let mut card = RetryGate::default();
        shared.completed(start, false);
        let before = start + RETRY_DELAY - Duration::from_millis(1);
        assert!(!shared.ready(true, before));
        for _ in 0..400 {
            assert!(card.ready(true, before));
            card.completed(before, true);
        }
        assert!(shared.ready(true, start + RETRY_DELAY));
        card.completed(start + RETRY_DELAY, false);
        assert!(!card.ready(true, start + RETRY_DELAY));
        assert!(shared.ready(true, start + RETRY_DELAY));
    }
}

#[cfg(test)]
mod pressure_tests {
    use super::*;

    /// The store of buffers the CPU maps is not filled under pressure, and cut
    /// to its floor (none when commit is critical).
    #[test]
    fn shared_refill_pauses_and_trims_under_host_pressure() {
        assert!(should_refill_shared(10, 64, false, false));
        assert!(!should_refill_shared(64, 64, false, false));
        assert!(!should_refill_shared(10, 64, true, false));
        assert!(!should_refill_shared(10, 64, false, true));
        assert_eq!(shared_trim_len(1024, false, false), 1024);
        assert_eq!(shared_trim_len(1024, true, false), SHARED_PRESSURE_FLOOR);
        assert_eq!(shared_trim_len(32, true, false), 32);
        assert_eq!(shared_trim_len(1024, false, true), 0);
    }
}
