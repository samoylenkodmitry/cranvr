use super::*;
use crate::{
    displays::{DisplayView, DisplaysView},
    display_wish::Measured,
    menu_model::{rows, MenuInput},
    menu_place::MenuPlace,
    panel_layout::Layout,
};
use cranvr_common::menu::Item;
use cranvr_proto::message::DisplayInfo;

fn input_rows(layout: &Layout, displays: &DisplaysView) -> Vec<MenuRow> {
    let pages = [("stream".to_string(), "Stream".to_string())];
    rows(&MenuInput {
        layout,
        console_open: true,
        displays,
        wishes: Default::default(),
        place: MenuPlace::Hand(cranvr_common::controls::Hand::Left),
        adding: false,
        pages: &pages,
        costs: false,
        recording: None,
        screenshot: None,
        shapes: Default::default(),
        cutouts: &[],
        cutout_notice: None,
        desktop_off: false,
        enabling_desktop: false,
    })
}

fn displays() -> DisplaysView {
    let info = |stream: u8, name: &str, removable: bool| DisplayInfo { stream, name: name.into(), points: [1920, 1080], removable };
    let measured = Measured { size: Some([3840, 2160]), received_fps: 58.0, decoded_fps: 58.0, mbps: 1.2, decode_ms: 2.0 };
    DisplaysView {
        displays: vec![DisplayView { info: info(DESKTOP_STREAM, "Mac display", false), measured, streaming: true }, DisplayView { info: info(DESKTOP_STREAM + 1, "Display 2", true), measured: Measured::default(), streaming: false }],
        windows: Vec::new(),
        can_add: true,
        notice: None,
    }
}

#[test]
fn the_headsets_page_has_its_panels_its_displays_with_their_place_and_its_actions() {
    let layout = Layout::default();
    let displays = displays();
    let page = page(&input_rows(&layout, &displays));
    let rows: Vec<&Buttons> = page.items.iter().filter_map(|item| if let Item::Buttons(row) = item { Some(row) } else { None }).collect();
    let titles: Vec<&str> = rows.iter().map(|row| row.title.as_str()).collect();
    // The pages of the Mac are the Mac's own, so their row stays out
    assert_eq!(titles, ["Console", "Connection", "Stream numbers", "Keyboard", "Mac display", "", "Display 2", "", ""]);
    // A display says where it stands and whether it shows, not its cost, which changes every second
    assert_eq!(rows[4].detail, "In the room. Shown");
    assert!(rows[5].buttons[0].runs("headset.curve", Some("1")));
    assert!(rows[5].buttons[1].runs("headset.size", Some("1")));
    assert_eq!(rows[6].detail, "In the room. Hidden");
    assert!(rows[0].buttons[0].runs("headset.panel", Some("console")));
    assert_eq!(rows[0].buttons[0].label, "Hide", "the console is open");
    assert!(rows[3].buttons[0].runs("headset.panel", Some("keyboard")));
    assert_eq!(rows[3].buttons[0].label, "Show", "the keyboard starts hidden");
    assert!(rows[6].buttons[2].runs("headset.remove", Some("2")));
    assert!(rows[7].buttons[0].runs("headset.add_display", None));
    assert!(rows[8].buttons.iter().any(|button| button.runs("headset.exit", None)));
}

