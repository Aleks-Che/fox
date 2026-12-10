//! Keep a sampled digital KB/M tap visible to one current-reading request for
//! the stand-in pad. With an 8 ms poll, a short press and release can both
//! precede the next title frame (30 fps reads ~33 ms apart); the tap is sampled
//! at one poll but gone by the time the title reads. Never replay taps after a
//! long stall or when the stand-in is not the active input; analog stick motion
//! follows its own rules. Ported from larp-main (`gameinput/taps.rs`,
//! GPL-3.0-or-later).
use super::PadState;

#[derive(Default)]
pub(super) struct Taps {
    previous: u16,
    pending: u16,
    expires: [u64; 16],
}

fn bits(p: PadState) -> u16 {
    (p.buttons & 0x3fff) as u16
        | (u16::from(p.left_trigger > 0.5) << 14)
        | (u16::from(p.right_trigger > 0.5) << 15)
}

impl Taps {
    /// `keys`: the stand-in pad sampled this poll. `active`: whether it is the
    /// input the title sees (one pad, or no host pad). `now`: microseconds.
    pub(super) fn poll(&mut self, mut keys: PadState, active: bool, now: u64) -> PadState {
        if !active {
            self.previous = 0;
            self.pending = 0;
            return keys;
        }
        let down = bits(keys);
        let rising = down & !std::mem::replace(&mut self.previous, down);
        self.pending |= rising;
        let mut check = self.pending;
        while check != 0 {
            let i = check.trailing_zeros() as usize;
            let bit = 1u16 << i;
            check &= !bit;
            if rising & bit != 0 {
                self.expires[i] = now.saturating_add(100_000);
            } else if now >= self.expires[i] {
                self.pending &= !bit;
            }
        }
        keys.buttons |= u32::from(self.pending & 0x3fff);
        if self.pending & (1 << 14) != 0 {
            keys.left_trigger = 1.0;
        }
        if self.pending & (1 << 15) != 0 {
            keys.right_trigger = 1.0;
        }
        keys
    }

    /// The title read `pad`: the taps it saw are spent.
    pub(super) fn read(&mut self, pad: PadState) {
        self.pending &= !bits(pad);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::A;

    #[test]
    fn a_16ms_press_reaches_a_30fps_reader_once() {
        let neutral = PadState::default();
        let held = PadState { buttons: A, right_trigger: 1., ..neutral };
        let mut t = Taps::default();
        t.poll(held, true, 8_000);
        assert_eq!(t.poll(neutral, true, 24_000), held);
        // The title reads it: the tap is spent.
        t.read(held);
        assert_eq!(t.poll(neutral, true, 32_000), neutral);
    }

    #[test]
    fn unread_edges_expire_and_inactive_discards_them() {
        let mut t = Taps::default();
        let rest = PadState::default();
        t.poll(PadState { left_trigger: 1., right_x: 0.8, ..rest }, true, 5);
        let second = PadState { buttons: A, ..rest };
        t.poll(second, true, 80_005);
        // The left-trigger edge expired unread; the A edge is still pending.
        assert_eq!(t.poll(rest, true, 100_005), second);
        assert_eq!(t.poll(rest, false, 105_005), rest);
        assert_eq!(t.poll(rest, true, 115_005), rest);
    }
}
