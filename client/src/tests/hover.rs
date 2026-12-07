use super::*;
use cranpose_xr::HandleState;
use std::sync::Mutex;

/// Both tests mutate the process-global hover atomics and must not interleave under parallel runs.
static TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn each_hand_has_its_own_hover_and_an_unnamed_pointer_counts_for_both() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear();
    assert_eq!(hands(), [false, false]);
    // The right hand's pointer is over the menu
    set(MENU, 2, true);
    assert_eq!(hands(), [false, true]);
    // The left hand's pointer is over a display
    set(DISPLAY + 2, 1, true);
    assert_eq!(hands(), [true, true]);
    set(MENU, 2, false);
    assert_eq!(hands(), [true, false]);
    set(DISPLAY + 2, 1, false);
    assert_eq!(hands(), [false, false]);
    // The window's mouse names no hand: both hands count as hovering while it is over a panel
    set(STRIP, 0, true);
    assert_eq!(hands(), [true, true]);
    clear_panel(STRIP);
    assert_eq!(hands(), [false, false]);
    set(STATS, 2, true);
    clear();
    assert_eq!(hands(), [false, false]);
    // The menu and its ball do not count as other panels
    set(MENU, 1, true);
    assert!(on_menu() && hands_off_menu() == [false, false] && hands() == [true, false]);
    set(CONNECTION, 2, true);
    assert_eq!(hands_off_menu(), [false, true]);
    clear();
    // Passive floating cutout screenshots stay trackable via is_panel_hovered without holding back hands
    set(CUTOUT_PIECE + 3, 1, true);
    assert!(is_panel_hovered(CUTOUT_PIECE + 3));
    assert_eq!(hands(), [false, false]);
    assert_eq!(hands_off_menu(), [false, false]);
    // Their interactive X close button still holds back the pointing hand
    set(CUTOUT_CLOSE + 3, 1, true);
    assert_eq!(hands(), [true, false]);
    assert_eq!(hands_off_menu(), [true, false]);
    clear();
    assert!(!on_menu());
    assert_eq!(idle_for(5000), None);
    mark(1000);
    assert_eq!(idle_for(5000), Some(std::time::Duration::from_secs(4)));
}

#[test]
fn each_hand_handle_state_round_trips_and_clears_independently() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear();
    assert_eq!(handles(), [None, None]);
    assert_eq!(handle_active(), [false, false]);

    set_handles([Some(HandleState::Hovered), Some(HandleState::Pressed)]);
    assert_eq!(handles(), [Some(HandleState::Hovered), Some(HandleState::Pressed)]);
    assert_eq!(handle_active(), [true, true]);
    assert_eq!(hands(), [false, false]);

    set_handles([Some(HandleState::Carrying), None]);
    assert_eq!(handles(), [Some(HandleState::Carrying), None]);
    assert_eq!(handle_active(), [true, false]);

    set_handles([None, Some(HandleState::Resizing)]);
    assert_eq!(handles(), [None, Some(HandleState::Resizing)]);
    assert_eq!(handle_active(), [false, true]);

    clear();
    assert_eq!(handles(), [None, None]);
    assert_eq!(handle_active(), [false, false]);
}

#[test]
fn an_event_says_that_the_pointer_is_over_the_panel_until_it_exits() {
    assert_eq!(hover_of(PointerEventKind::Enter), Some(true));
    assert_eq!(hover_of(PointerEventKind::Move), Some(true));
    assert_eq!(hover_of(PointerEventKind::Down), Some(true));
    assert_eq!(hover_of(PointerEventKind::Exit), Some(false));
    assert_eq!(hover_of(PointerEventKind::Scroll), None);
}
