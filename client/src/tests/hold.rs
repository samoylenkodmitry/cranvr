use super::*;

fn frame(ms: u64, hover: [bool; 2], trigger: [f32; 2]) -> HoldFrame {
    HoldFrame {
        time: Duration::from_millis(ms),
        hover,
        handle: [None, None],
        trigger,
        menu_workers: [false; 2],
    }
}

const NONE: [bool; 2] = [false, false];
const LEFT: [bool; 2] = [true, false];
const RIGHT: [bool; 2] = [false, true];
const BOTH: [bool; 2] = [true, true];

#[test]
fn a_ray_on_no_panel_holds_nothing() {
    let mut hold = PanelHold::default();
    for ms in 0..20 {
        assert_eq!(hold.update(&frame(ms * 10, NONE, [0.0, 0.0])), NONE);
    }
    // A press in the game, away from every panel, stays the game's
    assert_eq!(hold.update(&frame(300, NONE, [0.0, 1.0])), NONE);
}

#[test]
fn the_hand_whose_pointer_is_on_a_panel_is_held_and_the_other_is_not() {
    let mut hold = PanelHold::default();
    assert_eq!(hold.update(&frame(0, RIGHT, [0.0, 0.0])), RIGHT);
    // The left hand pulls its trigger in the game, away from every panel: the game's pull
    assert_eq!(hold.update(&frame(20, RIGHT, [1.0, 0.0])), RIGHT);
    assert_eq!(hold.update(&frame(40, LEFT, [1.0, 0.0])), BOTH, "the right hand's hover lingers for the release delay");
    assert_eq!(hold.update(&frame(300, NONE, [1.0, 0.0])), NONE);
    // Each hand has its own hover: the left hand's pointer is on a panel and the right hand's is not
    assert_eq!(hold.update(&frame(310, LEFT, [0.0, 0.0])), LEFT);
}

#[test]
fn a_hold_ends_after_the_release_delay() {
    let mut hold = PanelHold::default();
    assert_eq!(hold.update(&frame(0, RIGHT, [0.0, 0.0])), RIGHT);
    assert_eq!(hold.update(&frame(100, NONE, [0.0, 0.0])), RIGHT);
    assert_eq!(hold.update(&frame(151, NONE, [0.0, 0.0])), NONE);
}

#[test]
fn a_press_that_began_on_a_panel_holds_until_the_trigger_lets_go_also_off_the_panel() {
    let mut hold = PanelHold::default();
    assert_eq!(hold.update(&frame(0, RIGHT, [0.0, 0.0])), RIGHT);
    assert_eq!(hold.update(&frame(50, RIGHT, [0.0, 0.8])), RIGHT);
    // The ray drags off the panel and stays away for a second with the trigger down
    assert_eq!(hold.update(&frame(300, NONE, [0.0, 0.9])), RIGHT);
    assert_eq!(hold.update(&frame(1300, NONE, [0.0, 0.9])), RIGHT);
    // The trigger lets go: the hold ends with the press. What the trigger still shows while it
    // falls stays away from the game by the host's latch (`hand_mask.rs`).
    assert_eq!(hold.update(&frame(1310, NONE, [0.0, 0.2])), NONE);
}

#[test]
fn a_trigger_that_was_down_before_the_ray_reached_a_panel_is_the_games() {
    let mut hold = PanelHold::default();
    assert_eq!(hold.update(&frame(0, NONE, [0.0, 1.0])), NONE);
    // The ray comes onto a panel with the trigger still down: Cranpose does not press, and the
    // hover holds the hand only for as long as the ray is there
    assert_eq!(hold.update(&frame(500, RIGHT, [0.0, 1.0])), RIGHT);
    assert_eq!(hold.update(&frame(900, NONE, [0.0, 1.0])), NONE);
}

#[test]
fn each_hand_presses_its_own_panel() {
    let mut hold = PanelHold::default();
    // Both pointers are over panels and both triggers go down in turn
    assert_eq!(hold.update(&frame(0, BOTH, [0.0, 0.0])), BOTH);
    assert_eq!(hold.update(&frame(50, BOTH, [1.0, 0.0])), BOTH);
    // The right ray leaves its panel and the left press goes on
    assert_eq!(hold.update(&frame(1000, LEFT, [1.0, 0.0])), LEFT);
    assert_eq!(hold.update(&frame(1200, NONE, [0.0, 0.0])), NONE);
}

