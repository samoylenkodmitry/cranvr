//! The presses and releases that fell between two inputs of the client.
//!
//! The client counts the changes of each button and touch from one headset frame to the next
//! (`cranvr_proto::message::Edges`). A frame that its sender took too late, or a datagram that got
//! lost, never reaches the host, so a quick press and its release can both fall between two inputs
//! that the host gets. The newest input then shows the button as it was before. Its counts show that
//! it changed. The host plays the state between the two inputs to the game first, then the newest
//! input. The game's runtime keeps a press that comes and goes between two of the game's frames for
//! one frame (runtime patch 0024), so the game sees it.
//!
//! The runtime shows a game at most one state between two of its frames that differs from the state
//! before, so one state between two inputs is all that the host plays. A button that changed more
//! often than that in the gap shows one press.

use cranvr_proto::message::{buttons, HandInput, Input};

/// The input that the client had between `before` and `now`: `now` with each button and touch flipped
/// that changed in between and came back to its state of `before`. `None` when no button and no touch
/// did.
///
/// The trigger and the grip reach a game as values, and a game reads a click of either from its
/// value. A flipped click therefore pulls the trigger or the grip fully, or lets it go, in that input.
/// The other values stay those of `now`.
pub fn between(before: &Input, now: &Input) -> Option<Input> {
    let mut out = *now;
    let mut any = false;
    for (hand, (before, now)) in out.hands.iter_mut().zip(before.hands.iter().zip(&now.hands)) {
        let buttons = came_back(before.buttons, now.buttons, &before.edges.buttons, &now.edges.buttons);
        let touches = came_back(before.touches, now.touches, &before.edges.touches, &now.edges.touches);
        if buttons == 0 && touches == 0 {
            continue;
        }
        any = true;
        hand.buttons ^= buttons;
        hand.touches ^= touches;
        pull(hand, buttons, buttons::TRIGGER_CLICK, |hand| &mut hand.trigger);
        pull(hand, buttons, buttons::GRIP_CLICK, |hand| &mut hand.grip);
    }
    any.then_some(out)
}

/// The bits that have the same state in both inputs and changed in between, by their counts. A bit
/// that came back changed an even number of times. An odd count with the same state means that the
/// client left changes out: it counts none for a hand that a panel of the app holds back, so a press
/// that began on a panel and ended off it counts only its release. That is no press of the game.
fn came_back(before: u32, now: u32, counted_before: &[u8; buttons::BITS], counted_now: &[u8; buttons::BITS]) -> u32 {
    (0..buttons::BITS)
        .filter(|&bit| {
            let changes = counted_now[bit].wrapping_sub(counted_before[bit]);
            (before ^ now) & (1 << bit) == 0 && changes != 0 && changes.is_multiple_of(2)
        })
        .fold(0, |bits, bit| bits | 1 << bit)
}

/// Pulls the value of a click fully, or lets it go, when the click flipped.
fn pull(hand: &mut HandInput, flipped: u32, click: u32, value: fn(&mut HandInput) -> &mut f32) {
    if flipped & click != 0 {
        let down = hand.buttons & click != 0;
        *value(hand) = if down { 1.0 } else { 0.0 };
    }
}
