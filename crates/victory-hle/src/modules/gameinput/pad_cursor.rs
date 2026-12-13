//! Stationary-anchor Windows cursor auto-hide on physical gamepad gestures
//! (opt-in via `VICTORY_HIDE_PAD_CURSOR=1`).
//!
//! Ported from `larp-main` (`crates/larp-hle/src/modules/gameinput/mouse/pad_cursor.rs`,
//! GPL-3.0-or-later).
//!
//! The window thread owns the cursor and tracks the exact screen coordinates
//! where the cursor was hidden. Any pointer movement, mouse click, wheel, key
//! press, focus loss, or `F6` unlock immediately resumes normal Windows cursor
//! handling, while caption bars and resize borders always keep their cursors.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{PtInRect, ScreenToClient};
use windows_sys::Win32::UI::WindowsAndMessaging as wm;

const REFRESH: u32 = wm::WM_APP + 0x50;
const CLEAR: u32 = wm::WM_APP + 0x51;

type Anchor = (usize, i32, i32);

thread_local! {
    static HIDDEN_AT: Cell<Option<Anchor>> = const { Cell::new(None) };
}

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("VICTORY_HIDE_PAD_CURSOR")
            .ok()
            .and_then(|s| super::parse_flag_str(&s))
            == Some(true)
    })
}

fn position() -> Option<POINT> {
    let mut p = POINT::default();
    // SAFETY: valid writable output buffer.
    (unsafe { wm::GetCursorPos(&mut p) } != 0).then_some(p)
}

fn is_foreground(hwnd: HWND) -> bool {
    // SAFETY: plain Win32 query.
    !hwnd.is_null() && unsafe { wm::GetForegroundWindow() == hwnd }
}

fn our_foreground_hwnd() -> Option<HWND> {
    // SAFETY: plain Win32 queries.
    unsafe {
        let hwnd = wm::GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        wm::GetWindowThreadProcessId(hwnd, &mut pid);
        (pid == std::process::id()).then_some(hwnd)
    }
}

fn over_client(hwnd: HWND, p: POINT) -> bool {
    // SAFETY: plain Win32 window queries with live handle and stack values.
    unsafe {
        let under = wm::WindowFromPoint(p);
        if under.is_null() || (under != hwnd && wm::IsChild(hwnd, under) == 0) {
            return false;
        }
        // Test the actual client under the pointer to preserve caption and resize cursors.
        let mut client = p;
        let mut bounds = RECT::default();
        wm::GetClientRect(under, &mut bounds) != 0
            && ScreenToClient(under, &mut client) != 0
            && PtInRect(&bounds, client) != 0
    }
}

fn owns_cursor(hwnd: HWND) -> bool {
    HIDDEN_AT
        .get()
        .is_some_and(|(owner, ..)| owner == hwnd as usize)
}

fn still_at(anchor: &Cell<Option<Anchor>>, current: Option<Anchor>) -> bool {
    if anchor.get() != current {
        anchor.set(None);
    }
    anchor.get().is_some()
}

/// Called from the input poll thread on gamepad / keyboard activity.
/// On a rising physical gamepad gesture (when `VICTORY_HIDE_PAD_CURSOR=1` and
/// not manually unlocked via `F6`), posts a stationary-anchor hide request to
/// the window thread.
pub(super) fn on_poll(pad: bool, keyboard: bool) {
    if !enabled() {
        return;
    }
    static PAD_HELD: AtomicBool = AtomicBool::new(false);
    let pressed = !PAD_HELD.swap(pad, Ordering::Relaxed) && pad;
    if keyboard || super::user_unlocked() {
        if let Some(hwnd) = our_foreground_hwnd() {
            // SAFETY: private WM_APP message to our own foreground window.
            unsafe { wm::PostMessageW(hwnd, CLEAR, 0, 0) };
        }
        return;
    }
    if pressed {
        on_controller_gesture();
    }
}

