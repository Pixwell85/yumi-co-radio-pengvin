// SPDX-License-Identifier: GPL-3.0-or-later
use std::collections::VecDeque;
#[derive(Default)]
pub struct Input {
    keys: [bool; 5],
    pads: [bool; 2],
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
        let alt = [0x12, 0xa4, 0xa5].iter().any(|v| held.contains(v));
        for (i, (key, command)) in [(b'L', 1), (b'J', 2), (b'K', 3), (b'H', 6), (b'P', 7)]
            .into_iter()
            .enumerate()
        {
            let down = held.contains(&key)
                && match command {
                    1 | 2 => true,
                    3 => ctrl && alt,
                    _ => ctrl && shift,
                };
            if down && !self.keys[i] {
                self.push(command, now);
            }
            self.keys[i] = down;
        }
    }
    pub fn pad(&mut self, buttons: u32, now: u64) {
        // PengVIn GameInput: A=bit 2, B=bit 3, X=bit 4.
        self.power = buttons & (1 << 2) != 0;
        for (i, mask) in [1 << 3, 1 << 4].into_iter().enumerate() {
            let down = buttons & mask != 0;
            if down && !self.pads[i] {
                self.push(i as u32 + 1, now);
            }
            self.pads[i] = down;
        }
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
    fn controller_bindings_remain_x_previous_b_next_and_custom_volume_is_removed() {
        let mut input = Input::default();
        input.pad(1 << 4, 1);
        assert_eq!(input.drain(1, true), vec![2]);
        input.pad(1 << 3, 2);
        assert_eq!(input.drain(2, true), vec![1]);
        input.keys(&[0x11, 0x12, b'U'], 3);
        input.keys(&[0x11, 0x12, b'M'], 4);
        assert!(input.drain(4, true).is_empty());
    }
    #[test]
    fn input_edges_are_bounded_and_stale_or_unfocused_events_are_discarded() {
        let input = std::sync::Mutex::new(Input::default());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut i = input.lock().unwrap();
                i.keys(&[76], 1);
                i.keys(&[76], 2);
            });
            scope.spawn(|| {
                input.lock().unwrap().pad(8, 1);
            });
        });
        let mut input = input.into_inner().unwrap();
        assert_eq!(input.drain(2, true), vec![1, 1]);
        input.keys(&[], 3);
        input.keys(&[74], 4);
        assert!(input.drain(250_000_005, true).is_empty());
        for _ in 0..64 {
            input.keys(&[], 5);
            input.keys(&[74], 5);
        }
        assert_eq!(input.drain(5, true).len(), 32);
        input.pad(0, 6);
        input.pad(16, 6);
        assert!(input.drain(6, false).is_empty());
    }
}
