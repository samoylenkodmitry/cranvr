//! Which hands the app holds back from the game.
//!
//! A hand that points at a panel or handle of the app presses it with its trigger and works it with
//! its thumbstick. The game must not see those inputs (see `host/src/hand_mask.rs`). This file
//! decides, for each frame of the headset, which hands the app holds. The sender puts the answer
//! into the datagram that carries the same frame's input (`InputHold`).
//!
//! Cranpose gives each hand a pointer of its own:
//! - panel hover arrives via `PointerId(1)` / `PointerId(2)` (`hover.rs`);
//! - panel handle state (`Hovered`, `Pressed`, `Carrying`, `Resizing`) arrives per hand on
//!   `XrFrame::handle(hand)` from the exact frame of the trigger press before the 24 mm drag slop,
//!   leaving the other hand free;
//! - while the hand menu is open, the hand(s) that work it (`menu_workers`) stay held back until
//!   the menu closes (or auto-closes after 20 s idle).
//!
//! A pull on a panel or handle keeps that hand held until its trigger lets go, also when the ray
//! leaves the panel during a drag. A hand stays held for `RELEASE_DELAY` after the ray left the
//! last panel or handle. The host keeps a press that is still down away from the game after the
//! hold ends.

use cranpose_xr::HandleState;
use std::time::Duration;

/// A trigger counts as down above `PRESS` and as up below `RELEASE`, as in Cranpose's pointer.
const PRESS: f32 = 0.6;
const RELEASE: f32 = 0.4;
/// A hand stays held this long after the ray left the last panel or handle, so a ray that crosses
/// a gap between two panels, or a release that turns the controller, does not leak a press to the
/// game.
pub const RELEASE_DELAY: Duration = Duration::from_millis(150);
/// A pull counts as a pull on a panel when the ray was on a panel or handle this long before it.
/// The pull of a trigger turns the controller, and Cranpose takes the point from just before the
/// pull.
const PULL_LOOKBACK: Duration = Duration::from_millis(250);

/// What the app knows in one frame of the headset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoldFrame {
    /// The frame's time, on any clock that rises
    pub time: Duration,
    /// Whether each hand's pointer is over a panel of the app, left then right
    pub hover: [bool; 2],
    /// Each hand's move/resize handle state from `XrFrame::handle(hand)`, left then right
    pub handle: [Option<HandleState>; 2],
    /// How far each hand's trigger is pulled, or how far its index finger pinches, from 0 to 1
    pub trigger: [f32; 2],
    /// The hands that work the open hand menu, left then right: the other hand of a menu on a hand,
    /// or the hands that point at a menu in front of the user (`menu_place::workers`). None while the
    /// menu is closed.
    pub menu_workers: [bool; 2],
}

/// The state of the rule across frames.
#[derive(Clone, Copy, Debug, Default)]
pub struct PanelHold {
    down: [bool; 2],
    /// The hand pulled its trigger over a panel or handle and has not let go
    pressing: [bool; 2],
    /// When each hand's ray was last on a panel or handle
    hovered_at: [Option<Duration>; 2],
}

impl PanelHold {
    /// The hands that the app holds back from the game in this frame, left then right.
    pub fn update(&mut self, frame: &HoldFrame) -> [bool; 2] {
        let was_down = self.down;
        for hand in 0..2 {
            let trigger = frame.trigger[hand];
            self.down[hand] = if was_down[hand] { trigger > RELEASE } else { trigger >= PRESS };
            if frame.hover[hand] || frame.handle[hand].is_some() {
                self.hovered_at[hand] = Some(frame.time);
            }
        }
        let hover_within = |hand: usize, within: Duration| self.hovered_at[hand].is_some_and(|at| frame.time.saturating_sub(at) <= within);
        let mut held = [false; 2];
        for hand in 0..2 {
            // A pull over a panel or handle is a press on it, which lasts until the trigger lets go
            if self.down[hand] && !was_down[hand] && hover_within(hand, PULL_LOOKBACK) {
                self.pressing[hand] = true;
            }
            if !self.down[hand] {
                self.pressing[hand] = false;
            }
            let holding_handle = frame.handle[hand].is_some_and(HandleState::is_held);
            held[hand] = frame.menu_workers[hand]
                || self.pressing[hand]
                || holding_handle
                || hover_within(hand, RELEASE_DELAY);
        }
        held
    }

    /// Forgets everything: the app lost the input focus, or the link ended.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
#[path = "tests/hold.rs"]
mod tests;