#[test]
fn a_press_of_the_mac_does_what_the_menus_button_does() {
    let layout = Layout::default();
    let displays = displays();
    // Every button of the page reads back as the action of the menu's button that made it
    for row in input_rows(&layout, &displays) {
        for button in row.buttons {
            let Some((id, subject)) = request_of(button.action) else {
                assert!(matches!(button.action, MenuAction::OpenPage(_)));
                continue;
            };
            let request = Request::Run { id: id.into(), subject };
            assert_eq!(remote(&request), Some(Remote::Menu(button.action)), "{request:?}");
        }
    }
    assert_eq!(remote(&Request::run("headset.menu")), Some(Remote::OpenMenu));
    assert_eq!(remote(&Request::run("headset.exit")), Some(Remote::Exit));
    // A display that cannot exist, a panel that is no panel and a change of a setting are no presses
    for wrong in [Request::run("headset.hand").of("9"), Request::run("headset.panel").of("display:0"), Request::run("headset.panel").of("window:abc"), Request::run("headset.drop_window").of("abc"), Request::run("headset.panel").of("sky"), Request::run("headset.format"), Request::set("headset.recenter", "on")] {
        assert_eq!(remote(&wrong), None, "{wrong:?}");
    }
    assert_eq!(remote(&Request::run("headset.panel").of("window:42")), Some(Remote::Menu(MenuAction::TogglePanel(PanelId::Window(42)))));
    assert_eq!(remote(&Request::run("headset.drop_window").of("42")), Some(Remote::Menu(MenuAction::DropWindow(42))));
}

#[test]
fn the_cost_of_a_display_does_not_change_what_the_headsets_page_reads() {
    let before = displays();
    let mut after = displays();
    after.displays[0].measured.received_fps = 31.0;
    after.displays[0].measured.mbps = 4.5;
    after.displays[1].streaming = true;
    assert_ne!(before, after);
    assert_eq!(before.clone().without_costs(), after.clone().without_costs());
    // The page from the view without costs is the page from the full view
    let layout = Layout::default();
    assert_eq!(page(&input_rows(&layout, &before)), page(&input_rows(&layout, &after.without_costs())));
    // A display that the user hides changes what the page reads
    let mut hidden = Layout::default();
    hidden.set_shown(PanelId::Display(DESKTOP_STREAM), false);
    assert_ne!(page(&input_rows(&layout, &before)), page(&input_rows(&hidden, &before)));
}

#[test]
fn the_counters_page_carries_the_headsets_own_counters_and_remote_gates_them() {
    use crate::hub::{self, DecoderView, Device, Snapshot, Stats, StreamInfo};
    use cranvr_common::menu::Tone;

    assert_eq!(remote(&Request::set("headset.counters", ON)), Some(Remote::Counters(true)));
    assert_eq!(remote(&Request::set("headset.counters", OFF)), Some(Remote::Counters(false)));
    assert_eq!(remote(&Request::set("headset.counters", "maybe")), None);
    assert_eq!(remote(&Request::set("headset.counters", ON).of("1")), None);

    // Gating rule: counters go out only while streaming AND requested on this exact link id.
    assert!(!hub::counters_due(0, true, 0));
    assert!(!hub::counters_due(3, true, 0));
    assert!(!hub::counters_due(3, false, 3));
    assert!(!hub::counters_due(4, true, 3), "a new link starts with counters off");
    assert!(hub::counters_due(3, true, 3));

    let mut snap = Snapshot::idle();
    snap.stream = Some(StreamInfo {
        eye: [2064, 2208],
        picture: [1984, 928],
        foveated: true,
        codec: "HEVC".into(),
        refresh_hz: 120.0,
        udp: true,
        target_mbps: 100.0,
    });
    snap.stats = Stats {
        decoded_fps: 119.5,
        received_fps: 119.8,
        received_mbps: 42.3,
        decoder: DecoderView::Running,
        decode_mean_ms: 4.10,
        decode_last_ms: 3.90,
        decode_max_ms: 5.20,
        decoder_dropped: 1,
        packets_expected: 1000,
        packets_received: 995,
        units_recovered: 3,
        units_lost: 0,
        packets_recovered: 5,
        key_requests: 2,
        open_us_per_frame: 110.0,
        open_us_per_packet: 1.95,
        open_core_pct: 1.3,
        packets_rejected: 0,
        tracking_live: true,
        haptic_pulses: 7,
        shown_fps: 119.5,
        headset_fps: 120.0,
        ..Default::default()
    };
    let page = counters_page(&snap, Device::Headset, &[("Desktop", "1920x1080".into())]);
    assert_eq!(page.id, STATS_PAGE);
    let texts: Vec<(&str, Tone)> = page
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Text { text, tone } => Some((text.as_str(), *tone)),
            _ => None,
        })
        .collect();
    for want in [
        "Frames: 119.5 fps decoded of 120",
        "Decoder: 4.10 ms mean",
        "Loss: 0.50% of 1000 packets, 0 frames lost",
        "FEC: 3 units recovered, 5 packets restored",
        "Key frames: 2 requested",
        "Sealing: opening took 110 us a frame",
        "Tracking: from the headset",
        "Haptics: 7 pulses received",
        "Desktop: 1920x1080",
    ] {
        assert!(texts.iter().any(|(t, _)| t.starts_with(want)), "missing {want:?} in {texts:?}");
    }
}

