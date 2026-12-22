// SPDX-License-Identifier: GPL-3.0-or-later
use crate::backend::{INTERIOR, POWERED, SELECTED, State};

#[derive(Default)]
pub struct Vehicle {
    selected: bool,
}

impl Vehicle {
    pub fn apply(&mut self, state: &mut State, seated: bool, ours: bool, powered: bool) {
        state.flags &= !(INTERIOR | POWERED);
        if seated {
            self.selected = ours;
            state.flags |= INTERIOR;
            if ours && powered {
                state.flags |= POWERED;
            }
        }
        // Keep the stopped receiver's identity while on foot so the desktop
        // worker can acknowledge its pause even if it misses the exit tick.
        // Personal receivers are applied afterwards and can explicitly power on.
        if self.selected {
            state.flags |= SELECTED;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::VALID;

    #[test]
    fn leaving_a_vehicle_stops_its_receiver_until_reentry() {
        let mut vehicle = Vehicle::default();
        let cases = [
            (true, true, true, SELECTED | POWERED | INTERIOR),
            // The previous receiver may still report enabled after the player exits.
            (false, true, true, SELECTED),
            (false, false, false, SELECTED),
            (true, true, true, SELECTED | POWERED | INTERIOR),
            (true, true, false, SELECTED | INTERIOR),
            // Entering a different station must not inherit our stopped receiver.
            (true, false, true, INTERIOR),
            (false, false, false, 0),
        ];
        for (seated, ours, powered, expected) in cases {
            let mut state = State {
                flags: VALID,
                ..State::default()
            };
            vehicle.apply(&mut state, seated, ours, powered);
            assert_eq!(state.flags, VALID | expected);
        }
    }
}
