use super::*;
use cranpose_testing::robot::{RobotTestRule, TestRenderer};
use cranvr_proto::message::{KeyCode, KeyModifiers};
use std::cell::RefCell;

#[test]
fn keyboard_panel_renders_keys_switches_scripts_and_emits_shortcuts_on_clicks() {
    let outputs: Rc<RefCell<Vec<KeyOutput>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&outputs);
    let mut robot = RobotTestRule::new(KEYBOARD_SIZE[0] as u32, KEYBOARD_SIZE[1] as u32, TestRenderer::default(), move || {
        let sink = Rc::clone(&sink);
        let key_sink = remember(move || KeySink(Rc::new(move |out| sink.borrow_mut().push(out)))).with(Clone::clone);
        KeyboardBody(Modifier::empty().fill_max_size(), key_sink);
    });

    // English layout keys exist with non-zero hit targets.
    for key in ["Esc", "Tab", "q", "⇧", "RU", "?123", "⌘", "Space", "⌫", "⏎", "Hide", "←", "↑", "↓", "→"] {
        let mut finder = robot.find_by_text(key);
        let bounds = finder.bounds().unwrap_or_else(|| panic!("missing key {key:?}"));
        assert!(bounds.width > 10.0 && bounds.height > 10.0, "tiny key {key:?}: {bounds:?}");
    }

    assert!(robot.find_by_text("q").click());
    // Switch to Russian, type Cyrillic, then use Cmd-L shortcut (caps flip to Latin while Cmd is active).
    assert!(robot.find_by_text("RU").click());
    assert!(robot.find_by_text("п").click());
    assert!(robot.find_by_text("⌘").click());
    assert!(robot.find_by_text("L").click());
    // Switch to symbols/accents, type an accented character, then press Backspace, Return and Hide.
    assert!(robot.find_by_text("?123").click());
    assert!(robot.find_by_text("é").click());
    assert!(robot.find_by_text("⌫").click());
    assert!(robot.find_by_text("⏎").click());
    assert!(robot.find_by_text("Hide").click());

    assert_eq!(
        *outputs.borrow(),
        vec![
            KeyOutput::Text("q".into()),
            KeyOutput::Text("п".into()),
            KeyOutput::Key { code: KeyCode::L, modifiers: KeyModifiers { command: true, ..Default::default() } },
            KeyOutput::Text("é".into()),
            KeyOutput::Key { code: KeyCode::Backspace, modifiers: KeyModifiers::default() },
            KeyOutput::Key { code: KeyCode::Return, modifiers: KeyModifiers::default() },
            KeyOutput::Hide,
        ]
    );
}

#[test]
fn keyboard_panel_default_pose_sits_below_eye_level_and_tilts_up_toward_viewer() {
    let pose = default_pose();
    assert!(pose.position[1] < 0.0, "expected keyboard below eye level: {:?}", pose.position);
    let normal = pose.rotate([0.0, 0.0, 1.0]);
    assert!(normal[1] > 0.4 && normal[2] > 0.8, "expected front face tilted up toward viewer: {normal:?}");
}
