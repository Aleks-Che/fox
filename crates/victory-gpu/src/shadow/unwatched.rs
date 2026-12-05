//! Experimental differential refresh of the large, read-only shadows that
//! fall back to copying the entire range when write tracking is unavailable.

use std::cell::RefCell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Instant;

use super::{KERNEL_PAGE, Shadow};

const CHUNK: usize = 512 << 10;
const MAX_RUNS: usize = 32;
const UNKNOWN: u8 = 0;
const READY: u8 = 1;
const EXCLUDED: u8 = 2;

#[derive(Default)]
pub(super) struct Baseline(AtomicU8);

impl Baseline {
    fn ready(&self) -> bool {
        self.0.load(Ordering::Acquire) == READY
    }

    fn uploaded(&self) {
        let _ = self
            .0
            .compare_exchange(UNKNOWN, READY, Ordering::Release, Ordering::Relaxed);
    }

    fn lose(&self) {
        let _ = self
            .0
            .compare_exchange(READY, UNKNOWN, Ordering::Release, Ordering::Relaxed);
    }

    pub(super) fn exclude(&self) {
        self.0.store(EXCLUDED, Ordering::Release);
    }
}

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UNWATCHED_DIFF").is_some_and(|value| value == "1"))
}

pub(super) fn candidate_size(bytes: u64) -> bool {
    const SMALL: u64 = 16 << 20;
    const LARGE: u64 = 64 << 20;
    // Whole chunks only: the walk copies and compares a whole chunk at each step.
    (SMALL..=LARGE).contains(&bytes) && bytes.is_multiple_of(CHUNK as u64)
}

impl Shadow {
    fn unwatched_diff_candidate(&self) -> bool {
        candidate_size(self.len)
            && self.unwatched()
            && self.card.is_some()
            && !self.written()
            && !self.writes_pending()
            && !self.card_has_before()
            && !self.changes_only.load(Ordering::Relaxed)
    }

    /// The queue now has these bytes in order, from an immutable upload.
    /// A lost upload or one sourced from mutable staging cannot establish or
    /// retain the baseline. A later full upload can re-establish it.
    pub(crate) fn note_unwatched_upload(&self, ranges: &[(usize, usize)], stable: bool) {
        if !stable {
            self.unwatched_baseline.lose();
        } else if ranges == [(0, self.len as usize)] && self.unwatched_diff_candidate() {
            self.unwatched_baseline.uploaded();
        }
    }

    pub(super) fn refresh_unwatched_diff(&self, from: usize, to: usize) -> Option<usize> {
        if !self.unwatched_baseline.ready()
            || from as u64 != self.start
            || (to - from) as u64 != self.len
        {
            return None;
        }
        let _merging = self.merging.write().unwrap_or_else(|err| err.into_inner());
        if !self.unwatched_baseline.ready() || !self.unwatched_diff_candidate() {
            return None;
        }
        // (Only of copies with two sides, which are never tiled windows: the
        // walk below reads and writes the CPU's side across pages.)
        debug_assert!(self.tiled.is_none());

        thread_local! {
            static SCRATCH: RefCell<(Vec<u8>, Vec<(usize, usize)>)> = const { RefCell::new((Vec::new(), Vec::new())) };
        }
        let began = Instant::now();
        let changed = SCRATCH.with_borrow_mut(|(scratch, runs)| {
            let mut changed = 0;
            scratch.resize(CHUNK, 0);
            for base in (0..to - from).step_by(CHUNK) {
                crate::host::copy_mapped(
                    scratch.as_mut_ptr(),
                    (from + base) as *const u8,
                    CHUNK,
                    false,
                );
                // SAFETY: the whole chunk lies inside the shadow's mapping.
                // Submission refreshes of this same shadow are serialized.
                // The merge lock keeps out GPU landings and placed copies.
                let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(base), CHUNK) };
                changed_page_runs(held, scratch, runs);
                for &(at, len) in runs.iter() {
                    held[at..at + len].copy_from_slice(&scratch[at..at + len]);
                    changed += len;
                }
                self.changed_runs(base, runs);
                self.card_changed_runs(runs.iter().map(|&(at, len)| (base + at, base + at + len)));
            }
            changed
        });
        STATS[0].fetch_add((to - from) as u64, Ordering::Relaxed);
        STATS[1].fetch_add(changed as u64, Ordering::Relaxed);
        STATS[2].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        Some(changed)
    }
}

