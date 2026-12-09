//! At the player's choice only (`VICTORY_FRAMEGEN_MIN_FPS=30`, the launcher's "Frame generation under
//! 30 fps" row; unset or 0: frame generation runs whenever the player chose it, as before): frames are
//! generated only while the title's own (rendered) frames come at least that many a second, steadily.
//! Below that a generated frame between two slow ones is shown late. Nothing switches frame
//! generation by itself unless the player asked for this.
//!
//! Decided on the title's presents, before any frame is generated: on when 90 % of the frames of
//! the last 5 seconds took a 30th of a second or less; off when the median of the last 2 seconds is
//! slower than 28 a second; and after a switch, none for 2 seconds, so that it does not flap. Both
//! paths switch per present without making anything again (DLSS Frame Generation keeps its
//! resources while off, FSR's context and swap chain stay), so a switch costs one call.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// The window the switch on looks at, the window the switch off looks at, and the hold after a
/// switch (microseconds).
const ON_WINDOW_US: u64 = 5_000_000;
const OFF_WINDOW_US: u64 = 2_000_000;
const HOLD_US: u64 = 2_000_000;

/// The decision's state: the title's frames of the last [`ON_WINDOW_US`] (when, how long), the last
/// present, whether frame generation is let on, and when it last switched.
#[derive(Default)]
pub(crate) struct Gate {
    frames: VecDeque<(u64, u64)>,
    last: Option<u64>,
    on: bool,
    switched: u64,
}

/// What a present's decision was: let on or not, and a switch with the rendered frame rate that
/// caused it.
#[derive(Debug, PartialEq)]
pub(crate) struct Decision {
    pub on: bool,
    pub switched: Option<f64>,
}

impl Gate {
    /// A title present at `now` (microseconds); whether frame generation may run on it, with
    /// `min_fps` the frame rate it needs (0: always).
    pub(crate) fn present(&mut self, now: u64, min_fps: u32) -> Decision {
        if let Some(last) = self.last.replace(now) {
            self.frames.push_back((now, now.saturating_sub(last)));
        }
        while self.frames.front().is_some_and(|&(at, _)| now.saturating_sub(at) > ON_WINDOW_US) {
            self.frames.pop_front();
        }
        if min_fps == 0 {
            return Decision { on: true, switched: None };
        }
        if self.switched != 0 && now.saturating_sub(self.switched) < HOLD_US {
            return Decision { on: self.on, switched: None };
        }
        let fast = 1_000_000 / u64::from(min_fps);
        let slow = 1_000_000 / u64::from(min_fps.saturating_sub(2).max(1));
        let next = if self.on {
            // Off when the median of the last 2 seconds is slower than `slow`.
            let mut recent: Vec<u64> =
                self.frames.iter().filter(|&&(at, _)| now.saturating_sub(at) <= OFF_WINDOW_US).map(|&(_, d)| d).collect();
            recent.sort_unstable();
            !(recent.len() >= 4 && recent[recent.len() / 2] > slow)
        } else {
            // On when the window is (nearly) full and 90 % of it is at `fast` or quicker.
            let span = self.frames.back().map_or(0, |&(at, _)| at) - self.frames.front().map_or(0, |&(at, d)| at - d);
            let quick = self.frames.iter().filter(|&&(_, d)| d <= fast).count();
            span >= ON_WINDOW_US * 9 / 10 && quick * 10 >= self.frames.len() * 9
        };
        if next == self.on {
            return Decision { on: next, switched: None };
        }
        self.on = next;
        self.switched = now;
        Decision { on: next, switched: Some(self.rendered_fps(now)) }
    }

    /// The title's frames a second over the last 2 seconds.
    fn rendered_fps(&self, now: u64) -> f64 {
        let recent: Vec<u64> = self.frames.iter().filter(|&&(at, _)| now.saturating_sub(at) <= OFF_WINDOW_US).map(|&(_, d)| d).collect();
        let sum: u64 = recent.iter().sum();
        if sum == 0 { 0.0 } else { recent.len() as f64 * 1e6 / sum as f64 }
    }
}

