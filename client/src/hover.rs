//! Which panels of the app each hand's pointer is over, and each hand's panel handle state.
//!
//! The rule for the hands that the app holds back from the game (`hold.rs`) needs to know which
//! hand's ray is on a panel of the app. Cranpose gives each hand a pointer of its own. A pointer event
//! carries the id of its pointer: `PointerId(1)` is the left hand and `PointerId(2)` the right hand. A
//! panel that holds composables marks its root with [`hover_modifier`], which reads the events of the
//! panel's pointers. A surface (a display) reports the same from its own pointer events through
//! [`set`].
//!
//! An event with another id comes from the window's mouse or from a Cranpose that has one pointer.
//! It counts for both hands: the app cannot tell which hand points, so it holds back both.
//!
//! Each hand's move/resize handle state (`Hovered`, `Pressed`, `Carrying`, `Resizing`) comes directly
//! from `XrFrame::handle(hand)` in the headset frame loop and is recorded via [`set_handles`] so UI
//! consumers (such as controller-model visibility) can read it without locks.
//!
//! The registry is a set of bits in atomics, so the headset's frame loop reads it without a lock.

use cranpose::{prelude::*, PointerEventKind};
use cranpose_xr::HandleState;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

/// The names of the panels, as bit numbers
pub const CONSOLE: u32 = 0;
pub const CONNECTION: u32 = 1;
pub const STATS: u32 = 2;
pub const MENU: u32 = 3;
pub const STRIP: u32 = 4;
/// The ball on an open palm (`palm.rs`)
pub const PALM: u32 = 5;
/// The gem that records what the headset shows (`record_gem.rs`)
pub const GEM: u32 = 6;
/// The Mac keyboard panel (`keyboard_panel.rs`)
pub const KEYBOARD: u32 = 7;
/// The first bit of the displays: the display of stream `s` has bit `DISPLAY + s`
pub const DISPLAY: u32 = 8;
/// The display panel's floating pointer menu (`window_panel.rs`)
pub const POINTER_MENU: u32 = 20;
/// The display cutout selection overlay (`cutout_panel.rs`)
pub const CUTOUT_OVERLAY: u32 = 21;
/// The cutout selection toolbar (`cutout_panel.rs`)
pub const CUTOUT_BAR: u32 = 22;
/// The gem that takes a headset screenshot (`record_gem.rs`)
pub const SCREENSHOT_GEM: u32 = 23;
/// Floating cutout screenshot pieces (`cutout_panel.rs`, bits 24..31)
pub const CUTOUT_PIECE: u32 = 24;
/// Under-display cutout pyramid buttons (`cutout_panel.rs`, bits 32..35)
pub const CUTOUT_GEM: u32 = 32;
/// Hover-only close buttons on floating cutout pieces (`cutout_panel.rs`, bits 36..43)
pub const CUTOUT_CLOSE: u32 = 36;

/// The panels that each pointer is over: the left hand's, the right hand's and the one that names no
/// hand
static HOVERED: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
/// Each hand's handle state from the last headset frame, left then right.
static HANDLES: [AtomicU8; 2] = [AtomicU8::new(0), AtomicU8::new(0)];
/// When a pointer was last over a panel, in milliseconds on the headset's clock, or 0
static LAST_MS: AtomicU64 = AtomicU64::new(0);

const HANDLE_NONE: u8 = 0;
const HANDLE_HOVERED: u8 = 1;
const HANDLE_PRESSED: u8 = 2;
const HANDLE_CARRYING: u8 = 3;
const HANDLE_RESIZING: u8 = 4;

fn encode_handle(state: Option<HandleState>) -> u8 {
    match state {
        None => HANDLE_NONE,
        Some(HandleState::Hovered) => HANDLE_HOVERED,
        Some(HandleState::Pressed) => HANDLE_PRESSED,
        Some(HandleState::Carrying) => HANDLE_CARRYING,
        Some(HandleState::Resizing) => HANDLE_RESIZING,
    }
}

fn decode_handle(raw: u8) -> Option<HandleState> {
    match raw {
        HANDLE_HOVERED => Some(HandleState::Hovered),
        HANDLE_PRESSED => Some(HandleState::Pressed),
        HANDLE_CARRYING => Some(HandleState::Carrying),
        HANDLE_RESIZING => Some(HandleState::Resizing),
        _ => None,
    }
}

/// The slot of a pointer: 0 for the left hand, 1 for the right hand and 2 for any other pointer.
fn slot_of(pointer: u64) -> usize {
    match pointer {
        1 => 0,
        2 => 1,
        _ => 2,
    }
}

/// Marks the panel `id` as hovered by the pointer `pointer` (a `PointerId`'s number) or not.
pub fn set(id: u32, pointer: u64, hovered: bool) {
    let bit = 1u64 << id;
    let slot = &HOVERED[slot_of(pointer)];
    let before = if hovered { slot.fetch_or(bit, Ordering::Relaxed) } else { slot.fetch_and(!bit, Ordering::Relaxed) };
    // The gem's hover changes its color: the log says which pointer rests on it, for a test
    if id == GEM && (before & bit != 0) != hovered {
        log::info!("{} pointer {} the gem that records", ["the left", "the right", "a"][slot_of(pointer)], if hovered { "rests on" } else { "leaves" });
    }
}

/// Whether any pointer is over the panel `id`.
pub fn is_panel_hovered(id: u32) -> bool {
    let bit = 1u64 << id;
    HOVERED.iter().any(|slot| slot.load(Ordering::Relaxed) & bit != 0)
}

/// Ends the hover of the panel `id` for every pointer: the panel left the composition.
pub fn clear_panel(id: u32) {
    for slot in &HOVERED {
        slot.fetch_and(!(1u64 << id), Ordering::Relaxed);
    }
}