fn changed_page_runs(held: &[u8], title: &[u8], runs: &mut Vec<(usize, usize)>) {
    runs.clear();
    if held == title {
        return;
    }
    for (page, (before, after)) in held
        .chunks(KERNEL_PAGE)
        .zip(title.chunks(KERNEL_PAGE))
        .enumerate()
    {
        if before == after {
            continue;
        }
        let at = page * KERNEL_PAGE;
        if let Some((start, len)) = runs.last_mut()
            && *start + *len == at
        {
            *len += after.len();
        } else if runs.len() == MAX_RUNS {
            // Bound the number of D3D12 copies on a heavily changing chunk.
            runs.clear();
            runs.push((0, title.len()));
            return;
        } else {
            runs.push((at, after.len()));
        }
    }
}

static STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) fn line(frames: f64) {
    if !enabled() {
        return;
    }
    let [scanned, copied, micros] = STATS
        .each_ref()
        .map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames);
    if scanned > 0.0 {
        let mib = (1 << 20) as f64;
        tracing::info!(
            scanned_mib = scanned / mib,
            copied_mib = copied / mib,
            skipped_mib = (scanned - copied) / mib,
            ms = micros / 1000.0,
            "unwatched differential refresh per frame"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{CHUNK, KERNEL_PAGE, MAX_RUNS, Shadow, changed_page_runs};

    #[test]
    fn unwatched_diff_requires_a_full_immutable_upload() {
        let mut title = vec![0u8; 16 << 20];
        let mut held = title.clone();
        let start = title.as_ptr() as usize;
        let shadow = Shadow::unbacked(start as u64, held.as_mut_ptr(), title.len() as u64, true);
        let end = start + title.len();
        shadow.watched.store(
            super::super::NOT_WATCHED,
            std::sync::atomic::Ordering::Relaxed,
        );
        shadow.note_unwatched_upload(&[(0, title.len() / 2)], true);
        assert_eq!(shadow.refresh_unwatched_diff(start, end), None);
        shadow.note_unwatched_upload(&[(0, title.len())], false);
        assert_eq!(shadow.refresh_unwatched_diff(start, end), None);
        shadow.note_unwatched_upload(&[(0, title.len())], true);
        assert_eq!(shadow.refresh_unwatched_diff(start, end), Some(0));
        assert!(shadow.take_dirty().is_empty());

        title[3 * KERNEL_PAGE + 8] = 9;
        title[4 * KERNEL_PAGE] = 7;
        assert_eq!(
            shadow.refresh_unwatched_diff(start, end),
            Some(2 * KERNEL_PAGE)
        );
        assert_eq!(shadow.take_dirty(), [(3 * KERNEL_PAGE, 5 * KERNEL_PAGE)]);
        assert_eq!(held, title);
        shadow.note_unwatched_upload(&[(0, title.len())], false);
        assert_eq!(shadow.refresh_unwatched_diff(start, end), None);

        shadow.unwatched_baseline.exclude();
        shadow.note_unwatched_upload(&[(0, title.len())], true);
        assert_eq!(shadow.refresh_unwatched_diff(start, end), None);
    }

    #[test]
    fn unwatched_diff_bounds_the_number_of_uploads() {
        let old = vec![0; CHUNK];
        let mut new = old.clone();
        for page in 0..=MAX_RUNS {
            new[page * KERNEL_PAGE * 2] = 1;
        }
        let mut runs = Vec::new();
        changed_page_runs(&old, &new, &mut runs);
        assert_eq!(runs, [(0, CHUNK)]);
    }
}