/// `VICTORY_FRAMEGEN_MIN_FPS` (0 unless set: always, the player's choice; 30: the player's opt-in).
fn min_fps() -> u32 {
    static SET: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *SET.get_or_init(|| {
        let fps = std::env::var("VICTORY_FRAMEGEN_MIN_FPS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        if fps > 0 {
            tracing::info!(
                fps,
                "frame generation runs only while the title's own frames come at least this many a second, as the player asked (VICTORY_FRAMEGEN_MIN_FPS)"
            );
        }
        fps
    })
}

static GATE: Mutex<Option<Gate>> = Mutex::new(None);
/// Since the last report: switches, and title presents on which frame generation was held off.
static SWITCHES: AtomicU64 = AtomicU64::new(0);
static HELD: AtomicU64 = AtomicU64::new(0);

/// A title present on the presenting thread, for `path` (the frame generation that asks: its name for
/// the log): whether frame generation may run on it.
pub(crate) fn allow(path: &str) -> bool {
    let now = crate::host::now_us();
    let decision = GATE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Gate::default).present(now, min_fps());
    if let Some(fps) = decision.switched {
        SWITCHES.fetch_add(1, Relaxed);
        tracing::info!(
            on = decision.on,
            rendered_fps = format_args!("{fps:.1}"),
            min_fps = min_fps(),
            "{path}: switched by the frame rate (on while the title's frames hold it)"
        );
    }
    if !decision.on {
        HELD.fetch_add(1, Relaxed);
    }
    decision.on
}

/// Since the last call: switches by the frame rate, and title presents on which frame generation was
/// held off by it.
pub(crate) fn counts() -> (u64, u64) {
    (SWITCHES.swap(0, Relaxed), HELD.swap(0, Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Presents `n` frames of `ms` milliseconds from `*now` on; the decisions.
    fn run(gate: &mut Gate, now: &mut u64, n: usize, ms: f64) -> Vec<Decision> {
        (0..n)
            .map(|_| {
                *now += (ms * 1000.0) as u64;
                gate.present(*now, 30)
            })
            .collect()
    }

    #[test]
    fn on_only_after_five_steady_seconds_and_off_when_it_drops() {
        let (mut gate, mut now) = (Gate::default(), 0);
        // 4 s at 40 fps: the window is not full yet.
        assert!(run(&mut gate, &mut now, 160, 25.0).iter().all(|d| !d.on));
        // A second more: on, once.
        let on = run(&mut gate, &mut now, 60, 25.0);
        assert_eq!(on.iter().filter(|d| d.switched.is_some()).count(), 1);
        assert!(on.last().unwrap().on);
        // 2.5 s at 20 fps: off, once, with the rendered rate said.
        let off = run(&mut gate, &mut now, 50, 50.0);
        let switch = off.iter().find_map(|d| d.switched).unwrap();
        assert!((15.0..=30.0).contains(&switch), "{switch}");
        assert!(!off.last().unwrap().on);
    }

    #[test]
    fn a_short_dip_does_not_switch_it_off() {
        let (mut gate, mut now) = (Gate::default(), 0);
        run(&mut gate, &mut now, 240, 25.0);
        assert!(gate.on);
        // Half a second of 22 fps within steady 40: the 2 s median stays fast.
        run(&mut gate, &mut now, 11, 45.0);
        assert!(run(&mut gate, &mut now, 80, 25.0).iter().all(|d| d.on && d.switched.is_none()));
    }

    #[test]
    fn no_switch_within_the_hold() {
        let (mut gate, mut now) = (Gate::default(), 0);
        run(&mut gate, &mut now, 240, 25.0);
        let first = run(&mut gate, &mut now, 60, 60.0);
        assert_eq!(first.iter().filter(|d| d.switched.is_some()).count(), 1);
        // Fast again at once: not back on within 2 s of the switch.
        let back = run(&mut gate, &mut now, 70, 25.0);
        assert!(back.iter().all(|d| !d.on));
    }

    #[test]
    fn zero_means_always() {
        let (mut gate, mut now) = (Gate::default(), 0);
        now += 100_000;
        assert_eq!(gate.present(now, 0), Decision { on: true, switched: None });
    }
}
