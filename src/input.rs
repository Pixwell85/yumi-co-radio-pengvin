// SPDX-License-Identifier: GPL-3.0-or-later
use std::collections::VecDeque;
#[derive(Default)]
pub struct Input {
    keys: [bool; 2],
    queue: VecDeque<(u32, u64)>,
    pub power: bool,
}
impl Input {
    fn push(&mut self, command: u32, now: u64) {
        if self.queue.len() < 32 {
            self.queue.push_back((command, now));
        }
    }
    pub fn keys(&mut self, held: &[u8], now: u64) {
        let ctrl = [0x11, 0xa2, 0xa3].iter().any(|v| held.contains(v));
        let shift = [0x10, 0xa0, 0xa1].iter().any(|v| held.contains(v));
        for (i, (key, command)) in [(b'H', 6), (b'P', 7)]
            .into_iter()
            .enumerate()
        {
            let down = held.contains(&key) && ctrl && shift;
            if down && !self.keys[i] {
                self.push(command, now);
            }
            self.keys[i] = down;
        }
    }
    pub fn pad(&mut self, buttons: u32) {
        // PengVIn GameInput: A=bit 2.
        self.power = buttons & (1 << 2) != 0;
    }
    pub fn drain(&mut self, now: u64, eligible: bool) -> Vec<u32> {
        self.queue
            .drain(..)
            .filter_map(|(command, at)| {
                (eligible && now >= at && now - at <= 250_000_000).then_some(command)
            })
            .collect()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_whole_chords_count_once_and_stale_or_unfocused_ones_are_dropped() {
        let mut input = Input::default();
        input.keys(b"HPLJ", 1);
        assert!(input.drain(1, true).is_empty());
        input.keys(&[0x11, 0x10, b'H'], 2);
        input.keys(&[0x11, 0x10, b'H'], 3);
        assert_eq!(input.drain(3, true), vec![6]);
        input.keys(&[0x11, 0x10, b'P'], 4);
        assert!(input.drain(250_000_005, true).is_empty());
        for _ in 0..64 {
            input.keys(&[], 5);
            input.keys(&[0x11, 0x10, b'P'], 5);
        }
        assert_eq!(input.drain(5, true).len(), 32);
        input.keys(&[], 6);
        input.keys(&[0x11, 0x10, b'P'], 6);
        assert!(input.drain(6, false).is_empty());
        input.pad(1 << 2);
        assert!(input.power);
    }
}
