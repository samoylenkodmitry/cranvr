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

fn fake_game_menu(initial_dll: &str) -> crate::console::Menu {
    let prog = r"C:\Games\Fake\fake.exe";
    let page_id = format!("game:{prog}");
    let main = Page {
        id: "main".into(),
        title: "Games".into(),
        short: "Games".into(),
        listed: false,
        items: vec![Item::Buttons(Buttons {
            title: "Fake".into(),
            buttons: vec![Button::open("Options", &page_id)],
            ..Default::default()
        })],
    };
    let game = Page {
        id: page_id,
        title: "Fake".into(),
        short: "Fake".into(),
        listed: false,
        items: vec![
            Item::Choice(Choice {
                id: "game.runtime".into(),
                subject: Some(prog.into()),
                label: "VR runtime".into(),
                options: vec![Opt::new("auto", "Auto"), Opt::new("steamvr", "SteamVR")],
                value: "auto".into(),
                ..Default::default()
            }),
            Item::Toggle(Toggle {
                id: "game.legacy_opengl".into(),
                subject: Some(prog.into()),
                label: "Legacy OpenGL (2.1)".into(),
                on: false,
                ..Default::default()
            }),
            Item::Field(Field {
                id: "game.dll_overrides".into(),
                subject: Some(prog.into()),
                label: "Wine DLL overrides".into(),
                value: initial_dll.into(),
                ..Default::default()
            }),
            Item::Field(Field {
                id: "game.steam_app_id".into(),
                subject: Some(prog.into()),
                label: "Steam app ID".into(),
                value: String::new(),
                ..Default::default()
            }),
            Item::Field(Field {
                id: "game.env".into(),
                subject: Some(prog.into()),
                label: "Environment".into(),
                value: String::new(),
                ..Default::default()
            }),
            Item::Field(Field {
                id: "game.args".into(),
                subject: Some(prog.into()),
                label: "Arguments".into(),
                value: String::new(),
                ..Default::default()
            }),
        ],
    };
    crate::console::Menu {
        pages: std::sync::Arc::new(vec![main, game]),
        ..Default::default()
    }
}

