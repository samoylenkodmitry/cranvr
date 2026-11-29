use super::*;

const MS: u64 = 1_000_000;

fn input(left: HandInput, right: HandInput) -> Input {
    Input { sample_time: 0, hands: [left, right] }
}

fn pressed(mask: u32) -> HandInput {
    HandInput { buttons: mask, ..HandInput::default() }
}

#[test]
fn each_input_that_can_click_has_a_pointer_button_of_its_own() {
    // The desktop panel finds the input from the button, so no two inputs may share one
    let inputs = [Control::Trigger, Control::Grip, Control::Primary, Control::Secondary, Control::StickClick];
    let buttons: Vec<_> = inputs.iter().map(|control| button_of(*control).unwrap()).collect();
    for (i, a) in buttons.iter().enumerate() {
        for b in &buttons[i + 1..] {
            assert_ne!(a, b);
        }
    }
    for control in inputs {
        assert_eq!(control_of(button_of(control).unwrap()), control);
    }
    // The trigger clicks the headset's own panels, so it keeps the primary button
    assert_eq!(button_of(Control::Trigger), Some(PointerButton::Primary));
    assert!([Control::Menu, Control::StickVertical, Control::StickHorizontal].iter().all(|control| button_of(*control).is_none()));
}

#[test]
fn cranpose_presses_a_button_only_for_an_input_that_a_hand_maps_to_a_mouse_button() {
    let mut controls = Controls::default();
    let mapping = pointer_mapping(&controls);
    // The standard mapping: the trigger, A and X, the press of the stick and the grip (display
    // panel's pointer menu) reach display panels. B, Y and Menu do other things, so they reach no
    // panel as a click.
    assert_eq!(mapping.button(ControllerInput::Trigger), Some(PointerButton::Primary));
    assert_eq!(mapping.button(ControllerInput::Primary), Some(PointerButton::Secondary));
    assert_eq!(mapping.button(ControllerInput::ThumbstickClick), Some(PointerButton::Middle));
    assert_eq!(mapping.button(ControllerInput::Squeeze), Some(PointerButton::Back));
    for input in [ControllerInput::Secondary, ControllerInput::Menu] {
        assert_eq!(mapping.button(input), None, "{input:?}");
    }
    assert_eq!(mapping.scroll_speed(), 800.0);
    // Clearing both grips drops Squeeze from the pointer mapping, and mapping one back restores it.
    controls.set(Hand::Left, Control::Grip, Action::Nothing);
    controls.set(Hand::Right, Control::Grip, Action::Nothing);
    assert_eq!(pointer_mapping(&controls).button(ControllerInput::Squeeze), None);
    controls.set(Hand::Left, Control::Grip, Action::RightClick);
    assert_eq!(pointer_mapping(&controls).button(ControllerInput::Squeeze), button_of(Control::Grip));
    // The trigger keeps the primary button, whatever it does
    controls.set(Hand::Left, Control::Trigger, Action::Nothing);
    controls.set(Hand::Right, Control::Trigger, Action::Panels);
    assert_eq!(pointer_mapping(&controls).button(ControllerInput::Trigger), Some(PointerButton::Primary));
    // A and X that do something else press nothing
    controls.set(Hand::Left, Control::Primary, Action::Recenter);
    controls.set(Hand::Right, Control::Primary, Action::Nothing);
    assert_eq!(pointer_mapping(&controls).button(ControllerInput::Primary), None);
    // Cranpose scrolls its own panels while any axis of any hand scrolls
    for hand in Hand::BOTH {
        for axis in [Control::StickVertical, Control::StickHorizontal] {
            controls.set(hand, axis, Action::Nothing);
        }
    }
    assert_eq!(pointer_mapping(&controls).scroll_speed(), 0.0);
    controls.set(Hand::Left, Control::StickHorizontal, Action::Scroll);
    assert_eq!(pointer_mapping(&controls).scroll_speed(), 800.0);
}

