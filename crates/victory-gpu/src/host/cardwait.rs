//! Bounded GPU fence waits with 1-second slices, `GetDeviceRemovedReason()`
//! polling, 5-second slow-wait reporting, and configurable timeout
//! (`VICTORY_CARD_WAIT_BOUND_S`, default 30 s; `0` = unbounded).
//!
//! Ported from VODKA (`larp-gpu/src/host/cardwait.rs`, GPL-3.0-or-later).

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Off,
    Report,
    Watchdog,
}

pub(super) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(
        || match std::env::var("VICTORY_CARD_WAIT").as_deref().map(str::trim) {
            Ok("0" | "off") => Mode::Off,
            Ok("report") => Mode::Report,
            _ => Mode::Watchdog,
        },
    )
}

fn bound() -> Option<Duration> {
    static SECONDS: OnceLock<u64> = OnceLock::new();
    let seconds = *SECONDS.get_or_init(|| {
        std::env::var("VICTORY_CARD_WAIT_BOUND_S")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(30)
    });
    (seconds != 0).then(|| Duration::from_secs(seconds))
}

/// Waits on a host GPU fence completion event in one-second slices so device
/// removal and a stuck GPU are detected and reported with TDR diagnostics
/// rather than deadlocking indefinitely.
pub(super) fn wait(event: HANDLE, what: &str, on_slow: impl FnOnce()) {
    let mode = mode();
    let start = Instant::now();
    let _stall = crate::stall::doing(crate::stall::Doing::CardWait, 0);
    let bound = bound();
    let mut on_slow = Some(on_slow);
    loop {
        let slice = if mode == Mode::Watchdog {
            1000
        } else {
            INFINITE
        };
        // SAFETY: the caller owns this event for the duration of the wait.
        let result = unsafe { WaitForSingleObject(event, slice) };
        if result == WAIT_OBJECT_0 {
            let elapsed = start.elapsed();
            super::note_hitch_us(super::HITCH_GPU_WAIT, elapsed.as_micros() as u64);
            if elapsed >= Duration::from_secs(1) {
                tracing::warn!(what, ms = elapsed.as_millis() as u64, "card wait ended");
            }
            return;
        }
        if result != WAIT_TIMEOUT {
            crate::tdr::log();
            super::fail(format_args!(
                "card wait for {what} failed ({:#x})",
                result.0
            ));
        }
        // SAFETY: a plain query on the live host device.
        if let Some(host) = super::host_made()
            && let Err(e) = unsafe { host.device.GetDeviceRemovedReason() }
        {
            crate::tdr::log();
            super::fail(format_args!(
                "host GPU device removed while waiting for {what} ({e})"
            ));
        }
        let elapsed = start.elapsed();
        if bound.is_some_and(|bound| elapsed >= bound) {
            let (started, finished) = super::submissions();
            let context = format!(
                "card wait for {what} exceeded VICTORY_CARD_WAIT_BOUND_S after {} s, submissions started {started}, finished {finished}",
                elapsed.as_secs(),
            );
            crate::tdr::log();
            crate::stall::say(&context);
            super::fail(format_args!("{context}"));
        }
        if elapsed >= Duration::from_secs(5)
            && let Some(on_slow) = on_slow.take()
        {
            tracing::warn!(
                what,
                secs = elapsed.as_secs(),
                "card wait taking >5 s (GPU busy or stalling)"
            );
            on_slow();
        }
    }
}