#[test]
fn fields_walk_plan_edits_all_four_game_fields_in_one_controller_script() {
    let prog = r"C:\Games\Fake\fake.exe";
    let page_id = format!("game:{prog}");
    let mut live_menu = fake_game_menu("");
    let local = Local { link: true, interface: crate::console::Interface::Flat };
    let wanted: Vec<String> = ["game.dll_overrides", "game.steam_app_id", "game.env", "game.args"]
        .into_iter()
        .map(str::to_owned)
        .collect();

    let plan = plan_fields_walk(&live_menu, &page_id, true, &wanted, local).expect("fields walk plan");
    assert!(plan.open_point.is_some());
    assert_eq!(plan.targets.len(), 4);
    assert!(plan.total_ms < 25_000, "4-field walk took {} ms, want < 25000 ms", plan.total_ms);
    // Each empty -> non-empty field adds 10 dp of DETAIL_EXTRA to the game page height.
    for pair in plan.targets.windows(2) {
        assert!((pair[1].page_height - pair[0].page_height - 10.0).abs() < 0.01);
    }

    // Walk every planned tap against the real console and editor composables.
    let mut shown = Shown::Main;
    let mut saved_pairs: Vec<(String, String)> = Vec::new();
    let mut tap_iter = plan.taps.iter().peekable();

    // Step 1: Options on Main opens the game's page.
    let open_tap = tap_iter.next().expect("open tap");
    let main_rows = page_model::console_rows(Some(&live_menu), &shown, local, "", None, Instant::now());
    let main_h = page_model::height(&main_rows);
    assert_eq!(open_tap.surface, FieldWalkSurface::Console { height: main_h });
    {
        let page_holder: Rc<RefCell<Option<MutableState<Shown>>>> = Rc::new(RefCell::new(None));
        let holder = Rc::clone(&page_holder);
        let rows_clone = main_rows.clone();
        let mut robot = RobotTestRule::new(size::WIDTH as u32, main_h.ceil() as u32, TestRenderer::default(), move || {
            let page = rememberMutableStateOf(|| Shown::Main);
            let pending = rememberMutableStateOf(|| None::<Pending>);
            *holder.borrow_mut() = Some(page);
            let rows = rows_clone.clone();
            Column(
                Modifier::empty().fill_max_size().background(PANEL_COLOR).rounded_corners(24.0).padding(size::PADDING),
                ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(size::GAP)),
                move || {
                    for row in rows.clone() {
                        RowView(row, page, pending, None);
                    }
                },
            );
        });
        robot.click_at(open_tap.point[0], open_tap.point[1]);
        shown = page_holder.borrow().unwrap().get_non_reactive();
    }
    assert_eq!(shown, Shown::Host(page_id.clone()));

    // Steps 2..N: each field's Edit tap, typing taps, and Return tap.
    while let Some(edit_tap) = tap_iter.next() {
        let host_rows = page_model::console_rows(Some(&live_menu), &shown, local, "", None, Instant::now());
        let host_h = page_model::height(&host_rows);
        assert_eq!(edit_tap.surface, FieldWalkSurface::Console { height: host_h });
        {
            let page_holder: Rc<RefCell<Option<MutableState<Shown>>>> = Rc::new(RefCell::new(None));
            let holder = Rc::clone(&page_holder);
            let initial_shown = shown.clone();
            let rows_clone = host_rows.clone();
            let mut robot = RobotTestRule::new(size::WIDTH as u32, host_h.ceil() as u32, TestRenderer::default(), move || {
                let page = rememberMutableStateOf(|| initial_shown.clone());
                let pending = rememberMutableStateOf(|| None::<Pending>);
                *holder.borrow_mut() = Some(page);
                let rows = rows_clone.clone();
                Column(
                    Modifier::empty().fill_max_size().background(PANEL_COLOR).rounded_corners(24.0).padding(size::PADDING),
                    ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(size::GAP)),
                    move || {
                        for row in rows.clone() {
                            RowView(row, page, pending, None);
                        }
                    },
                );
            });
            robot.click_at(edit_tap.point[0], edit_tap.point[1]);
            shown = page_holder.borrow().unwrap().get_non_reactive();
        }
        let Shown::Edit(edit) = shown else {
            panic!("expected Edit screen after tapping {:?}, got {shown:?}", edit_tap.point);
        };

        let saved: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let saved_cb = Rc::clone(&saved);
        let edit_clone = edit.clone();
        let mut robot = RobotTestRule::new(
            edit_layout::WIDTH as u32,
            edit_layout::HEIGHT as u32,
            TestRenderer::default(),
            move || {
                let saved_cb = Rc::clone(&saved_cb);
                let callbacks = remember(move || EditCallbacks {
                    save: Rc::new(move |value| *saved_cb.borrow_mut() = Some(value)),
                    cancel: Rc::new(|| {}),
                })
                .with(Clone::clone);
                FieldEditorBody(
                    (edit_clone.id.clone(), edit_clone.subject.clone()),
                    edit_clone.label.clone(),
                    edit_clone.value.clone(),
                    Modifier::empty(),
                    callbacks,
                );
            },
        );
        while let Some(tap) = tap_iter.next_if(|tap| tap.surface == FieldWalkSurface::Edit) {
            robot.click_at(tap.point[0], tap.point[1]);
        }
        let value = saved.borrow().clone().expect("Return tap should save field");
        set_simulated_field(&mut live_menu, &page_id, &edit.id, edit.subject.as_deref(), &value);
        saved_pairs.push((edit.id, value));
        shown = Shown::Host(page_id.clone());
    }

    assert_eq!(
        saved_pairs,
        vec![
            ("game.dll_overrides".into(), "d3d9=n".into()),
            ("game.steam_app_id".into(), "620".into()),
            ("game.env".into(), "a=1".into()),
            ("game.args".into(), r"C:\My Mod".into()),
        ]
    );

    // Pre-filled field inserts a Clear tap so old text is replaced rather than appended.
    let prefilled = fake_game_menu("old=b");
    let single = plan_fields_walk(&prefilled, &page_id, false, &["game.dll_overrides".into()], local).expect("prefilled plan");
    assert!(
        single.taps.iter().any(|tap| tap.surface == FieldWalkSurface::Edit && tap.point == edit_clear_point()),
        "expected Clear tap for non-empty field"
    );
}
