use super::*;
use crate::{
    hub::LinkState,
    keyboard_panel::{key_center, KEYBOARD_SIZE},
    mac_keyboard::{find_special, plan_typing, KeyboardState},
    ui::{HeadsetAddressEntry, ADDRESS_KEYBOARD_TOP, CONNECT_GAP, CONNECT_PADDING, CONNECT_SIZE, PANEL_COLOR},
};
use cranpose_testing::robot::{RobotTestRule, TestRenderer};
use cranvr_common::menu::{Button, Buttons, Choice, Field, Item, Opt, Page, Style, Toggle};
use cranvr_proto::message::KeyCode;
use std::cell::RefCell;

/// The console draws a page that the Mac's app made up, with no code of its own for its items:
/// a headless shell composes the rows and the test reads the words on the screen.
#[test]
fn a_made_up_item_shows_in_the_console_with_no_code_of_its_own() {
    let page = Page {
        id: "new".into(),
        title: "New".into(),
        items: vec![
            Item::Choice(Choice { id: "new.choice".into(), label: "A new one".into(), options: vec![Opt::new("a", "First"), Opt::new("b", "Second")], value: "a".into(), ..Default::default() }),
            Item::Toggle(Toggle { id: "new.toggle".into(), label: "A new switch".into(), on: true, ..Default::default() }),
            Item::Field(Field { id: "new.field".into(), label: "A new field".into(), value: "value".into(), ..Default::default() }),
            Item::Buttons(Buttons { title: "A new action".into(), buttons: vec![Button::run("Do it", "new.action").styled(Style::Danger)], ..Default::default() }),
        ],
        ..Default::default()
    };
    let rows = page_model::page_rows(&page, None, crate::console::Interface::Flat);
    let mut robot = RobotTestRule::new(700, 1200, TestRenderer::default(), move || {
        let page = rememberMutableStateOf(Shown::default);
        let pending = rememberMutableStateOf(|| None::<Pending>);
        for row in rows.clone() {
            RowView(row, page, pending, None);
        }
    });
    let texts = robot.get_all_text();
    for words in ["A new one", "First", "Second", "A new switch", "On", "Off", "A new field", "value", "Edit", "A new action", "Do it"] {
        assert!(texts.iter().any(|text| text == words), "{words:?} in {texts:?}");
    }
}

#[test]
fn console_field_editor_types_windows_path_with_backslash_and_space_at_scripted_key_points() {
    let saved: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let cancels: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
    let saved_cb = Rc::clone(&saved);
    let cancels_cb = Rc::clone(&cancels);
    let mut robot = RobotTestRule::new(
        edit_layout::WIDTH as u32,
        edit_layout::HEIGHT as u32,
        TestRenderer::default(),
        move || {
            let saved_cb = Rc::clone(&saved_cb);
            let cancels_cb = Rc::clone(&cancels_cb);
            let callbacks = remember(move || EditCallbacks {
                save: Rc::new(move |value| saved_cb.borrow_mut().push(value)),
                cancel: Rc::new(move || *cancels_cb.borrow_mut() += 1),
            })
            .with(Clone::clone);
            FieldEditorBody(
                ("game.args".into(), Some(r"C:\Games\Test\game.exe".into())),
                "Arguments".into(),
                "old-arg".into(),
                Modifier::empty(),
                callbacks,
            );
        },
    );

    // Clear the pre-existing value using the exact scripted Clear button center
    let [cx, cy] = edit_clear_point();
    robot.click_at(cx, cy);
    assert!(robot.find_by_text("|").bounds().is_some(), "expected cleared buffer preview");

    // Type a Windows path with both a backslash and a space using exact edit_key_point centers
    let target = r"C:\Games\My Mod";
    let steps = plan_typing(target).expect("plan for Windows path");
    let mut keyboard = KeyboardState::default();
    for (row, col) in steps {
        let [kx, ky] = edit_key_point(keyboard.rows(), row, col).expect("key point");
        robot.click_at(kx, ky);
        let spec = keyboard.rows()[row][col];
        keyboard.press(spec);
    }
    assert!(
        robot.find_by_text(&format!("{target}|")).bounds().is_some(),
        "preview did not show typed path: {:?}",
        robot.get_all_text()
    );

    // Press Return on the keyboard to save
    let (ret_r, ret_c) = find_special(keyboard.rows(), KeyCode::Return).expect("Return key");
    let [rx, ry] = edit_key_point(keyboard.rows(), ret_r, ret_c).expect("Return point");
    robot.click_at(rx, ry);
    assert_eq!(*saved.borrow(), vec![target.to_string()]);
    assert_eq!(*cancels.borrow(), 0);

    // Pressing Hide or Escape cancels
    let (esc_r, esc_c) = find_special(keyboard.rows(), KeyCode::Escape).expect("Escape key");
    let [ex, ey] = edit_key_point(keyboard.rows(), esc_r, esc_c).expect("Escape point");
    robot.click_at(ex, ey);
    assert_eq!(*cancels.borrow(), 1);
}

#[test]
fn connect_panel_address_entry_uses_shared_keyboard_at_expected_coordinates() {
    let address_holder: Rc<RefCell<Option<TextFieldState>>> = Rc::new(RefCell::new(None));
    let typing_holder: Rc<RefCell<Option<MutableState<bool>>>> = Rc::new(RefCell::new(None));
    let addr_out = Rc::clone(&address_holder);
    let typing_out = Rc::clone(&typing_holder);
    let mut robot = RobotTestRule::new(
        CONNECT_SIZE[0] as u32,
        CONNECT_SIZE[1] as u32,
        TestRenderer::default(),
        move || {
            let address = remember(|| TextFieldState::new("")).with(|s| *s);
            let typing = rememberMutableStateOf(|| true);
            *addr_out.borrow_mut() = Some(address);
            *typing_out.borrow_mut() = Some(typing);
            Column(
                Modifier::empty().fill_max_size().background(PANEL_COLOR).padding(CONNECT_PADDING),
                ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(CONNECT_GAP)),
                move || {
                    Text("cranvr", Modifier::empty().height(52.0), bold(44.0));
                    HeadsetAddressEntry(address, LinkState::Idle, typing);
                },
            );
        },
    );

    let target = "127.0.0.1:9950";
    let steps = plan_typing(target).expect("plan for address");
    let mut keyboard = KeyboardState::default();
    for (row, col) in steps {
        let [kx, ky] = key_center(keyboard.rows(), row, col, KEYBOARD_SIZE).expect("key center");
        robot.click_at(CONNECT_PADDING + kx, ADDRESS_KEYBOARD_TOP + ky);
        let spec = keyboard.rows()[row][col];
        keyboard.press(spec);
    }
    let address = address_holder.borrow().unwrap();
    assert_eq!(address.text(), target);

    // Pressing Hide closes address entry
    assert!(robot.find_by_text("Hide").click());
    assert!(!typing_holder.borrow().unwrap().get_non_reactive());
}