#[test]
fn handle_press_holds_only_that_hand_from_the_press_through_carry_and_resize() {
    for (hand_idx, expected) in [(0usize, LEFT), (1usize, RIGHT)] {
        let mut hold = PanelHold::default();
        let with_handle = |ms: u64, state: Option<HandleState>, trigger: [f32; 2]| {
            let mut handle = [None, None];
            handle[hand_idx] = state;
            HoldFrame {
                time: Duration::from_millis(ms),
                hover: NONE,
                handle,
                trigger,
                menu_workers: NONE,
            }
        };

        // Hovering a handle holds only that hand, even while the other hand pulls its trigger in the game
        let other_trigger = if hand_idx == 0 { [0.0, 0.9] } else { [0.9, 0.0] };
        assert_eq!(hold.update(&with_handle(0, Some(HandleState::Hovered), other_trigger)), expected);

        // Short press under the 24 mm drag slop: Pressed holds that hand immediately, leaving the other free
        assert_eq!(hold.update(&with_handle(20, Some(HandleState::Pressed), [0.9, 0.9])), expected);
        assert_eq!(hold.update(&with_handle(100, Some(HandleState::Pressed), [0.9, 0.9])), expected);

        // Releasing before drag slop returns to Hovered, then frees after RELEASE_DELAY
        let after_release = if hand_idx == 0 { [0.0, 0.9] } else { [0.9, 0.0] };
        assert_eq!(hold.update(&with_handle(120, Some(HandleState::Hovered), after_release)), expected);
        assert_eq!(hold.update(&with_handle(300, None, after_release)), NONE);

        // Carry and resize states keep holding only that hand while the other hand fires freely in the game
        assert_eq!(hold.update(&with_handle(400, Some(HandleState::Pressed), [0.9, 0.9])), expected);
        assert_eq!(hold.update(&with_handle(500, Some(HandleState::Carrying), [0.9, 0.9])), expected);
        assert_eq!(hold.update(&with_handle(700, Some(HandleState::Resizing), [0.9, 0.9])), expected);
        assert_eq!(hold.update(&with_handle(750, None, after_release)), expected, "release delay covers handle drop");
        assert_eq!(hold.update(&with_handle(910, None, after_release)), NONE);
    }
}

#[test]
fn open_hand_menu_holds_working_hands_immediately_and_until_closed() {
    // Menu on the left hand: right hand works it and is held even before aiming at the menu
    let mut hold = PanelHold::default();
    let mut f = frame(0, NONE, [0.9, 0.9]);
    f.menu_workers = RIGHT;
    assert_eq!(hold.update(&f), RIGHT, "right hand held immediately on open; left hand stays free");
    f.time = Duration::from_secs(5);
    assert_eq!(hold.update(&f), RIGHT, "right hand stays held while menu remains open");
    // Closing the menu releases the right hand immediately when nothing was hovered
    f.menu_workers = NONE;
    f.time = Duration::from_secs(5) + Duration::from_millis(20);
    assert_eq!(hold.update(&f), NONE);

    // Menu on the right hand: left hand works it; right hand stays free
    let mut hold = PanelHold::default();
    let mut f = frame(0, NONE, [0.0, 0.9]);
    f.menu_workers = LEFT;
    assert_eq!(hold.update(&f), LEFT);
    f.time = Duration::from_secs(3);
    assert_eq!(hold.update(&f), LEFT);

    // Menu in front of the user with both controllers: both hands are held until closed
    let mut hold = PanelHold::default();
    let mut f = frame(0, NONE, [0.0, 0.0]);
    f.menu_workers = BOTH;
    assert_eq!(hold.update(&f), BOTH);
    f.menu_workers = NONE;
    f.time = Duration::from_millis(20);
    assert_eq!(hold.update(&f), NONE);
}
