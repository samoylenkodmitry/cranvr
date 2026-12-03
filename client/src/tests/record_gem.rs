use super::{
    blocked, look, screenshot_blocked, screenshot_idle_color, screenshot_look, should_show, GREEN, LINK_LOST, RED,
    SHOT_AMBER_THEME, SHOT_CAPTURING, SHOT_CYAN_THEME,
};
use crate::console::Theme;
use cranpose::prelude::Color;
use cranpose_xr::{GemGlow, HologramColors};
use cranvr_proto::message::{Recording, Screenshot};

const GLASS: Color = HologramColors::CYAN.glass;

// The four looks of the gem: the theme's glass, green under a pointer, red and pulsing while a
// recording runs, dim while no recording can start
#[test]
fn the_gem_says_what_a_press_does_by_its_color() {
    let ready = Recording::default();
    assert_eq!(look(Some(&ready), false, GLASS).color, GLASS);
    assert_eq!(look(Some(&ready), true, GLASS).color, GREEN);
    let running = Recording { running: true, ..Default::default() };
    for hovered in [false, true] {
        let seen = look(Some(&running), hovered, GLASS);
        assert_eq!((seen.color, seen.glow), (RED, GemGlow::Pulse), "red whether pointed at or not");
    }
    let cable = Recording { blocked: Some("Recording needs the headset on the USB cable with USB debugging".into()), ..Default::default() };
    for state in [Some(&cable), None] {
        for hovered in [false, true] {
            let dim = look(state, hovered, GLASS).color;
            assert!(dim.2 < GLASS.2 * 0.5 && dim.0 <= GLASS.0, "dim, pointed at or not: {dim:?}");
        }
    }
}

// A press tells why it cannot start; a running recording always stops
#[test]
fn a_press_while_nothing_can_start_names_the_reason() {
    assert_eq!(blocked(None).as_deref(), Some("Connect to the Mac to record"));
    let cable = Recording { blocked: Some("Recording needs the USB cable".into()), ..Default::default() };
    assert_eq!(blocked(Some(&cable)).as_deref(), Some("Recording needs the USB cable"));
    let running = Recording { running: true, ..Default::default() };
    assert_eq!(blocked(Some(&running)), None);
    assert_eq!(blocked(Some(&Recording::default())), None);
}

// The link ended while a recording ran: the headset records on, so the gem stays red, and a press
// says that the Mac saves the recording once the link is back
#[test]
fn a_recording_whose_link_ended_stays_red_and_a_press_says_why() {
    let lost = Recording { running: true, blocked: Some(LINK_LOST.into()), ..Default::default() };
    let seen = look(Some(&lost), true, GLASS);
    assert_eq!((seen.color, seen.glow), (RED, GemGlow::Pulse));
    assert_eq!(blocked(Some(&lost)).as_deref(), Some(LINK_LOST));
}

#[test]
fn in_a_game_the_gem_shows_only_while_a_recording_runs() {
    assert!(should_show(false, false, None), "outside a game, idle gem shows");
    assert!(should_show(false, true, None), "outside a game, recording gem shows");
    assert!(!should_show(true, false, None), "inside a game with no recording, gem hides");
    assert!(should_show(true, true, None), "inside a game while recording runs, gem shows");
    assert!(!should_show(false, true, Some(false)), "record_gem=false hides the gem");
    assert!(should_show(true, false, Some(true)), "record_gem=true forces the gem on");
}

#[test]
fn screenshot_gem_shows_distinct_resting_hover_capturing_and_blocked_looks() {
    assert_eq!(screenshot_idle_color(Theme::Cyan), SHOT_CYAN_THEME);
    assert_eq!(screenshot_idle_color(Theme::Amber), SHOT_AMBER_THEME);
    let ready = Screenshot::default();
    assert_eq!(screenshot_look(Some(&ready), false, SHOT_CYAN_THEME).color, SHOT_CYAN_THEME);
    assert_eq!(screenshot_look(Some(&ready), true, SHOT_CYAN_THEME).color, GREEN);
    let capturing = Screenshot { capturing: true, ..Default::default() };
    for hovered in [false, true] {
        let seen = screenshot_look(Some(&capturing), hovered, SHOT_CYAN_THEME);
        assert_eq!((seen.color, seen.glow), (SHOT_CAPTURING, GemGlow::Pulse));
    }
    let blocked_state = Screenshot { blocked: Some("Screenshots need the USB cable".into()), ..Default::default() };
    for state in [Some(&blocked_state), None] {
        for hovered in [false, true] {
            let dim = screenshot_look(state, hovered, SHOT_CYAN_THEME).color;
            assert!(dim.0 < SHOT_CYAN_THEME.0 * 0.5, "dim when blocked: {dim:?}");
        }
    }
    assert_eq!(screenshot_blocked(None).as_deref(), Some("Connect to the Mac for screenshots"));
    assert_eq!(screenshot_blocked(Some(&blocked_state)).as_deref(), Some("Screenshots need the USB cable"));
    assert_eq!(screenshot_blocked(Some(&ready)), None);
}

#[test]
fn note_pill_sizes_grow_for_filenames_and_wrap_long_blocked_reasons() {
    let hover = crate::hologram_ui::note_pill_size("Screenshot");
    assert!(hover[0] < 180.0 && hover[1] == 34.0, "{hover:?}");

    let saved = crate::hologram_ui::note_pill_size("Saved: cranvr-headset-2026-12-03-031200.jpg");
    assert!(saved[0] > 380.0 && saved[0] <= 440.0 && saved[1] == 34.0, "{saved:?}");

    let blocked = crate::hologram_ui::note_pill_size("Screenshots need the headset on the USB cable with USB debugging");
    assert!(blocked[0] == 440.0 && blocked[1] >= 56.0, "{blocked:?}");

    let lost = crate::hologram_ui::note_pill_size(LINK_LOST);
    assert!(lost[0] == 440.0 && lost[1] >= 78.0, "{lost:?}");
}
