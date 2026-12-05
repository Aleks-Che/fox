//! Work for a list that a thread of ours does while the title records on:
//! the pass over the heap's buffer views (`crate::draw`), which took 12 to 17
//! ms of one recording thread at the frame's first list that needs it, with
//! the submission of that list, and of those behind it, waiting.
//! `VICTORY_HEAP_PASS_ASIDE=0`: done where it is needed, as before.
//!
//! What it finds are refreshes of host copies, which are steps of the list
//! for its submission, and what it makes are descriptors, which the card
//! reads when the list runs: both are there when the list is closed
//! (`HostList::close` waits), and the refreshes stand at the place in the
//! list's steps where the pass was begun.

use super::*;

/// A host copy, and the title memory of it (from, to).
pub(crate) type Refresh = (std::sync::Arc<crate::shadow::Shadow>, u64, u64);

/// What is being found, until it is.
pub(crate) struct Coming(Mutex<Option<Vec<Refresh>>>, std::sync::Condvar);

/// Since the last frame line: microseconds lists waited at their close.
pub(crate) static WAITED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Coming {
    /// What was found.
    pub(crate) fn wait(&self) -> Vec<Refresh> {
        let began = std::time::Instant::now();
        let _waiting = crate::timeline::span("a list's close waits for the heap's views");
        let mut found = self.0.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(found) = found.take() {
                WAITED.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
                return found;
            }
            found = self.1.wait(found).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn found(&self, what: Vec<Refresh>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(what);
        self.1.notify_all();
    }
}

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_PASS_ASIDE").is_none_or(|v| v != "0"))
}

type Job = Box<dyn FnOnce() + Send>;

/// `work` begins on the thread for it, one after another; here and now if
/// there is no such thread.
pub(crate) fn begin(work: impl FnOnce() -> Vec<Refresh> + Send + 'static) -> std::sync::Arc<Coming> {
    static THREAD: OnceLock<Option<Mutex<std::sync::mpsc::Sender<Job>>>> = OnceLock::new();
    let coming = std::sync::Arc::new(Coming(Mutex::new(None), std::sync::Condvar::new()));
    let told = coming.clone();
    let job: Job = Box::new(move || {
        // (However it ends, the list that waits goes on.)
        let _aside = crate::timeline::span("beside: the heap's views");
        let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_default();
        told.found(found);
    });
    let thread = THREAD.get_or_init(|| {
        let (send, jobs) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("victory-aside".into())
            .spawn(move || {
                crate::cores::keep_on_fast_cores("victory-aside");
                jobs.into_iter().for_each(|job| job())
            })
            .ok()
            .map(|_| Mutex::new(send))
    });
    match thread {
        Some(send) => {
            if let Err(job) = send.lock().unwrap_or_else(|e| e.into_inner()).send(job) {
                (job.0)();
            }
        }
        None => job(),
    }
    coming
}

/// The texture side of the pass over the heap's views (`crate::draw`
/// `texture_pass`) on a thread of its own, "victory-textures"
/// (`VICTORY_HEAP_TEXTURES_ASIDE=1`; off unless set: on the thread that
/// records the list, as before; it takes effect with `VICTORY_UPLOAD_AHEAD=1`
/// and `VICTORY_SHOW_AFTER=1`). After another port of this layer.
///
/// The pass made host textures and their staging and recorded their uploads
/// into the list of whichever recording thread first bound the heap in a
/// frame: 36 ms of that thread a frame on the first visit to an area (2 ms on
/// the second), its list and every list submitted behind it waiting (play
/// 2026-11-27 02:55, 72-182 ms frames against 35-37 there on the return).
/// Here the recording thread only asks for a pass and goes on: no list waits
/// for it. What the thread makes is uploaded by the copy queue of the uploads
/// ahead (`crate::texture::ahead`), and the slot shows it once that copy has
/// run (`HostHeap::texture_slot_show_ahead`); until then the lists read what
/// the slot shows now, as they did for a slot not uploaded yet. What needs a
/// list (a texture lists have used already, one read through tables, one the
/// copy queue turns down) is handed back ([`Handed`]) and recorded by the
/// next lists, a few milliseconds at a time.
pub(crate) fn textures_switch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_TEXTURES_ASIDE").is_some_and(|v| v == "1"))
}

/// What a slot handed back to the lists by the texture pass beside them
/// carries: the write of the queue it was handed as, whether its host copy
/// held its bytes already (they are in a list before: shown after this
/// one), and whether a look again found it changed (looked at again in the
/// next frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HandedSlot {
    pub(crate) write: u64,
    pub(crate) same: bool,
    pub(crate) soon: bool,
}

/// Slots the texture pass beside the lists left to them, in the order they
/// were handed back, each once (a view heap's, `HostHeap::handed`), and
/// those a list has taken and serves now. The pass leaves them alone while
/// they are here as the same write.
#[derive(Default)]
pub(crate) struct Handed {
    order: std::collections::VecDeque<u32>,
    slots: std::collections::HashMap<u32, HandedSlot>,
    serving: std::collections::HashMap<u32, u64>,
}

impl Handed {
    /// Slot `index` waits for a list.
    pub(crate) fn hand(&mut self, index: u32, slot: HandedSlot) {
        if self.slots.insert(index, slot).is_none() {
            self.order.push_back(index);
        }
    }

