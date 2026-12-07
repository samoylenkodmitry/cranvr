use super::*;
use crate::{
    console::{Interface, Room, Theme},
    cutout_panel::CutoutOverlay,
    hub::{LinkState, Snapshot},
    ui::{ConnectPanel, StatsPanel, CONNECT_SIZE},
    window_panel::DisplayPointerMenu,
};
use cranpose_testing::robot::{RobotTestRule, TestRenderer};
use cranpose_xr::Pose;
use std::{cell::RefCell, rc::Rc};

fn style_3d(room: Room) -> PanelStyle {
    PanelStyle { interface: Interface::ThreeD, theme: Theme::Cyan, room }
}

#[test]
fn connect_panel_hologram_switches_to_flat_address_keyboard_and_back() {
    let typing_holder: Rc<RefCell<Option<MutableState<bool>>>> = Rc::new(RefCell::new(None));
    let typing_out = Rc::clone(&typing_holder);
    let mut robot = RobotTestRule::new(
        CONNECT_SIZE[0] as u32,
        CONNECT_SIZE[1] as u32,
        TestRenderer::default(),
        move || {
            let snapshot = rememberMutableStateOf(Snapshot::idle);
            let address = remember(|| TextFieldState::new("")).with(|s| *s);
            let typing = rememberMutableStateOf(|| false);
            *typing_out.borrow_mut() = Some(typing);
            ConnectPanel(snapshot, address, typing, style_3d(Room::Scene));
        },
    );

    let texts = robot.get_all_text();
    assert!(texts.iter().any(|t| t == "cranvr"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "Enter an address"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "Auto-connect: On" || t == "Auto-connect: Off"), "{texts:?}");

    assert!(robot.find_by_text("Enter an address").click());
    assert!(typing_holder.borrow().unwrap().get_non_reactive());
    let typing_texts = robot.get_all_text();
    assert!(typing_texts.iter().any(|t| t == "Address of the Mac"), "{typing_texts:?}");
    assert!(typing_texts.iter().any(|t| t == "Show the Macs"), "{typing_texts:?}");

    assert!(robot.find_by_text("Show the Macs").click());
    assert!(!typing_holder.borrow().unwrap().get_non_reactive());
    let back_texts = robot.get_all_text();
    assert!(back_texts.iter().any(|t| t == "Enter an address"), "{back_texts:?}");
}

#[test]
fn connect_panel_hologram_shows_pairing_code_while_waiting() {
    let mut robot = RobotTestRule::new(
        CONNECT_SIZE[0] as u32,
        CONNECT_SIZE[1] as u32,
        TestRenderer::default(),
        move || {
            let snapshot = rememberMutableStateOf(|| Snapshot {
                state: LinkState::Waiting { code: "654321".into(), host: "Mac".into() },
                ..Snapshot::idle()
            });
            let address = remember(|| TextFieldState::new("")).with(|s| *s);
            let typing = rememberMutableStateOf(|| false);
            ConnectPanel(snapshot, address, typing, style_3d(Room::Passthrough));
        },
    );

    let texts = robot.get_all_text();
    assert!(texts.iter().any(|t| t == "Allow it on the Mac"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "654321"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "Cancel"), "{texts:?}");
}

#[test]
fn stats_panel_hologram_renders_stream_lines_in_scene_and_passthrough() {
    for room in [Room::Scene, Room::Passthrough] {
        let mut robot = RobotTestRule::new(700, 840, TestRenderer::default(), move || {
            let snapshot = rememberMutableStateOf(Snapshot::idle);
            StatsPanel(snapshot, style_3d(room));
        });
        let texts = robot.get_all_text();
        assert!(texts.iter().any(|t| t == "Stream"), "{room:?}: {texts:?}");
        assert!(texts.iter().any(|t| t == "Link"), "{room:?}: {texts:?}");
        assert!(texts.iter().any(|t| t == "Not connected"), "{room:?}: {texts:?}");
    }
}

#[test]
fn display_pointer_menu_hologram_closes_on_click() {
    let menu_holder = Rc::new(RefCell::new(None::<MutableState<Option<[f32; 2]>>>));
    let menu_out = Rc::clone(&menu_holder);
    let mut robot = RobotTestRule::new(400, 320, TestRenderer::default(), move || {
        let menu_at = rememberMutableStateOf(|| Some([0.5_f32, 0.5_f32]));
        *menu_out.borrow_mut() = Some(menu_at);
        DisplayPointerMenu(1, Pose::IDENTITY, [1.6, 0.9], None, menu_at, style_3d(Room::Scene));
    });

    let texts = robot.get_all_text();
    assert!(texts.iter().any(|t| t == "Cut out"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "Close"), "{texts:?}");

    assert!(robot.find_by_text("Close").click());
    assert_eq!(menu_holder.borrow().unwrap().get_non_reactive(), None);
}

#[test]
fn cutout_overlay_hologram_toolbar_switches_modes_and_composes_nothing_when_inactive() {
    let mut inactive = RobotTestRule::new(500, 200, TestRenderer::default(), move || {
        CutoutOverlay(1, Pose::IDENTITY, [1.6, 0.9], None, false, style_3d(Room::Scene));
    });
    assert!(inactive.get_all_text().is_empty());

    let mut robot = RobotTestRule::new(500, 200, TestRenderer::default(), move || {
        CutoutOverlay(1, Pose::IDENTITY, [1.6, 0.9], None, true, style_3d(Room::Scene));
    });
    let before = robot.get_all_text();
    assert!(before.iter().any(|t| t.contains("draw any shape")), "{before:?}");
    assert!(before.iter().any(|t| t == "Freehand"), "{before:?}");
    assert!(before.iter().any(|t| t == "Rectangle"), "{before:?}");
    assert!(before.iter().any(|t| t == "Cancel"), "{before:?}");

    assert!(robot.find_by_text("Rectangle").click());
    let after = robot.get_all_text();
    assert!(after.iter().any(|t| t.contains("drag a rectangle")), "{after:?}");
}