/// Records each hand's panel handle state from `XrFrame`, left then right.
pub fn set_handles(handles: [Option<HandleState>; 2]) {
    HANDLES[0].store(encode_handle(handles[0]), Ordering::Relaxed);
    HANDLES[1].store(encode_handle(handles[1]), Ordering::Relaxed);
}

/// Each hand's panel handle state from the last headset frame, left then right.
pub fn handles() -> [Option<HandleState>; 2] {
    [decode_handle(HANDLES[0].load(Ordering::Relaxed)), decode_handle(HANDLES[1].load(Ordering::Relaxed))]
}

/// Whether each hand is hovering or holding a panel handle, left then right.
pub fn handle_active() -> [bool; 2] {
    handles().map(|state| state.is_some())
}

/// Notes that a pointer is over a panel at `now_ms`. The frame loop calls it for each frame in which
/// a panel is hovered.
pub fn mark(now_ms: u64) {
    LAST_MS.store(now_ms.max(1), Ordering::Relaxed);
}

/// How long no pointer has been over a panel, or `None` before the first time.
pub fn idle_for(now_ms: u64) -> Option<std::time::Duration> {
    match LAST_MS.load(Ordering::Relaxed) {
        0 => None,
        last => Some(std::time::Duration::from_millis(now_ms.saturating_sub(last))),
    }
}

/// Passive screenshot cutout bitmaps (`CUTOUT_PIECE..CUTOUT_PIECE+8`): read-only images whose
/// only interactive targets are their `X` close button (`CUTOUT_CLOSE`) and move/resize handles
/// (`XrFrame::handle`). Excluded from `hands()` so sweeping a controller through a pinned cutout
/// during a game does not flash controller models or hold back game inputs.
const PASSIVE_BITS: u64 = 0xFF << CUTOUT_PIECE;

/// Whether the left hand's and the right hand's pointers are over an interactive panel of the app.
/// A pointer that names no hand counts for both.
pub fn hands() -> [bool; 2] {
    let mask = !PASSIVE_BITS;
    let (left, right, other) = (
        HOVERED[0].load(Ordering::Relaxed) & mask,
        HOVERED[1].load(Ordering::Relaxed) & mask,
        HOVERED[2].load(Ordering::Relaxed) & mask,
    );
    [left | other != 0, right | other != 0]
}

/// The bits of the hand menu and of its balls
const MENU_BITS: u64 = 1 << MENU | 1 << STRIP | 1 << PALM;

/// Whether the left hand's and the right hand's pointers are over an interactive panel of the app
/// other than the hand menu and its ball. A pointer that names no hand counts for both.
pub fn hands_off_menu() -> [bool; 2] {
    let mask = !(MENU_BITS | PASSIVE_BITS);
    let other = HOVERED[2].load(Ordering::Relaxed) & mask;
    [0, 1].map(|slot| (HOVERED[slot].load(Ordering::Relaxed) & mask) | other != 0)
}

/// Whether any pointer is over the hand menu or its ball.
pub fn on_menu() -> bool {
    HOVERED.iter().any(|slot| slot.load(Ordering::Relaxed) & MENU_BITS != 0)
}

/// Forgets every hover and handle state: the app lost the input focus, so no pointer points at anything.
pub fn clear() {
    for slot in &HOVERED {
        slot.store(0, Ordering::Relaxed);
    }
    set_handles([None, None]);
}

/// What a pointer event does to the hover of a panel: `Some(true)` while the pointer is over it,
/// `Some(false)` when it left, and `None` for an event that says nothing of it.
pub fn hover_of(kind: PointerEventKind) -> Option<bool> {
    match kind {
        PointerEventKind::Exit => Some(false),
        PointerEventKind::Enter | PointerEventKind::Move | PointerEventKind::Down | PointerEventKind::Up => Some(true),
        _ => None,
    }
}

/// The modifier that reports which hands' pointers are over a panel's root. The panel puts it on its
/// root composable. A panel that leaves the composition while hovered ends its hover.
#[composable]
pub fn hover_modifier(id: u32) -> Modifier {
    DisposableEffect(id, move |_| DisposableEffectResult::new(move || clear_panel(id)));
    Modifier::empty().pointer_input(id, move |scope| async move {
        scope
            .await_pointer_event_scope(move |events| async move {
                loop {
                    let event = events.await_pointer_event().await;
                    if let Some(hovered) = hover_of(event.kind) {
                        set(id, event.id.0, hovered);
                    }
                    // The log says where a ray enters the hand menu, its ball, the console or the gem
                    // and where it presses them, so a test reads the panel's place from the point that the ray
                    // was aimed at
                    let verb = match event.kind {
                        PointerEventKind::Enter => Some("enters"),
                        PointerEventKind::Down => Some("presses"),
                        _ => None,
                    };
                    if let Some(verb) = verb.filter(|_| [MENU, STRIP, PALM, CONSOLE, GEM, SCREENSHOT_GEM].contains(&id)) {
                        let hand = ["the left", "the right", "a"][slot_of(event.id.0)];
                        let what = match id {
                            MENU => "the hand menu",
                            CONSOLE => "the console",
                            GEM => "the gem that records",
                            SCREENSHOT_GEM => "the gem that takes a screenshot",
                            _ => "the hand ball",
                        };
                        log::info!("{hand} pointer {verb} {what} at {:.0}, {:.0} dp", event.position.x, event.position.y);
                    }
                    #[cfg(all(feature = "scripted-hand", target_os = "android"))]
                    if id == MENU {
                        crate::scripted::note_menu_point(event.kind, event.position);
                    }
                }
            })
            .await
    })
}

#[cfg(test)]
#[path = "tests/hover.rs"]
mod tests;