    /// Whether slot `index` waits for a list, or is served by one, as
    /// `write`.
    pub(crate) fn holds(&self, index: u32, write: u64) -> bool {
        self.slots.get(&index).is_some_and(|s| s.write == write) || self.serving.get(&index) == Some(&write)
    }

    /// Up to `n` of them, the first handed first, for a list to serve.
    pub(crate) fn take(&mut self, n: usize) -> Vec<(u32, HandedSlot)> {
        let mut out = Vec::new();
        while out.len() < n
            && let Some(index) = self.order.pop_front()
        {
            if let Some(slot) = self.slots.remove(&index) {
                self.serving.insert(index, slot.write);
                out.push((index, slot));
            }
        }
        out
    }

    /// Those of [`Handed::take`] a list has served (or found served).
    pub(crate) fn release(&mut self, slots: &[(u32, HandedSlot)]) {
        for &(index, slot) in slots {
            if self.serving.get(&index) == Some(&slot.write) {
                self.serving.remove(&index);
            }
        }
    }

    /// Those of [`Handed::take`] a list did not get to: first again.
    pub(crate) fn put_back(&mut self, slots: &[(u32, HandedSlot)]) {
        self.release(slots);
        for &(index, slot) in slots.iter().rev() {
            if self.slots.insert(index, slot).is_none() {
                self.order.push_front(index);
            }
        }
    }

    /// Slots waiting for a list.
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }
}

/// Heaps (their address) a texture pass was asked for and not begun yet.
static TEXTURE_JOBS: (Mutex<Vec<usize>>, std::sync::Condvar) = (Mutex::new(Vec::new()), std::sync::Condvar::new());

/// Held by the thread for each piece of its pass, and by a list that runs
/// the pass itself (the decoration bake's, which needs its textures now).
pub(crate) static TEXTURE_PASS: Mutex<()> = Mutex::new(());

/// Lists waiting for [`TEXTURE_PASS`]: the thread ends its piece and lets
/// them have it first.
pub(crate) static TEXTURE_PASS_WANTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Asks the thread for a texture pass over the heap at `heap` (once,
/// however often it is asked before it begins). False: there is no such
/// thread; the caller runs the pass itself.
pub(crate) fn texture_pass(heap: usize) -> bool {
    static THREAD: OnceLock<bool> = OnceLock::new();
    let there = *THREAD.get_or_init(|| {
        std::thread::Builder::new()
            .name("victory-textures".into())
            .spawn(|| {
                crate::cores::keep_on_fast_cores("victory-textures");
                loop {
                    let heap = {
                        let mut jobs = TEXTURE_JOBS.0.lock().unwrap_or_else(|e| e.into_inner());
                        while jobs.is_empty() {
                            jobs = TEXTURE_JOBS.1.wait(jobs).unwrap_or_else(|e| e.into_inner());
                        }
                        jobs.remove(0)
                    };
                    let _aside = crate::timeline::span("beside: the heap's textures");
                    // (A panic ends this pass, not the thread.)
                    let _ = std::panic::catch_unwind(|| crate::draw::aside_texture_pass(heap));
                }
            })
            .is_ok()
    });
    if there {
        let mut jobs = TEXTURE_JOBS.0.lock().unwrap_or_else(|e| e.into_inner());
        if !jobs.contains(&heap) {
            jobs.push(heap);
        }
        TEXTURE_JOBS.1.notify_one();
    }
    there
}

/// A list that runs the texture pass itself: the thread's pass has ended
/// its piece, and no other begins until this is dropped.
pub(crate) fn texture_pass_here() -> std::sync::MutexGuard<'static, ()> {
    TEXTURE_PASS_WANTED.fetch_add(1, Ordering::SeqCst);
    let held = TEXTURE_PASS.lock().unwrap_or_else(|e| e.into_inner());
    TEXTURE_PASS_WANTED.fetch_sub(1, Ordering::SeqCst);
    held
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slot handed back is there once, as the write it was handed as, and
    /// what a list did not get to comes first again.
    #[test]
    fn slots_handed_back_come_first_in_order_and_once() {
        let slot = |write| HandedSlot { write, same: false, soon: false };
        let mut handed = Handed::default();
        handed.hand(5, slot(1));
        handed.hand(3, slot(2));
        handed.hand(5, slot(3));
        assert_eq!(handed.len(), 2);
        assert!(handed.holds(5, 3) && !handed.holds(5, 1) && !handed.holds(9, 1));
        let taken = handed.take(1);
        assert_eq!(taken, vec![(5, slot(3))]);
        // (Served by a list now: still not the pass's.)
        assert!(handed.holds(5, 3) && handed.len() == 1);
        handed.hand(7, slot(4));
        handed.put_back(&taken);
        let all = handed.take(10);
        assert_eq!(all.iter().map(|s| s.0).collect::<Vec<_>>(), vec![5, 3, 7]);
        assert_eq!(handed.len(), 0);
        handed.release(&all);
        assert!(!handed.holds(5, 3) && !handed.holds(3, 2) && !handed.holds(7, 4));
    }

    #[test]
    fn what_is_found_is_waited_for_and_a_panic_lets_the_list_go_on() {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let coming = begin(move || {
            let _ = wait.recv();
            Vec::new()
        });
        assert!(coming.0.lock().unwrap().is_none());
        go.send(()).unwrap();
        assert!(coming.wait().is_empty());
        assert!(begin(|| panic!("a panic of the work")).wait().is_empty());
        assert!(begin(Vec::new).wait().is_empty());
    }
}