#[test]
fn the_menu_and_headset_page_offer_to_turn_on_desktop_view_when_off() {
    let layout = Layout::default();
    let empty = DisplaysView::default();
    let built = rows(&MenuInput {
        layout: &layout,
        console_open: false,
        displays: &empty,
        wishes: Default::default(),
        place: MenuPlace::Hand(cranvr_common::controls::Hand::Left),
        adding: false,
        pages: &[],
        costs: true,
        recording: None,
        screenshot: None,
        shapes: Default::default(),
        cutouts: &[],
        cutout_notice: None,
        desktop_off: true,
        enabling_desktop: false,
    });
    let row = built.iter().find(|row| row.title == "Mac display").expect("Mac display row while Desktop view is off");
    assert_eq!(row.buttons.len(), 1);
    assert_eq!(row.buttons[0].label, "Turn on");
    assert_eq!(row.buttons[0].action, MenuAction::EnableDesktop);
    assert_eq!(row.details, vec!["Desktop view is off on the Mac."]);

    // While restarting, the row reports progress instead of repeating Turn on.
    let starting = rows(&MenuInput {
        layout: &layout,
        console_open: false,
        displays: &empty,
        wishes: Default::default(),
        place: MenuPlace::Hand(cranvr_common::controls::Hand::Left),
        adding: false,
        pages: &[],
        costs: true,
        recording: None,
        screenshot: None,
        shapes: Default::default(),
        cutouts: &[],
        cutout_notice: None,
        desktop_off: true,
        enabling_desktop: true,
    });
    let starting_row = starting.iter().find(|row| row.title == "Mac display").expect("starting row");
    assert_eq!(starting_row.buttons[0].label, "Wait...");
    assert_eq!(starting_row.buttons[0].kind, ButtonKind::On);
    assert_eq!(starting_row.details, vec!["The Mac starts Desktop view."]);

    // The Mac's remote headset page exposes the same button and decodes it back.
    let headset_page = page(&built);
    let remote_row = headset_page
        .items
        .iter()
        .find_map(|item| match item {
            Item::Buttons(row) if row.title == "Mac display" => Some(row),
            _ => None,
        })
        .expect("Mac display remote row");
    assert!(remote_row.buttons[0].runs("headset.enable_desktop", None));
    assert_eq!(remote(&Request::run("headset.enable_desktop")), Some(Remote::Menu(MenuAction::EnableDesktop)));

    // Without desktop_off (disconnected or bare host), no Mac display placeholder row appears.
    let disconnected = rows(&MenuInput {
        layout: &layout,
        console_open: false,
        displays: &empty,
        wishes: Default::default(),
        place: MenuPlace::Hand(cranvr_common::controls::Hand::Left),
        adding: false,
        pages: &[],
        costs: true,
        recording: None,
        screenshot: None,
        shapes: Default::default(),
        cutouts: &[],
        cutout_notice: None,
        desktop_off: false,
        enabling_desktop: false,
    });
    assert!(disconnected.iter().all(|row| row.title != "Mac display"));
}