#[test]
fn without_a_stream_a_press_fires_the_headset_action_once() {
    let controls = Controls::default();
    let mut runner = Runner::default();
    // The left Y button shows or hides the panels in the standard mapping
    let none = |runner: &mut Runner, at: u64| runner.update(&controls, &input(HandInput::default(), HandInput::default()), at * MS, false);
    assert!(none(&mut runner, 0).is_empty());
    let fires = runner.update(&controls, &input(pressed(bit::SECONDARY), HandInput::default()), MS, false);
    assert_eq!(fires, vec![Fire { hand: Hand::Left, action: Action::Panels }]);
    // The same press, held on, fires nothing more
    let held = runner.update(&controls, &input(pressed(bit::SECONDARY), HandInput::default()), 500 * MS, false);
    assert!(held.is_empty());
    // A new press fires again
    none(&mut runner, 600);
    let again = runner.update(&controls, &input(pressed(bit::SECONDARY), HandInput::default()), 700 * MS, false);
    assert_eq!(again.len(), 1);
}

#[test]
fn while_the_link_streams_only_a_hold_fires_and_a_short_press_stays_with_the_game() {
    let controls = Controls::default();
    let mut runner = Runner::default();
    let menu = input(pressed(bit::MENU), HandInput::default());
    let released = input(HandInput::default(), HandInput::default());
    // A short press fires nothing
    assert!(runner.update(&controls, &menu, 1_000 * MS, true).is_empty());
    assert!(runner.update(&controls, &menu, 1_000 * MS + HOLD_NS - 1, true).is_empty());
    assert!(runner.update(&controls, &released, 1_000 * MS + HOLD_NS + MS, true).is_empty());
    // A hold fires once: the left menu button opens the hand menu
    assert!(runner.update(&controls, &menu, 2_000 * MS, true).is_empty());
    assert_eq!(runner.update(&controls, &menu, 2_000 * MS + HOLD_NS, true), vec![Fire { hand: Hand::Left, action: Action::Menu }]);
    assert!(runner.update(&controls, &menu, 2_000 * MS + 2 * HOLD_NS, true).is_empty(), "one action for one hold");
    // The next hold fires again
    assert!(runner.update(&controls, &released, 3_000 * MS, true).is_empty());
    assert!(runner.update(&controls, &menu, 4_000 * MS, true).is_empty());
    assert_eq!(runner.update(&controls, &menu, 4_000 * MS + HOLD_NS, true).len(), 1);
}

#[test]
fn a_hold_of_b_on_the_right_controller_alone_opens_the_menu() {
    let controls = Controls::default();
    let mut runner = Runner::default();
    let b = input(HandInput::default(), pressed(bit::SECONDARY));
    assert!(runner.update(&controls, &b, 0, true).is_empty());
    assert_eq!(runner.update(&controls, &b, HOLD_NS, true), vec![Fire { hand: Hand::Right, action: Action::Menu }]);
    // Without a stream a press opens it
    let mut runner = Runner::default();
    assert_eq!(runner.update(&controls, &b, 0, false), vec![Fire { hand: Hand::Right, action: Action::Menu }]);
}

#[test]
fn the_right_controller_has_no_menu_button_to_map() {
    let mut controls = Controls::default();
    controls.hand_mut(Hand::Right).menu = Action::Console;
    let mut runner = Runner::default();
    // A runtime that reports a menu press on the right controller changes nothing
    let fires = runner.update(&controls, &input(HandInput::default(), pressed(bit::MENU)), 0, false);
    assert!(fires.is_empty());
}


#[test]
fn the_beams_show_only_while_one_of_the_apps_own_panels_shows() {
    // No link: the connect panel shows, so the beams do
    assert!(beams_wanted(true, true, false, false, false));
    assert!(beams_wanted(true, false, false, false, false), "the connect panel shows while no link streams");
    // A stream with the panels shown, and a stream with them hidden and nothing else up
    assert!(beams_wanted(true, true, true, false, false));
    assert!(!beams_wanted(true, false, true, false, false), "a game with every panel hidden has no beam");
    // The console, the desktop panel or both bring the beams back
    assert!(beams_wanted(true, false, true, true, false));
    assert!(beams_wanted(true, false, true, false, true));
    // The hands belong to a game: no panel stands, and only the console or the desktop can show
    assert!(!beams_wanted(false, true, false, false, false));
    assert!(beams_wanted(false, true, false, true, false));
}