/// Posts a stationary-anchor cursor-hide request to our foreground window.
pub(super) fn on_controller_gesture() {
    if !enabled() || super::user_unlocked() {
        return;
    }
    if let Some(hwnd) = our_foreground_hwnd()
        && let Some(p) = position()
    {
        // The window thread checks this exact position again before hiding.
        // SAFETY: private WM_APP message to our own foreground window.
        unsafe { wm::PostMessageW(hwnd, REFRESH, p.x as usize, p.y as isize) };
    }
}

/// Clears any window-thread cursor hide anchor (e.g. on focus loss).
pub(super) fn clear_local() {
    HIDDEN_AT.set(None);
}

fn apply_gesture(hwnd: HWND, x: i32, y: i32) {
    // Discard stale requests if focus, unlock state, or pointer position changed in transit.
    if enabled()
        && is_foreground(hwnd)
        && !super::user_unlocked()
        && let Some(p) = position()
        && (p.x, p.y) == (x, y)
        && over_client(hwnd, p)
    {
        HIDDEN_AT.set(Some((hwnd as usize, x, y)));
        // SAFETY: hides cursor over our own foreground client area on the window thread.
        unsafe { wm::SetCursor(std::ptr::null_mut()) };
    }
}

fn hide_client_cursor(hwnd: HWND, message: u32, lparam: isize) -> bool {
    if message != wm::WM_SETCURSOR
        || (lparam & 0xffff) as u32 != wm::HTCLIENT
        || super::user_unlocked()
        || !is_foreground(hwnd)
    {
        return false;
    }
    // SAFETY: hides cursor over our own foreground client area on the window thread.
    unsafe { wm::SetCursor(std::ptr::null_mut()) };
    true
}

/// Window-procedure filter for `lifecycle::window_proc`.
/// Returns `Some(result)` when the message was handled (suppressing `DefWindowProc`).
pub(super) fn handle(hwnd: HWND, message: u32, wparam: usize, lparam: isize) -> Option<isize> {
    if message == REFRESH {
        apply_gesture(hwnd, wparam as i32, lparam as i32);
        return Some(0);
    }
    if message == CLEAR {
        if owns_cursor(hwnd) {
            HIDDEN_AT.set(None);
            if is_foreground(hwnd) && position().is_some_and(|p| over_client(hwnd, p)) {
                // SAFETY: restores standard arrow cursor on the window thread.
                let arrow = unsafe { wm::LoadCursorW(std::ptr::null_mut(), wm::IDC_ARROW) };
                if !arrow.is_null() {
                    unsafe { wm::SetCursor(arrow) };
                }
            }
        }
        return Some(0);
    }
    if !owns_cursor(hwnd) {
        return None;
    }
    match message {
        wm::WM_SETCURSOR | wm::WM_MOUSEMOVE => {
            let current = position().map(|p| (hwnd as usize, p.x, p.y));
            let stationary = HIDDEN_AT.with(|anchor| still_at(anchor, current));
            if stationary
                && message == wm::WM_SETCURSOR
                && hide_client_cursor(hwnd, message, lparam)
            {
                return Some(1);
            }
        }
        wm::WM_ACTIVATE if wparam & 0xffff == wm::WA_INACTIVE as usize => HIDDEN_AT.set(None),
        wm::WM_KILLFOCUS
        | wm::WM_DESTROY
        | wm::WM_NCDESTROY
        | wm::WM_LBUTTONDOWN
        | wm::WM_RBUTTONDOWN
        | wm::WM_MBUTTONDOWN
        | wm::WM_XBUTTONDOWN
        | wm::WM_MOUSEWHEEL
        | wm::WM_KEYDOWN
        | wm::WM_SYSKEYDOWN => HIDDEN_AT.set(None),
        _ => {}
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stationary_refresh_keeps_the_cursor_hidden_until_the_mouse_moves() {
        let start = Some((1, -125, 56));
        let anchor = Cell::new(start);
        assert!(still_at(&anchor, start));
        assert!(still_at(&anchor, start));
        assert!(!still_at(&anchor, Some((1, -124, 56))));
        assert!(!still_at(&anchor, start));
        anchor.set(start);
        assert!(!still_at(&anchor, None));
    }
}
