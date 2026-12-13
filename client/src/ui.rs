//! The app's composables: the connect panel, the stats panel, the streamed scene and the frame
//! effect that feeds the host with the headset's tracking.
//!
//! In a headset each panel is a layer of the compositor and a controller's trigger presses its
//! buttons. The game's picture is a streamed scene under the panels. In a flat window the panels
//! draw side by side. On a phone or a tablet (`PhoneApp`) the picture fills the screen and a tap
//! opens the same two panels over it. Every composable here is plain Cranpose. The state that the
//! network threads produce arrives as a [`Snapshot`], which a `LaunchedEffect` copies into Cranpose
//! state a few times a second.

use crate::{
    console::Backdrop,
    controls::{beams_wanted, pointer_mapping},
    console_panel::{self, ConsolePanel},
    discovery::FoundHost,
    display_panel::RoomDisplay,
    displays::displays,
    field_edit::{FieldAction, FieldBuffer},
    hand_menu::{self, HandPanels, HandState},
    hands,
    headset_page::Remote,
    hologram_ui::{GlassButton, Label, PanelStyle, TitleBand},
    keyboard_panel::{FieldPreview, KeySink, KeyboardBody, KEYBOARD_SIZE},
    menu_model::{self, MenuInput},
    hold::{HoldFrame, PanelHold},
    hover,
    menu_place::{self, PlaceFrame, Placer},
    palm::{PalmFrame, PalmWatch},
    hub::{hub, LinkState, Snapshot, StreamFrames, StreamTarget},
    panel_layout::{layers, Layout, PanelId},
    phone::{self, PhoneFrames},
    place, settings,
    spatial_ui::KEY_DANGER,
    usb::{self, Line, Path, UsbMac, CABLE_NAME},
};
use crate::tracking::FrameReader;
use cranpose::prelude::*;
use cranpose::text::{FontWeight, TextUnit};
use cranpose_xr::{
    local_controller_models, local_haptics, local_headset_properties, local_pointer_settings, local_spatial_capabilities, local_spatial_environment, ButtonShape, CompressedStreamedScene,
    DirectStereoStreamedScene, DirectStreamedScene, FollowMode, FollowTarget, FollowingSubspace, Hand as XrHand, HologramStage, InputSource, Pose, SpatialButton, SpatialFrameEffect, SpatialHologram, SpatialPanel,
    SpatialRibbon, StereoStreamedScene, StreamedScene, SubspaceModifier, TrackedDimensions,
};
use cranvr_common::controls::Action as ControlAction;
use cranvr_proto::{clock::now_ns, message::GameScreen};
use std::{cell::RefCell, rc::Rc, time::Duration};

/// The sizes in dp that the connect and stats panels start at. The user can make them larger.
/// Connect panel inner width (`892 - 2 * 36 = 820 dp`) matches `KEYBOARD_SIZE[0]` so its embedded
/// address keyboard uses the same key proportions as the console editor and Mac keyboard panel.
pub(crate) const CONNECT_PADDING: f32 = 36.0;
pub(crate) const CONNECT_GAP: f32 = 16.0;
pub(crate) const CONNECT_SIZE: [f32; 2] = [KEYBOARD_SIZE[0] + 2.0 * CONNECT_PADDING, 840.0];
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
pub(crate) const ADDRESS_KEYBOARD_TOP: f32 = CONNECT_PADDING + 52.0 + CONNECT_GAP + 28.0 + CONNECT_GAP + 60.0 + CONNECT_GAP;
const STATS_SIZE: [f32; 2] = [700.0, 840.0];
/// How often the UI copies the link's numbers into its state
const POLL: Duration = Duration::from_millis(250);
/// How often the UI looks for a new decoder. The decoder drops pictures that nobody takes, so the
/// streamed scene must start soon after the decoder does.
const STREAM_POLL: Duration = Duration::from_millis(16);
/// How often the UI looks at the console's state and the hand menu's requests. A hold of a button
/// should show them soon.
const CONSOLE_POLL: Duration = Duration::from_millis(50);
/// How often the UI tells the displays what it wishes
const WISH_POLL: Duration = Duration::from_millis(100);

pub(crate) const PANEL_COLOR: Color = Color(0.09, 0.1, 0.13, 0.96);
pub(crate) const FIELD_COLOR: Color = Color(0.16, 0.18, 0.23, 1.0);
pub(crate) const KEY_COLOR: Color = Color(0.2, 0.23, 0.3, 1.0);
pub(crate) const TEXT_COLOR: Color = Color(0.95, 0.96, 0.98, 1.0);
pub(crate) const MUTED_COLOR: Color = Color(0.62, 0.66, 0.73, 1.0);
pub(crate) const GOOD_COLOR: Color = Color(0.4, 0.82, 0.55, 1.0);
pub(crate) const WARN_COLOR: Color = Color(0.95, 0.72, 0.3, 1.0);
pub(crate) const BAD_COLOR: Color = Color(0.95, 0.42, 0.4, 1.0);
pub(crate) const ACCENT_COLOR: Color = Color(0.25, 0.45, 0.95, 1.0);
pub(crate) const STOP_COLOR: Color = Color(0.75, 0.3, 0.3, 1.0);

// The side panels stand on a circle of about a meter around the viewer, at 47 degrees to the left
// and to the right of the stream, and face the viewer.
const SIDE_OFFSET: [f32; 3] = [760.0, 0.0, 300.0];
const SIDE_TURN: f32 = 45.0;

/// The pose of a side panel before the user carries it, relative to the origin of the subspace, which
/// lies a meter ahead of the head: `side` is -1 for the left and 1 for the right.
pub(crate) fn side_pose(side: f32) -> Pose {
    SubspaceModifier::new().offset(side * SIDE_OFFSET[0], SIDE_OFFSET[1], SIDE_OFFSET[2]).rotate(0.0, -side * SIDE_TURN, 0.0).pose()
}

/// What a control shows while a ray or the mouse rests on it and while a press holds it: a white veil
/// over its face, which shows on the dark panels. Cranpose's clickables draw it, so every button, row
/// and ball of the app gets it.
const INDICATION: Indication = Indication::overlay(Color(1.0, 1.0, 1.0, 0.14), Color(1.0, 1.0, 1.0, 0.34));

/// The app, with the look of its controls under a pointer.
#[composable]
pub fn ClientApp() {
    CompositionLocalProvider([local_indication().provides(INDICATION)], Client);
}

/// The app. In a headset it shows the game's picture around the viewer while a game runs, and the
/// room otherwise. The connect panel stands to the left and the stats panel to the right, and the
/// displays of the Mac stand around the middle. The ball above the left controller opens the hand
/// menu, which shows and hides each panel (see `hand_menu.rs`). While a game runs no panel shows
/// until the user picks one.
#[composable]
fn Client() {
    // The connection reads what the headset is from the hub. The values do not change in a
    // session, so this runs before any panel can start a connection.
    hub().attach(local_headset_properties().current(), local_haptics().current());
    #[cfg(all(feature = "scripted-hand", target_os = "android"))]
    crate::scripted::install_once();
    // The saved Room and Volume settings apply before any panel or link needs them
    hub().load_settings();
    // Which panels show: the room's choice, saved, or the game's, which ends with the game
    let layout = rememberMutableStateOf(Layout::load);
    // The hands belong to the game while the host asks for them (see `hands.rs`): then no panel
    // stands where a pinch could press it
    let hands_in_game = rememberMutableStateOf(|| false);
    let Link { link_state, snapshot, frames, game_screen } = link(move |state| {
        !hands_in_game.get_non_reactive()
            && (*state != LinkState::Streaming
                || layout.get_non_reactive().shown(PanelId::Connection)
                || layout.get_non_reactive().shown(PanelId::Stats))
    });
    let console = rememberMutableStateOf(|| hub().console());
    let console_chrome = rememberMutableStateOf(|| hub().console_chrome());
    let backdrop = rememberMutableStateOf(|| hub().backdrop());
    let menu_open = rememberMutableStateOf(hand_menu::open_on_launch);
    // The address field of the connect panel is open. The Keyboard action of a button opens and
    // closes it too, so the state belongs to the app and not to the panel.
    let typing = rememberMutableStateOf(settings::address_entry_on_launch);
    // Counts the Recenter actions, from a button or from the hand menu. Each count makes the panels'
    // subspace snap in front of the head again.
    let recenters = rememberMutableStateOf(|| 0u32);
    // Per-display room width and cylinder curve choice, saved per panel.
    let shapes = rememberMutableStateOf(move || crate::display_panel::initial_shapes(layout.get_non_reactive().had_saved_room()));
    // Floating transparent screen cutout IDs currently visible in VR.
    let visible_cutouts = rememberMutableStateOf(|| crate::cutout::cutouts().visible_ids());
    // Where the hand menu stands: the frame loop follows the controllers (see `menu_place.rs`)
    let place = rememberMutableStateOf(hand_menu::current_place);
    let present = rememberMutableStateOf(|| [true; 2]);
    // The line under the ball shows at the first start and when the tracking falls to one
    // controller. It goes when the menu opens (see `menu_hint.rs`).
    let hint = rememberMutableStateOf(crate::menu_hint::wanted_at_start);
    // An open palm that faces the eyes carries a ball (see `palm.rs`)
    let palm = rememberMutableStateOf(|| None);
    let hands_seen = rememberMutableStateOf(|| false);
    let left_hand = rememberMutableStateOf(|| false);
    let gaze = rememberMutableStateOf(|| false);
    let looking = rememberMutableStateOf(|| false);
    let hand = HandState { layout, menu_open, place, present, hint, palm, hands: hands_seen, left_hand, gaze, looking, recenter: recenters, shapes };
    let opened = menu_open.get();
    LaunchedEffect(opened, async move |_| {
        if opened && hint.get_non_reactive() {
            log::info!("the menu hint goes: the menu opened");
            hint.set(false);
            crate::menu_hint::mark_seen();
        }
    });
    if hint.get() {
        LaunchedEffect((), async move |_| log::info!("the menu hint shows"));
    }
    // The address and the connect at launch belong to the app, not to the connect panel: a user who
    // hid the panels still connects at launch
    let address = address_field();
    // Cranpose's pointer: the buttons of the controllers and the beams. `None` outside a headset.
    let pointer_settings = local_pointer_settings().current();
    // The models of the controllers. A game draws its own controllers, so the Controls setting decides
    // what shows in a game (see `models.rs`).
    let controller_models = local_controller_models().current();
    LaunchedEffect((), async move |_| {
        crate::menu_hint::forget_on_launch();
        for address in settings::host_keys_to_forget_on_launch() {
            log::info!("the launch forgets the host key of {address}");
            settings::forget_host_key(&crate::connection::host_name(&address));
        }
        match settings::console_on_launch() {
            Some(true) => hub().pin_console(),
            Some(false) => hub().hold_console_closed(),
            None => {}
        }
        // What the pointer was last given, so a change of the mapping or of the panels is the only
        // thing that calls it
        let mut given = None;
        // The headset's own page for the Mac is looked at once a second (`headset_page.rs`). It is
        // made only when what it shows changed, or for a new link.
        let mut turns = 0u32;
        let mut page_read = None;
        let mut cutout_gen = crate::cutout::cutouts().generation();
        loop {
            let next_cutout_gen = crate::cutout::cutouts().generation();
            if next_cutout_gen != cutout_gen {
                cutout_gen = next_cutout_gen;
                visible_cutouts.set(crate::cutout::cutouts().visible_ids());
            }
            let chrome = hub().console_chrome();
            if console_chrome.get_non_reactive() != chrome {
                console_chrome.set(chrome);
            }
            if chrome.open || console.get_non_reactive().open {
                console.set(hub().console());
            }
            let now = hub().backdrop();
            backdrop.set(now);
            hands_in_game.set(hands::belong_to_game(hub().feed.wish(), hub().feed.hand_points()));
            // A game starts with no panel shown, and the room's choice comes back when it ends
            let current = layout.get_non_reactive();
            if current.in_game() != now.game_runs {
                let mut next = current;
                next.set_in_game(now.game_runs);
                crate::cutout::cutouts().set_in_game(now.game_runs);
                log::info!("{}: {} displays shown", if now.game_runs { "a game runs" } else { "no game runs" }, next.displays_shown().len());
                layout.set(next);
            }
            for fire in hub().take_fires() {
                let streaming = link_state.get_non_reactive() == LinkState::Streaming;
                run_fire(fire.action, layout, typing, recenters, menu_open, streaming);
            }
            if hub().take_menu_request() && !menu_open.get_non_reactive() {
                log::info!("the Mac opens the hand menu {}", hand_menu::current_place().label());
                menu_open.set(true);
            }
            // The Mac's presses on the headset's own page do what the hand menu's buttons do
            for request in hub().take_headset_requests() {
                match crate::headset_page::remote(&request) {
                    Some(Remote::Menu(action)) => hand_menu::perform_remote(action, hand),
                    Some(Remote::OpenMenu) => {
                        log::info!("the Mac opens the hand menu {}", hand_menu::current_place().label());
                        menu_open.set(true);
                    }
                    Some(Remote::Disconnect) => hub().disconnect(),
                    Some(Remote::Exit) => {
                        hub().disconnect();
                        cranpose::request_exit();
                    }
                    Some(Remote::Counters(on)) => {
                        hub().set_counters_wanted(on);
                    }
                    None => log::warn!("the Mac asked the headset for {}, which it does not know", request.to_json()),
                }
            }
            turns = turns.wrapping_add(1);
            if turns.is_multiple_of(20) {
                let cutout_summaries = crate::cutout::cutouts().summaries();
                let desktop_off = hub().desktop_off();
                let read = (layout.get_non_reactive(), console_chrome.get_non_reactive().open, displays().menu_view().without_costs(), place.get_non_reactive(), shapes.get_non_reactive(), cutout_summaries, desktop_off);
                if hub().headset_page_due(page_read.as_ref() != Some(&read)) {
                    let (shown, console_open, listed, at, display_shapes, cutout_summaries, desktop_off) = &read;
                    let input = MenuInput { layout: shown, console_open: *console_open, displays: listed, wishes: Default::default(), place: *at, adding: false, pages: &[], costs: false, recording: None, screenshot: None, shapes: *display_shapes, cutouts: cutout_summaries, cutout_notice: None, desktop_off: *desktop_off, enabling_desktop: false };
                    hub().send_headset_page(&crate::headset_page::page(&menu_model::rows(&input)));
                }
                page_read = Some(read);
            }
            if let Some(pointer) = &pointer_settings {
                let streaming = link_state.get_non_reactive() == LinkState::Streaming;
                let shown = layout.get_non_reactive();
                // A panel that the hand menu opens, a display in the room and the display on the hand are panels
                // too: the beams show while any of them does
                let any_display = shown.displays_shown().iter().any(|stream| displays().view(*stream).visible)
                    || !shown.windows_shown().is_empty()
                    || !visible_cutouts.get_non_reactive().is_empty()
                    || crate::cutout::cutouts().selecting_stream().is_some();
                let beams = beams_wanted(
                    !hands_in_game.get_non_reactive(),
                    shown.shown(PanelId::Connection) || shown.shown(PanelId::Stats) || shown.shown(PanelId::Keyboard),
                    streaming,
                    console_chrome.get_non_reactive().open || menu_open.get_non_reactive(),
                    any_display,
                );
                let want = (pointer_mapping(&hub().controls()), beams);
                if given != Some(want) {
                    log::info!("the pointer's beams {}, scrolling {}", if beams { "show" } else { "hide" }, if want.0.scroll_speed() > 0.0 { "on" } else { "off" });
                    pointer.set_mapping(want.0);
                    pointer.set_beams_visible(want.1);
                    given = Some(want);
                }
                // With the models off the headset draws no projection layer for them, so a game with
                // every panel hidden costs what it cost before the models
                if let Some(models) = &controller_models {
                    let hands = [XrHand::Left, XrHand::Right].map(|hand| models.hand(hand));
                    let before = hands.map(|hand| hand.is_enabled());
                    let scene = crate::models::Scene { game_runs: now.game_runs, beams, pointing: crate::hover::hands(), handle: crate::hover::handle_active() };
                    let wanted = crate::models::shown(hub().controls().models_in_game, scene);
                    for (((name, hand), want), had) in ["left", "right"].into_iter().zip(hands).zip(wanted).zip(before) {
                        if want != had {
                            log::info!("the {name} controller's model {}", if want { "shows" } else { "hides" });
                            hand.set_enabled(want);
                        }
                    }
                }
            }
            delay(CONSOLE_POLL).await;
        }
    });
    // The client asks the host for the displays and standalone lifted-window crop streams that
    // show, and for no other: a hidden display or hidden lifted window costs nothing.
    LaunchedEffect((), async move |_| {
        let mut auto_lift = crate::window_panel::lift_on_launch();
        let mut auto_cutout = crate::cutout::cutout_on_launch();
        let auto_show_lifted = !crate::window_panel::hide_lifted_on_launch();
        loop {
            let mut current = layout.get_non_reactive();
            let listed = displays().listed_streams();
            let mut changed = current.follow_host(listed.clone());
            if listed.as_ref().is_some_and(|(_, streams)| streams.contains(&cranvr_proto::message::DESKTOP_STREAM)) && hub().take_show_desktop() {
                current.set_shown(PanelId::Display(cranvr_proto::message::DESKTOP_STREAM), true);
                if !current.in_game() {
                    current.save();
                }
                changed = true;
            }
            let lifted_ids: Vec<u32> = displays().lifted_windows().into_iter().map(|w| w.window_id).collect();
            changed |= current.follow_windows(&lifted_ids, auto_show_lifted);
            if changed {
                layout.set(current.clone());
            }
            if let (Some(at), Some((_, streams))) = (auto_lift, listed.as_ref()) {
                if streams.contains(&cranvr_proto::message::DESKTOP_STREAM) {
                    log::info!("launch extra lift_window: lifting window at ({:.3}, {:.3}) on display 1", at[0], at[1]);
                    displays().lift_window(cranvr_proto::message::DESKTOP_STREAM, at);
                    auto_lift = None;
                }
            }
            if let Some(selection) = auto_cutout.as_ref() {
                let stream = cranvr_proto::message::DESKTOP_STREAM;
                let view = displays().view(stream);
                if view.visible {
                    let shape = shapes.get_non_reactive()[0];
                    let panel_pose = crate::display_panel::display_pose_for(stream);
                    let panel_size_m = crate::display_panel::surface_size(shape.width, view.aspect).map(|dp| dp * cranpose_xr::METERS_PER_DP);
                    let curve_radius = crate::display_panel::radius_for(&panel_pose, shape.width, shape.curved);
                    let (spawn_pose, spawn_width) =
                        crate::cutout::spawn_pose_and_width(&panel_pose, panel_size_m, curve_radius, selection.bounds_uv);
                    let req = crate::cutout::cutouts().prepare_request(stream, selection.clone(), spawn_pose, spawn_width);
                    log::info!("launch extra cutout_test: requesting cutout {} ({} points) on display 1", req.id, req.polygon_uv.len());
                    displays().request_cutout(req);
                    auto_cutout = None;
                }
            }
            let focused = crate::focus::current().is_focused();
            let streaming = hub().link_state() == LinkState::Streaming;
            displays().set_wanted(if focused && streaming { displays().existing_wishes(&current) } else { [None; crate::displays::STREAM_SLOTS] });
            delay(WISH_POLL).await;
        }
    });
    // What the app composes, in the log: a game with nothing shown carries the ball only
    let shown_layers = {
        let layout = layout.get();
        let streaming = link_state.get() == LinkState::Streaming;
        let menu = displays().menu_view();
        let with_video: Vec<u8> = menu.displays.iter().filter(|d| d.streaming).map(|d| d.info.stream).collect();
        let mut counts = layers(&layout, streaming, console_chrome.get().open, menu_open.get(), !hands_in_game.get(), &with_video);
        for window_id in layout.windows_shown() {
            if let Some(win) = menu.windows.iter().find(|w| w.info.window_id == window_id) {
                let parent_shown = layout.shown(PanelId::Display(win.info.parent_stream));
                if crate::window_panel::window_renders_surface(&win.info, parent_shown) {
                    counts.surfaces += 1;
                }
            }
        }
        counts.panels += visible_cutouts.get().len();
        counts
    };
    LaunchedEffect(shown_layers, async move |_| {
        log::info!("layers composed by the app: {} panels and {} display surfaces", shown_layers.panels, shown_layers.surfaces);
    });
    // The origin of the panels' frame stands a meter ahead of the head when the first frame tracks it.
    // It moves there again after each recenter. A panel that the user never carried starts at its
    // default pose in that frame, so the first start opens in front of the user. A saved pose is in
    // the same frame (see `place.rs`).
    FollowingSubspace(FollowTarget::View(FollowMode::Snap(TrackedDimensions::TranslationAndYaw)), move || {
        HeadsetFrames(hand);
        // A flat window shows the panels in this order, side by side. In a headset each panel has
        // its own place. The hand menu shows and hides them. While no link runs the connect panel
        // shows anyway, so a user always sees how to connect and sees the code that the Mac asks
        // them to compare.
        let streaming = link_state.get() == LinkState::Streaming;
        let room_for_panels = !hands_in_game.get();
        let console_view = console_chrome.get();
        let panel_style = PanelStyle { interface: console_view.interface, theme: console_view.theme, room: console_view.room };
        let layout_state = layout;
        let layout = layout.get();
        // The panels stand in a subspace of their own, which leaves the composition at a recenter
        // and snaps in front of the head again when it comes back. The game's picture and the
        // frame effect stay in the outer one, so a recenter does not touch the stream.
        key(recenters.get(), move || {
            FollowingSubspace(FollowTarget::View(FollowMode::Snap(TrackedDimensions::TranslationAndYaw)), move || {
                if room_for_panels && (layout.shown(PanelId::Connection) || !streaming) {
                    ConnectPanel(snapshot, address, typing, panel_style);
                }
                if room_for_panels && layout.shown(PanelId::Stats) {
                    StatsPanel(snapshot, panel_style);
                }
                if room_for_panels && layout.shown(PanelId::Keyboard) {
                    crate::keyboard_panel::KeyboardPanel(layout_state);
                }
                // Each shown display stands in the room, unless it rides on the left hand. Each has its
                // own slot of the composition: hiding one must not hand its place, its pose and its
                // surface to another.
                for stream in layout.displays_shown().into_iter().filter(|stream| layout.pinned() != Some(*stream)) {
                    key(stream, move || RoomDisplay(stream, shapes, panel_style));
                }
                // Lifted Mac windows stand in front of their parent display. Hidden lifted windows
                // are not in `windows_shown()` and compose nothing (zero layers, zero streams).
                for window_id in layout.windows_shown() {
                    if let Some(win) = displays().lifted_window(window_id) {
                        let parent_shown = layout.shown(PanelId::Display(win.parent_stream));
                        let parent_pose = crate::display_panel::display_pose_for(win.parent_stream);
                        key(window_id, move || crate::window_panel::LiftedWindowPanel(window_id, parent_pose, parent_shown));
                    }
                }
                // Floating transparent screen cutout pieces placed anywhere in VR. Hidden cutouts
                // are omitted from `visible_cutouts` and compose nothing (zero layers, zero cost).
                if room_for_panels {
                    for piece_id in visible_cutouts.get() {
                        key(piece_id, move || crate::cutout_panel::CutoutPiecePanel(piece_id, panel_style));
                    }
                }
            });
        });
        ConsolePanel(console, link_state);
        if hand_menu::flat_menu() {
            hand_menu::Menu(hand, console_chrome.get().open, hand_menu::ON_LEFT);
        }
        Behind(backdrop, frames);
    });
    // The game's screen shows in a game whatever the hands do: it tells the user what the game waits for
    crate::game_screen::GameScreenPanel(game_screen);
    // A menu that a button opened shows while the hands belong to the game too: the user asked for it
    if !hands_in_game.get() || menu_open.get() {
        let view = console_chrome.get();
        // The 3D ball joins a scene that draws anyway: while a controller's model shows or the menu
        // is open. Else the flat ball stands in, so the closed menu adds no 3D scene, in a game or
        // outside one.
        let interface = view.interface;
        let models_drawn = controller_models.is_some_and(|models| models.is_shown(XrHand::Left) || models.is_shown(XrHand::Right));
        let ball_3d = interface.is_3d() && (models_drawn || menu_open.get());
        let look = hand_menu::Look { interface, ball_3d, theme: view.theme, room: view.room };
        HandPanels(hand, (view.open, look), view.controls, link_state.get() == LinkState::Streaming);
        crate::record_gem::RecordGem(hand, view.theme);
    }
}

/// Does a headset action that a button fired (see `controls.rs`). The console opens in the frame
/// loop, so it is not here. The frame loop also gave the hand that fired a click.
fn run_fire(
    action: ControlAction,
    layout: MutableState<Layout>,
    typing: MutableState<bool>,
    recenters: MutableState<u32>,
    menu_open: MutableState<bool>,
    streaming: bool,
) {
    match action {
        ControlAction::Menu => {
            let open = !menu_open.get_non_reactive();
            log::info!("a button {} the hand menu", if open { "opens" } else { "closes" });
            menu_open.set(open);
        }
        ControlAction::Panels => {
            // The connection panel and the stream numbers hide together, or show together
            let mut next = layout.get_non_reactive();
            let shown = !(next.shown(PanelId::Connection) || next.shown(PanelId::Stats));
            next.set_shown(PanelId::Connection, shown);
            next.set_shown(PanelId::Stats, shown);
            if !next.in_game() {
                next.save();
            }
            layout.set(next);
        }
        ControlAction::Keyboard => {
            let mut next = layout.get_non_reactive();
            if streaming {
                next.toggle(PanelId::Keyboard);
                log::info!("a button {} the keyboard", if next.shown(PanelId::Keyboard) { "shows" } else { "hides" });
                layout.set(next);
            } else {
                // The connection panel shows for the address field, for this run only
                next.set_shown(PanelId::Connection, true);
                layout.set(next);
                typing.set(!typing.get_non_reactive());
            }
        }
        ControlAction::Recenter => recenters.set(recenters.get_non_reactive().wrapping_add(1)),
        _ => {}
    }
}

/// What fills the view behind the panels. While no game runs and the user kept the Room setting at
/// Passthrough, the room shows and the streamed scene stays out of the composition. Once the host
/// sees no frame reports for two seconds it throttles the unseen scene to 2 Hz probes at floor
/// bitrate, freeing the Mac encoder and the headset decoder for Mac display panels. While a game runs, or
/// with the Room setting at Scene, the streamed scene shows the host's picture and the app asks for
/// no passthrough. A headset that cannot show the room keeps the scene, because the app's own
/// background is black.
#[composable]
fn Behind(backdrop: MutableState<Backdrop>, frames: MutableState<Option<StreamTarget>>) {
    let environment = local_spatial_environment().current();
    let available = environment.is_some() && local_spatial_capabilities().current().is_passthrough_control_enabled();
    let room = backdrop.get().shows_room(available);
    LaunchedEffect(room, async move |_| {
        if let Some(environment) = environment {
            log::info!("the room behind the panels: {}", if room { "passthrough" } else { "the host's picture" });
            environment.set_preferred_passthrough_opacity(Some(if room { 1.0 } else { 0.0 }));
        }
    });
    if !room && !settings::bare_room() {
        Stream(frames);
    }
}

/// The phone's app, with the look of its controls under a press.
#[composable]
pub fn PhoneApp() {
    CompositionLocalProvider([local_indication().provides(INDICATION)], Phone);
}

/// The app on a phone or a tablet. The picture fills the screen. The device's motion sensors move
/// the host's camera. A tap on the picture opens the connect and stats panels over it. The Hide
/// panels button closes them. They open again when the stream ends.
#[composable]
fn Phone() {
    hub().attach_phone();
    let panels = rememberMutableStateOf(|| true);
    let Link { link_state, snapshot, frames, game_screen } = link(move |_| panels.get_non_reactive());
    let address = address_field();
    let streaming = link_state.get() == LinkState::Streaming;
    LaunchedEffect(streaming, async move |_| {
        panels.set(!streaming);
        // Nobody touches the screen while the stream runs, and it must not go to sleep
        set_keep_screen_on(streaming);
    });
    Box(Modifier::empty().fill_max_size().background(Color(0.0, 0.0, 0.0, 1.0)), BoxSpec::default(), move || {
        PhoneFrames();
        // A tap on the picture shows or hides the panels: it is no button, so it shows no veil
        BoxWithConstraints(Modifier::empty().fill_max_size().clickable_with_indication(Indication::NONE, move |_| panels.set(!panels.get())), move |scope| {
            // The layout's size is in dp. The views of the Hello need the screen's pixels.
            let (width, height) = (scope.max_width().0, scope.max_height().0);
            let density = density().density();
            if width.is_finite() && height.is_finite() {
                hub().set_screen([(width * density).round() as u32, (height * density).round() as u32]);
            }
            PhonePicture(frames);
            // The game's screen shows over the picture, the panels over both
            crate::game_screen::ScreenText(game_screen, Modifier::empty().fill_max_width().background(PANEL_COLOR).padding(24.0));
            if panels.get() {
                PhonePanels(snapshot, address, panels);
            }
        });
    });
}

/// The picture of the host: the left eye of each frame, fitted to the screen.
#[composable]
fn PhonePicture(frames: MutableState<Option<StreamTarget>>) {
    Stream(frames);
}

/// The connect and stats panels side by side over a dimmed picture. Each panel scrolls, because a
/// phone's screen is lower than a panel.
#[composable]
fn PhonePanels(snapshot: MutableState<Snapshot>, address: TextFieldState, panels: MutableState<bool>) {
    let typing = rememberMutableStateOf(settings::address_entry_on_launch);
    let left = remember(|| ScrollState::new(0.0)).with(|state| *state);
    let right = remember(|| ScrollState::new(0.0)).with(|state| *state);
    Row(
        Modifier::empty().fill_max_size().background(Color(0.0, 0.0, 0.0, 0.55)).padding(16.0),
        RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(16.0)),
        move || {
            // A panel takes the taps that miss its buttons. They do not reach the picture's tap
            // handler under it. The panel is no button, so it shows no veil.
            Column(
                Modifier::empty().weight(1.0).fill_max_height().vertical_scroll(left, false).clickable_with_indication(Indication::NONE, |_| {}),
                ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(16.0)),
                move || {
                    ConnectBody(snapshot, address, Modifier::empty().fill_max_width(), false, typing);
                    PhoneButtons(panels);
                },
            );
            Column(
                Modifier::empty().weight(1.0).fill_max_height().vertical_scroll(right, false).clickable_with_indication(Indication::NONE, |_| {}),
                ColumnSpec::default(),
                move || StatsBody(snapshot, Modifier::empty().fill_max_width()),
            );
        },
    );
}

/// The buttons of the phone app. Recenter puts the front of the host's room where the screen points.
/// Hide panels closes the panels.
#[composable]
fn PhoneButtons(panels: MutableState<bool>) {
    Row(
        Modifier::empty(),
        RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(16.0)),
        move || {
            Button(
                Modifier::empty().background(KEY_COLOR).rounded_corners(12.0).padding_symmetric(26.0, 14.0),
                ButtonSpec::default(),
                phone::request_recenter,
                move || {
                    Text("Recenter", Modifier::empty(), text_style(24.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                },
            );
            Button(
                Modifier::empty().background(ACCENT_COLOR).rounded_corners(12.0).padding_symmetric(26.0, 14.0),
                ButtonSpec::default(),
                move || panels.set(false),
                move || {
                    Text("Hide panels", Modifier::empty(), text_style(24.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                },
            );
        },
    );
}

/// What the headset's app and the phone's app share. It holds the link's state, its numbers for
/// visible panels, and the decoder's frames for the scene.
#[derive(Clone, Copy)]
struct Link {
    link_state: MutableState<LinkState>,
    snapshot: MutableState<Snapshot>,
    frames: MutableState<Option<StreamTarget>>,
    /// The game's loading screen and its message (see `game_screen.rs`)
    game_screen: MutableState<Option<GameScreen>>,
}

/// Starts the effects that copy the hub's state into Cranpose state and keep the link up. The
/// caller composes it once. `read_snapshot` reports whether a visible panel displays live stream
/// counters or discovery lists; when false, periodic `Snapshot` clones and recompositions are skipped.
fn link(read_snapshot: impl Fn(&LinkState) -> bool + 'static) -> Link {
    // The panel lists the Macs that answer. The search runs while no link does.
    crate::discovery::start(hub());
    // and the Mac behind the USB cable, which a headset on the cable shows first
    crate::usb::start(hub());
    let link_state = rememberMutableStateOf(|| hub().link_state());
    let snapshot = rememberMutableStateOf(|| hub().snapshot());
    let game_screen = rememberMutableStateOf(|| hub().game_screen());
    LaunchedEffect((), async move |_| {
        // The screen is copied only when the host changed it
        let mut screen_seen = hub().game_screen_changes();
        loop {
            let state = hub().link_state();
            if link_state.get_non_reactive() != state {
                link_state.set(state.clone());
            }
            if read_snapshot(&state) {
                snapshot.set(hub().snapshot());
            }
            let changes = hub().game_screen_changes();
            if changes != screen_seen {
                screen_seen = changes;
                game_screen.set(hub().game_screen());
            }
            delay(POLL).await;
        }
    });
    // A link that streamed and ended without the user's say connects again, as after a restart of
    // the host that a setting of the console asks for
    LaunchedEffect((), async move |_| loop {
        hub().reconnect_if_due();
        delay(POLL).await;
    });
    let frames = rememberMutableStateOf(|| None::<StreamTarget>);
    LaunchedEffect((), async move |_| {
        let mut seen = None;
        loop {
            let (generation, current) = hub().stream();
            if seen != Some(generation) {
                seen = Some(generation);
                frames.set(current);
            }
            delay(STREAM_POLL).await;
        }
    });
    Link { link_state, snapshot, frames, game_screen }
}

pub(crate) fn text_style(size: f32, color: Color, weight: Option<FontWeight>) -> TextStyle {
    TextStyle {
        span_style: SpanStyle {
            color: Some(color),
            font_size: TextUnit::Sp(size),
            font_weight: weight,
            ..SpanStyle::default()
        },
        ..TextStyle::default()
    }
}

/// Hands each frame of the headset to the sender of the tracking. The callback runs on the frame
/// loop once for each headset frame. It does no network call: the sender thread wakes and sends.
#[composable]
fn HeadsetFrames(hand: HandState) {
    let HandState { menu_open, place, present, hint, palm, hands, left_hand, gaze, looking, .. } = hand;
    let reader = remember(|| Rc::new(RefCell::new(FrameReader::default()))).with(Clone::clone);
    let hold = remember(|| Rc::new(RefCell::new(PanelHold::default()))).with(Clone::clone);
    let placer = remember(|| Rc::new(RefCell::new(Placer::default()))).with(Clone::clone);
    let palms = remember(|| Rc::new(RefCell::new(PalmWatch::default()))).with(Clone::clone);
    let dwell = remember(|| Rc::new(RefCell::new(crate::gaze::Dwell::default()))).with(Clone::clone);
    let pitch = crate::gaze::pitch();
    SpatialFrameEffect(move |frame| {
        let now = now_ns();
        let mut read = reader.borrow_mut().read(frame, now);
        let open = menu_open.get_non_reactive();
        // A system menu over the app takes the controllers' poses away: that loses no controller
        if frame.focused {
            let mut placer = placer.borrow_mut();
            let next = placer.update(hub().controls().menu_hand, &place_frame(frame, open));
            if next != place.get_non_reactive() {
                let [left, right] = placer.present().map(|present| if present { "tracked" } else { "lost" });
                log::info!("the hand menu moves {}: the left controller is {left}, the right one {right}", next.label());
                hand_menu::set_place(next);
                place.set(next);
            }
            // The palms of the hands that the cameras track, while no controller is in them
            let palm_frames = [XrHand::Left, XrHand::Right].map(|side| palm_frame(frame.hand(side)));
            // A hand counts while Cranpose's hand pointer points with it or its palm is located. A
            // Quest reports a hand as tracking with no located joint while no hand is in view.
            let pointing = [XrHand::Left, XrHand::Right].map(|side| frame.pointer(side) == Some(InputSource::Hands));
            let tracked_hands = [0, 1].map(|i| pointing[i] || palm_frames[i].palm.is_some());
            let tracked = tracked_hands.contains(&true);
            if tracked != hands.get_non_reactive() {
                hands.set(tracked);
            }
            if tracked_hands[0] != left_hand.get_non_reactive() {
                left_hand.set(tracked_hands[0]);
            }
            if let Some(eyes) = frame.device_pose.map(|pose| pose.position) {
                let change = palms.borrow_mut().update(frame.predicted_display_time, eyes, palm_frames);
                if change.shown != palm.get_non_reactive() {
                    log::info!("the hand menu's ball {}", match change.shown {
                        Some(cranvr_common::controls::Hand::Left) => "shows on the left palm",
                        Some(cranvr_common::controls::Hand::Right) => "shows on the right palm",
                        None => "leaves the palm",
                    });
                    palm.set(change.shown);
                }
                if change.menu {
                    log::info!("the left palm's pinch {} the hand menu", if open { "closes" } else { "opens" });
                    menu_open.set(!open);
                }
            }
            // No controller and no hand: a look that rests on the ball below opens the menu
            let no_input = crate::gaze::no_input(placer.present(), tracked_hands);
            if no_input != gaze.get_non_reactive() {
                log::info!("{}", if no_input { "no input is tracked: a look at the ball below opens the hand menu" } else { "an input is tracked again: the ball below goes" });
                gaze.set(no_input);
            }
            let on_ball = no_input && frame.device_pose.is_some_and(|head| crate::gaze::looks_at(&head, pitch));
            let mut dwell = dwell.borrow_mut();
            if dwell.update(frame.predicted_display_time, on_ball) {
                log::info!("a look of {} s on the ball {} the hand menu", crate::gaze::DWELL.as_secs(), if open { "closes" } else { "opens" });
                menu_open.set(!open);
            }
            if dwell.resting() != looking.get_non_reactive() {
                looking.set(dwell.resting());
            }
            let now_present = placer.present();
            let before = present.get_non_reactive();
            if now_present != before {
                // The other hand's buttons are gone: the line names what works now
                if before == [true; 2] && now_present.iter().filter(|p| **p).count() == 1 && !open {
                    log::info!("the menu hint shows: the tracking fell to one controller");
                    hint.set(true);
                }
                present.set(now_present);
            }
        }
        // The hands that a panel holds back from the game: the host gives the game rest values for them
        if let Some(sent) = read.frame.as_mut() {
            let workers = if open { menu_place::workers(place.get_non_reactive(), placer.borrow().present()) } else { [false; 2] };
            sent.held = held_hands(&mut hold.borrow_mut(), frame, now, workers);
        }
        console_panel::on_frame(&read, now);
        // The hands, body, face and eyes go to the sender with their frame
        let mut reader = reader.borrow_mut();
        let tracked = reader.read_tracked(frame, &read, &hub().feed);
        hub().feed.push(read, tracked);
    });
}

/// What the frame says about one hand that the cameras track, for its palm's ball (see `palm.rs`).
fn palm_frame(state: &cranpose_xr::HandState) -> PalmFrame {
    let joint = state.joint(cranpose_xr::HandJointType::Palm);
    let tracked = state.tracking_state == cranpose_xr::TrackingState::Tracking && joint.valid;
    PalmFrame {
        palm: tracked.then_some(joint.pose),
        pinch: state.aim.map_or(0.0, |aim| aim.index.strength),
        menu_pressed: state.aim.is_some_and(|aim| aim.menu_pressed),
    }
}

/// What the frame says about the controllers, for the hand menu's place (see `menu_place.rs`). A hand
/// that the cameras track is no controller.
fn place_frame(frame: &cranpose_xr::XrFrame, menu_open: bool) -> PlaceFrame {
    let controller = |hand: XrHand| crate::tracking::held(frame.controller(hand)).filter(|controller| controller.aim.is_some());
    let hands = [XrHand::Left, XrHand::Right];
    PlaceFrame {
        time: frame.predicted_display_time,
        tracked: hands.map(|hand| controller(hand).is_some()),
        trigger: hands.map(|hand| controller(hand).map_or(0.0, |controller| controller.trigger.value)),
        on_panel: hover::hands_off_menu(),
        menu_busy: menu_open || hover::on_menu(),
    }
}

/// The hands that the app holds back from the game in this frame (see `hold.rs`). An app without the
/// input focus has no pointer, so nothing is held then. `menu_workers` are the hands that work the
/// open hand menu.
fn held_hands(hold: &mut PanelHold, frame: &cranpose_xr::XrFrame, now: u64, menu_workers: [bool; 2]) -> [bool; 2] {
    if !frame.focused {
        hold.reset();
        hover::clear();
        return [false; 2];
    }
    let hover = hover::hands();
    let handle = [frame.handle(XrHand::Left), frame.handle(XrHand::Right)];
    hover::set_handles(handle);
    if hover[0] || hover[1] || handle[0].is_some() || handle[1].is_some() {
        hover::mark(now / 1_000_000);
    }
    let trigger = |hand: XrHand| match frame.pointer(hand) {
        // A tracked hand presses with the pinch of its index finger
        Some(InputSource::Hands) => frame.hand(hand).aim.map_or(0.0, |aim| aim.index.strength),
        _ => frame.controller(hand).trigger.value,
    };
    let held = hold.update(&HoldFrame {
        time: frame.predicted_display_time,
        hover,
        handle,
        trigger: [trigger(XrHand::Left), trigger(XrHand::Right)],
        menu_workers,
    });
    // Each change goes to the log, so a run shows when a panel held a hand back
    static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    let bits = u8::from(held[0]) | u8::from(held[1]) << 1;
    if LAST.swap(bits, std::sync::atomic::Ordering::Relaxed) != bits {
        log::info!("a panel holds back {} from the game", match held {
            [false, false] => "no hand",
            [true, false] => "the left hand",
            [false, true] => "the right hand",
            [true, true] => "both hands",
        });
    }
    held
}

/// The game's picture. The decoder outputs frames. The headset's compositor shows each one from
/// the pose that the host rendered it for. It corrects the picture for the head's newer pose.
#[composable]
fn Stream(target: MutableState<Option<StreamTarget>>) {
    match target.get() {
        Some(StreamTarget::Buffered(StreamFrames::Combined(frames))) => {
            let source = StreamFrames::Combined(frames.clone());
            StreamedScene(frames, move |metadata| hub().views_of(&source, metadata, false), hub().stream_stats.clone());
        }
        Some(StreamTarget::Buffered(StreamFrames::Stereo([left, right]))) => {
            let source = StreamFrames::Stereo([left.clone(), right.clone()]);
            StereoStreamedScene(left, right, move |metadata| hub().views_of(&source, metadata, false), hub().stream_stats.clone());
        }
        Some(StreamTarget::Buffered(StreamFrames::Compressed { frames, stats })) => {
            let source = StreamFrames::Compressed { frames: frames.clone(), stats };
            CompressedStreamedScene(frames, move |metadata| hub().views_of(&source, metadata, false), hub().stream_stats.clone());
        }
        Some(StreamTarget::Direct { size, slices, frames }) => {
            DisposableEffect((size, slices), move |_| {
                DisposableEffectResult::new(move || hub().clear_direct_surfaces())
            });
            if slices >= 2 {
                let source = frames.clone();
                let stereo = match frames {
                    Some(StreamFrames::Stereo(pair)) => Some(pair),
                    _ => None,
                };
                DirectStereoStreamedScene(
                    size,
                    move |surfaces| hub().set_direct_surfaces(size, surfaces),
                    stereo,
                    move |metadata| match &source {
                        Some(source) => hub().views_of(source, metadata, true),
                        None => hub().empty_views(),
                    },
                    hub().stream_stats.clone(),
                );
            } else {
                let source = frames.clone();
                let combined = match frames {
                    Some(StreamFrames::Combined(frames)) => Some(frames),
                    _ => None,
                };
                DirectStreamedScene(
                    size,
                    move |surface| hub().set_direct_surface(size, surface),
                    combined,
                    move |metadata| match &source {
                        Some(source) => hub().views_of(source, metadata, true),
                        None => hub().empty_views(),
                    },
                    hub().stream_stats.clone(),
                );
            }
        }
        None => {}
    }
}

/// What the user presses on the keypad.
/// Starts or ends the connection, as the button of the panel says. A start connects to the typed
/// address.
fn toggle_connection(state: &LinkState, address: TextFieldState) {
    match state {
        LinkState::Idle | LinkState::Failed(_) => {
            let host = address.text();
            settings::remember_host(&host);
            hub().connect(host, None, settings::media_choice());
        }
        LinkState::Connecting | LinkState::Waiting { .. } | LinkState::Streaming => hub().disconnect(),
    }
}

/// Connects to the Mac behind the USB cable. It leaves the address field alone: the field belongs
/// to the Wi-Fi entry and to the typed address.
fn connect_cable(mac: &UsbMac) {
    hub().connect(mac.address.to_string(), mac.fingerprint(), settings::media_choice());
}

/// Connects to a Mac that the search found. The address field takes the Mac's address, so the next
/// launch starts with it and Forget host key knows it.
fn connect_found(host: &FoundHost, address: TextFieldState) {
    let text = host.address_text();
    address.edit(|buffer| {
        buffer.clear();
        buffer.insert(&text);
    });
    settings::remember_host(&text);
    hub().connect(text, Some(host.fingerprint), settings::media_choice());
}

/// The field's state for the host address. The caller composes it once. A launch with `connect`
/// starts the connection.
fn address_field() -> TextFieldState {
    let address = remember(|| TextFieldState::new(settings::initial_host())).with(|state| *state);
    LaunchedEffect((), async move |_| {
        if settings::connect_on_launch() {
            toggle_connection(&LinkState::Idle, address);
        }
    });
    address
}

/// The connect panel: the Macs that the search found, and the address field with its keypad behind a
/// button. The app owns the address field (`address_field`).
#[composable]
pub(crate) fn ConnectPanel(snapshot: MutableState<Snapshot>, address: TextFieldState, typing: MutableState<bool>, style: PanelStyle) {
    let pose = rememberMutableStateOf(|| place::start_pose("connect", side_pose(-1.0)));
    let size = rememberMutableStateOf(|| place::start_size("connect", CONNECT_SIZE));
    let modifier = place::resizable("connect", size, CONNECT_SIZE).layer_priority(crate::panel_layout::layer_rank::TEXT);
    // Keep the flat panel while typing an address so the shared headset keyboard keeps its fixed layout.
    let use_hologram = style.is_3d() && !typing.get();
    key(use_hologram, move || {
        let placed = place::movable("connect", modifier.clone(), pose.get_non_reactive(), move |event| pose.set(event.pose));
        if use_hologram {
            SpatialHologram(placed, true, style.colors(), HologramStage::NONE, move || {
                let hovered = hover::hover_modifier(hover::CONNECTION);
                ConnectHologramBody(snapshot, address, Modifier::empty().fill_max_size().then(hovered), typing, style);
            });
        } else {
            SpatialPanel(placed, move || {
                // The pointer over the panel holds the pointing hand back from the game (see `hold.rs`)
                let hovered = hover::hover_modifier(hover::CONNECTION);
                ConnectBody(snapshot, address, Modifier::empty().fill_max_size().then(hovered), true, typing);
            });
        }
    });
}

fn auto_connect_label(on: bool) -> &'static str {
    if on { "Auto-connect: On" } else { "Auto-connect: Off" }
}

/// The hologram form of the connect panel while the address keyboard is closed (#111).
#[composable]
fn ConnectHologramBody(snapshot: MutableState<Snapshot>, address: TextFieldState, modifier: Modifier, typing: MutableState<bool>, style: PanelStyle) {
    let snap = snapshot.get();
    let state = snap.state.clone();
    let found = usb::entries(&snap.found, snap.usb.as_ref());
    let path = snap.path;
    let colors = style.colors();
    let words = style.words();
    let auto_connect = rememberMutableStateOf(settings::auto_connect_enabled);
    let forget_note = rememberMutableStateOf(|| None::<(&'static str, Color)>);
    LaunchedEffect(state.clone(), async move |_| forget_note.set(None));
    Column(
        modifier.padding(CONNECT_PADDING),
        ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(CONNECT_GAP)),
        move || {
            TitleBand("cranvr".into(), 64.0, words);
            match state.clone() {
                LinkState::Idle | LinkState::Failed(_) => {
                    HostListHologram(found.clone(), address, style);
                    let (status, color) = state_text(&state, &address.text(), path);
                    Label(words, status, text_style(24.0, color, None));
                    Row(
                        Modifier::empty().fill_max_width().height(56.0),
                        RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(12.0)),
                        move || {
                            GlassButton("Enter an address".into(), Modifier::empty().weight(1.0).fill_max_height(), colors.glass, 21.0, move || typing.set(true));
                            GlassButton("Forget host key".into(), Modifier::empty().weight(1.0).fill_max_height(), colors.glass, 21.0, move || {
                                forget_note.set(Some(forget_host_feedback(&address.text(), true)));
                            });
                        },
                    );
                    if let Some((text, tone)) = forget_note.get() {
                        Label(words, text.into(), text_style(20.0, tone, None));
                    }
                    let auto_on = auto_connect.get();
                    GlassButton(
                        auto_connect_label(auto_on).into(),
                        Modifier::empty().fill_max_width().height(50.0),
                        if auto_on { colors.chosen } else { colors.glass },
                        20.0,
                        move || {
                            let next = !auto_on;
                            auto_connect.set(next);
                            settings::remember_auto_connect(next);
                        },
                    );
                }
                LinkState::Waiting { code, host } => {
                    Label(words, "Allow it on the Mac".into(), text_style(36.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                    SpatialRibbon(Modifier::empty().fill_max_width().height(132.0), move || {
                        let code = code.clone();
                        Box(Modifier::empty().fill_max_size(), BoxSpec::default().content_alignment(Alignment::CENTER), move || {
                            Text(code.clone(), Modifier::empty(), text_style(92.0, GOOD_COLOR, Some(FontWeight::BOLD)));
                        });
                    });
                    Label(
                        words,
                        format!("{host} shows the same code. Press Allow on the Mac only if the two codes match."),
                        text_style(23.0, MUTED_COLOR, None),
                    );
                    GlassButton("Cancel".into(), Modifier::empty().width(240.0).height(64.0), KEY_DANGER, 28.0, move || hub().disconnect());
                }
                LinkState::Connecting | LinkState::Streaming => {
                    let (status, color) = state_text(&state, &address.text(), path);
                    Label(words, status, text_style(26.0, color, None));
                    let label = if state == LinkState::Streaming { "Disconnect" } else { "Cancel" };
                    GlassButton(label.into(), Modifier::empty().width(260.0).height(64.0), KEY_DANGER, 28.0, move || hub().disconnect());
                }
            }
        },
    );
}

#[composable]
fn HostListHologram(found: Vec<Line>, address: TextFieldState, style: PanelStyle) {
    let colors = style.colors();
    let words = style.words();
    if found.is_empty() {
        Label(words, "Looking for a Mac that runs cranvr...".into(), text_style(28.0, TEXT_COLOR, None));
        Label(words, "Open cranvr on the Mac. Put the Mac and this headset on the same Wi-Fi.".into(), text_style(22.0, MUTED_COLOR, None));
        return;
    }
    Label(words, "Press your Mac to connect.".into(), text_style(26.0, MUTED_COLOR, None));
    for entry in found {
        match entry {
            Line::Cable(mac) => {
                let host = mac.as_found();
                let detail = if mac.needs_code() { "The Mac shows a code the first time" } else { "No code needed" };
                HostEntryHologram(CABLE_NAME.into(), detail.into(), host.update_advice(), colors, words, move || connect_cable(&mac));
            }
            Line::WiFi(host) => {
                let detail = format!("{}{}", host.address.ip(), if host.paired { ", paired" } else { "" });
                let name = host.name.clone();
                let advice = host.update_advice();
                HostEntryHologram(name, detail, advice, colors, words, move || connect_found(&host, address));
            }
        }
    }
}

#[composable]
fn HostEntryHologram(
    name: String,
    detail: String,
    advice: Option<&'static str>,
    colors: cranpose_xr::HologramColors,
    words: crate::hologram_ui::Words,
    on_click: impl Fn() + 'static,
) {
    if let Some(advice) = advice {
        SpatialRibbon(Modifier::empty().fill_max_width().height(92.0).padding_symmetric(24.0, 10.0), move || {
            let name = name.clone();
            Column(Modifier::empty().fill_max_size(), ColumnSpec::default().vertical_arrangement(LinearArrangement::Center), move || {
                Label(words, name.clone(), text_style(28.0, MUTED_COLOR, Some(FontWeight::BOLD)));
                Label(words, advice.into(), text_style(21.0, WARN_COLOR, None));
            });
        });
        return;
    }
    SpatialButton(on_click, Modifier::empty().fill_max_width().height(92.0), true, ButtonShape::Key, colors.chosen, move || {
        let (name, detail) = (name.clone(), detail.clone());
        Column(Modifier::empty(), ColumnSpec::default(), move || {
            Text(name.clone(), Modifier::empty(), text_style(30.0, TEXT_COLOR, Some(FontWeight::BOLD)));
            Text(detail.clone(), Modifier::empty(), text_style(20.0, TEXT_COLOR, None));
        });
    });
}

/// The content of the connect panel. `modifier` gives its size. While no link runs, it lists the
/// Macs that answered the search. A press on one connects. The address field stays
/// behind the small button "Enter an address", for a headset on USB and for another network. It
/// replaces the list while it shows. `drawn_keyboard` uses the shared headset keyboard instead of
/// a phone's system keyboard.
#[composable]
fn ConnectBody(snapshot: MutableState<Snapshot>, address: TextFieldState, modifier: Modifier, drawn_keyboard: bool, typing: MutableState<bool>) {
    let snap = snapshot.get();
    let state = snap.state.clone();
    let found = usb::entries(&snap.found, snap.usb.as_ref());
    let path = snap.path;
    Column(
        modifier.background(PANEL_COLOR).rounded_corners(24.0).padding(CONNECT_PADDING),
        ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(CONNECT_GAP)),
        move || {
            Text("cranvr", Modifier::empty().height(52.0), text_style(44.0, TEXT_COLOR, Some(FontWeight::BOLD)));
            match state.clone() {
                LinkState::Idle | LinkState::Failed(_) => {
                    // The address entry takes the place of the list: both together would not fit the panel
                    if typing.get() {
                        AddressEntry(address, state.clone(), drawn_keyboard, typing);
                    } else {
                        HostList(found.clone(), address);
                    }
                    StatusLine(state.clone(), address, path);
                    AddressButtons(typing, address);
                }
                LinkState::Waiting { code, host } => {
                    WaitingBody(code, host);
                    StopButton(state.clone());
                }
                LinkState::Connecting | LinkState::Streaming => {
                    StatusLine(state.clone(), address, path);
                    StopButton(state.clone());
                }
            }
        },
    );
}

/// The Macs that answered, the cable's first, each as a button, or the words that say what to do
/// when none answered.
#[composable]
fn HostList(found: Vec<Line>, address: TextFieldState) {
    if found.is_empty() {
        Text("Looking for a Mac that runs cranvr...", Modifier::empty(), text_style(28.0, TEXT_COLOR, None));
        Text(
            "Open cranvr on the Mac. Put the Mac and this headset on the same Wi-Fi.",
            Modifier::empty(),
            text_style(22.0, MUTED_COLOR, None),
        );
        return;
    }
    Text("Press your Mac to connect.", Modifier::empty(), text_style(26.0, MUTED_COLOR, None));
    for entry in found {
        match entry {
            Line::Cable(mac) => CableButton(mac),
            Line::WiFi(host) => FoundHostButton(host, address),
        }
    }
}

/// The Mac behind the USB cable. `adb reverse` needs no code, because the Mac trusts a headset that
/// reaches it from its own address. On the USB network the Mac asks once for a headset that it does
/// not know, as over Wi-Fi.
#[composable]
fn CableButton(mac: UsbMac) {
    let host = mac.as_found();
    let detail = if mac.needs_code() { "The Mac shows a code the first time" } else { "No code needed" };
    if let Some(advice) = host.update_advice() {
        Column(
            Modifier::empty().fill_max_width().background(KEY_COLOR).rounded_corners(16.0).padding_symmetric(28.0, 18.0),
            ColumnSpec::default(),
            move || {
                Text(CABLE_NAME, Modifier::empty(), text_style(30.0, MUTED_COLOR, Some(FontWeight::BOLD)));
                Text(advice, Modifier::empty(), text_style(22.0, WARN_COLOR, None));
            },
        );
        return;
    }
    Button(
        Modifier::empty().fill_max_width().background(ACCENT_COLOR).rounded_corners(16.0).padding_symmetric(28.0, 18.0),
        ButtonSpec::default(),
        move || connect_cable(&mac),
        move || {
            Column(Modifier::empty(), ColumnSpec::default(), move || {
                Text(CABLE_NAME, Modifier::empty(), text_style(32.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                Text(detail, Modifier::empty(), text_style(20.0, TEXT_COLOR, None));
            });
        },
    );
}

#[composable]
fn FoundHostButton(host: FoundHost, address: TextFieldState) {
    let detail = format!("{}{}", host.address.ip(), if host.paired { ", paired" } else { "" });
    let name = host.name.clone();
    if let Some(advice) = host.update_advice() {
        // The two apps speak no common protocol: a press would only fail
        Column(
            Modifier::empty().fill_max_width().background(KEY_COLOR).rounded_corners(16.0).padding_symmetric(28.0, 18.0),
            ColumnSpec::default(),
            move || {
                Text(name.clone(), Modifier::empty(), text_style(30.0, MUTED_COLOR, Some(FontWeight::BOLD)));
                Text(advice, Modifier::empty(), text_style(22.0, WARN_COLOR, None));
            },
        );
        return;
    }
    let pressed = host.clone();
    Button(
        Modifier::empty().fill_max_width().background(ACCENT_COLOR).rounded_corners(16.0).padding_symmetric(28.0, 18.0),
        ButtonSpec::default(),
        move || connect_found(&pressed, address),
        move || {
            Column(Modifier::empty(), ColumnSpec::default(), {
                let (name, detail) = (name.clone(), detail.clone());
                move || {
                    Text(name.clone(), Modifier::empty(), text_style(32.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                    Text(detail.clone(), Modifier::empty(), text_style(20.0, TEXT_COLOR, None));
                }
            });
        },
    );
}

/// What the headset shows while the Mac's user decides: the code, which the Mac shows too.
#[composable]
fn WaitingBody(code: String, host: String) {
    Text("Allow it on the Mac", Modifier::empty(), text_style(38.0, TEXT_COLOR, Some(FontWeight::BOLD)));
    Text(code, Modifier::empty(), text_style(96.0, GOOD_COLOR, Some(FontWeight::BOLD)));
    Text(
        format!("{host} shows the same code. Press Allow on the Mac only if the two codes match."),
        Modifier::empty(),
        text_style(24.0, MUTED_COLOR, None),
    );
}

/// The small buttons under the list.
#[composable]
fn AddressButtons(typing: MutableState<bool>, address: TextFieldState) {
    let shown = typing.get();
    let auto_connect = rememberMutableStateOf(settings::auto_connect_enabled);
    let forget_note = rememberMutableStateOf(|| None::<(&'static str, Color)>);
    LaunchedEffect((shown, address.text()), async move |_| forget_note.set(None));
    Row(
        Modifier::empty(),
        RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(12.0)),
        move || {
            Button(
                Modifier::empty().background(KEY_COLOR).rounded_corners(12.0).padding_symmetric(24.0, 12.0),
                ButtonSpec::default(),
                move || typing.set(!shown),
                move || {
                    Text(if shown { "Show the Macs" } else { "Enter an address" }, Modifier::empty(), text_style(22.0, MUTED_COLOR, None));
                },
            );
            ForgetHostButton(address, !shown, forget_note);
        },
    );
    if let Some((text, tone)) = forget_note.get() {
        Text(text, Modifier::empty(), text_style(20.0, tone, None));
    }
    if !shown {
        let auto_on = auto_connect.get();
        Button(
            Modifier::empty().background(if auto_on { ACCENT_COLOR } else { KEY_COLOR }).rounded_corners(12.0).padding_symmetric(24.0, 12.0),
            ButtonSpec::default(),
            move || {
                let next = !auto_on;
                auto_connect.set(next);
                settings::remember_auto_connect(next);
            },
            move || {
                Text(auto_connect_label(auto_on), Modifier::empty(), text_style(22.0, if auto_on { TEXT_COLOR } else { MUTED_COLOR }, None));
            },
        );
    }
}

/// The address of a Mac that the search does not find: a headset on USB (`127.0.0.1`) or on another
/// network. In a headset it uses the shared `KeyboardBody` and `FieldBuffer` inside this panel so
/// the client keeps one keyboard everywhere. On a phone it opens the system keyboard.
#[composable]
fn AddressEntry(address: TextFieldState, state: LinkState, drawn_keyboard: bool, typing: MutableState<bool>) {
    if drawn_keyboard {
        HeadsetAddressEntry(address, state, typing);
        return;
    }
    Text("Address of the Mac", Modifier::empty(), text_style(22.0, MUTED_COLOR, None));
    Box(
        Modifier::empty().fill_max_width().background(FIELD_COLOR).rounded_corners(14.0).padding(18.0),
        BoxSpec::default(),
        move || {
            BasicTextFieldWithOptions(
                address,
                Modifier::empty().fill_max_width(),
                BasicTextFieldOptions {
                    text_style: text_style(34.0, TEXT_COLOR, None),
                    cursor_color: TEXT_COLOR,
                    line_limits: TextFieldLineLimits::SingleLine,
                    show_keyboard_on_focus: true,
                    ..BasicTextFieldOptions::default()
                },
            );
        },
    );
    ConnectButton(state, address);
}

#[composable]
pub(crate) fn HeadsetAddressEntry(address: TextFieldState, state: LinkState, typing: MutableState<bool>) {
    let buffer = rememberMutableStateOf(|| FieldBuffer::new(address.text()));
    let current_address = address.text();
    if buffer.get_non_reactive().text() != current_address {
        let mut next = buffer.get_non_reactive();
        next.set_text(current_address);
        buffer.set(next);
    }
    let latest_state = rememberMutableStateOf(|| state.clone());
    if latest_state.get_non_reactive() != state {
        latest_state.set(state.clone());
    }
    let sink = remember(move || {
        KeySink(Rc::new(move |output| {
            let mut next = buffer.get_non_reactive();
            match next.apply(output) {
                FieldAction::Changed => {
                    let text = next.text().to_owned();
                    buffer.set(next);
                    address.edit(|buf| {
                        buf.clear();
                        buf.insert(&text);
                    });
                }
                FieldAction::Submit => toggle_connection(&latest_state.get_non_reactive(), address),
                FieldAction::Cancel => typing.set(false),
                FieldAction::None => {}
            }
        }))
    })
    .with(Clone::clone);
    Text("Address of the Mac", Modifier::empty().height(28.0), text_style(22.0, MUTED_COLOR, None));
    FieldPreview(buffer.get().with_cursor(), Modifier::empty().fill_max_width().height(60.0));
    KeyboardBody(Modifier::empty().fill_max_width().height(KEYBOARD_SIZE[1]), sink);
    Row(
        Modifier::empty(),
        RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(12.0)),
        move || {
            ConnectButton(state.clone(), address);
            Button(
                Modifier::empty().background(KEY_COLOR).rounded_corners(16.0).padding_symmetric(32.0, 20.0),
                ButtonSpec::default(),
                move || {
                    let mut next = buffer.get_non_reactive();
                    next.clear();
                    buffer.set(next);
                    address.edit(|buf| buf.clear());
                },
                move || {
                    Text("Clear", Modifier::empty(), text_style(32.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                },
            );
        },
    );
}

/// Connects to the typed address.
#[composable]
fn ConnectButton(state: LinkState, address: TextFieldState) {
    Button(
        Modifier::empty().background(ACCENT_COLOR).rounded_corners(16.0).padding_symmetric(44.0, 20.0),
        ButtonSpec::default(),
        move || toggle_connection(&state, address),
        move || {
            Text("Connect", Modifier::empty(), text_style(32.0, TEXT_COLOR, Some(FontWeight::BOLD)));
        },
    );
}

/// Ends the connection that runs or that waits for the Mac.
#[composable]
fn StopButton(state: LinkState) {
    let label = if state == LinkState::Streaming { "Disconnect" } else { "Cancel" };
    Button(
        Modifier::empty().background(STOP_COLOR).rounded_corners(16.0).padding_symmetric(44.0, 20.0),
        ButtonSpec::default(),
        move || hub().disconnect(),
        move || {
            Text(label, Modifier::empty(), text_style(32.0, TEXT_COLOR, Some(FontWeight::BOLD)));
        },
    );
}

fn forget_host_feedback(address: &str, include_usb: bool) -> (&'static str, Color) {
    if hub().forget_host_key(address, include_usb) {
        ("Forgot saved host key.", GOOD_COLOR)
    } else {
        ("No saved host key found.", MUTED_COLOR)
    }
}

/// Makes this headset forget the saved key of the typed, last attempted, or USB host.
#[composable]
fn ForgetHostButton(address: TextFieldState, include_usb: bool, feedback: MutableState<Option<(&'static str, Color)>>) {
    Button(
        Modifier::empty().background(KEY_COLOR).rounded_corners(12.0).padding_symmetric(26.0, 12.0),
        ButtonSpec::default(),
        move || feedback.set(Some(forget_host_feedback(&address.text(), include_usb))),
        move || {
            Text("Forget host key", Modifier::empty(), text_style(22.0, MUTED_COLOR, None));
        },
    );
}

/// The state of the link in words: connecting, streaming or the error.
#[composable]
fn StatusLine(state: LinkState, address: TextFieldState, path: Option<Path>) {
    let (text, color) = state_text(&state, &address.text(), path);
    Text(text, Modifier::empty(), text_style(24.0, color, None));
}

/// The path shows in the words of the Mac's Headset card.
fn state_text(state: &LinkState, address: &str, path: Option<Path>) -> (String, Color) {
    match state {
        LinkState::Idle => ("Not connected".into(), MUTED_COLOR),
        LinkState::Connecting if path == Some(Path::Usb) => ("Connecting by USB cable...".into(), WARN_COLOR),
        LinkState::Connecting => (format!("Connecting to {}...", address.trim()), WARN_COLOR),
        LinkState::Waiting { host, .. } => (format!("Waiting for {host} to allow this headset"), WARN_COLOR),
        LinkState::Streaming => (
            match path {
                Some(Path::Usb) => "Connected by USB cable",
                Some(Path::WiFi) => "Connected over Wi-Fi",
                None => "Connected",
            }
            .into(),
            GOOD_COLOR,
        ),
        LinkState::Failed(message) => (message.clone(), BAD_COLOR),
    }
}

/// The numbers of the link: rates, decoder times, loss and latency.
#[composable]
pub(crate) fn StatsPanel(snapshot: MutableState<Snapshot>, style: PanelStyle) {
    let pose = rememberMutableStateOf(|| place::start_pose("stats", side_pose(1.0)));
    let size = rememberMutableStateOf(|| place::start_size("stats", STATS_SIZE));
    let modifier = place::resizable("stats", size, STATS_SIZE);
    key(style.is_3d(), move || {
        let placed = place::movable("stats", modifier.clone(), pose.get_non_reactive(), move |event| pose.set(event.pose));
        if style.is_3d() {
            SpatialHologram(placed, true, style.colors(), HologramStage::NONE, move || {
                let hovered = hover::hover_modifier(hover::STATS);
                StatsHologramBody(snapshot, Modifier::empty().fill_max_size().then(hovered), style);
            });
        } else {
            SpatialPanel(placed, move || {
                let hovered = hover::hover_modifier(hover::STATS);
                StatsBody(snapshot, Modifier::empty().fill_max_size().then(hovered));
            });
        }
    });
}

/// The hologram form of the stats panel (#111).
#[composable]
fn StatsHologramBody(snapshot: MutableState<Snapshot>, modifier: Modifier, style: PanelStyle) {
    let snap = snapshot.get();
    let lines = stat_lines(&snap);
    let words = style.words();
    Column(
        modifier.padding(36.0),
        ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(14.0)),
        move || {
            TitleBand("Stream".into(), 64.0, words);
            for (label, value, color) in lines.clone() {
                Row(
                    Modifier::empty().fill_max_width(),
                    RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(16.0)),
                    move || {
                        let value = value.clone();
                        Box(Modifier::empty().width(170.0), BoxSpec::default(), move || {
                            Label(words, label.into(), text_style(22.0, MUTED_COLOR, None));
                        });
                        Box(Modifier::empty().weight(1.0), BoxSpec::default(), move || {
                            Label(words, value.clone(), text_style(22.0, color, None));
                        });
                    },
                );
            }
        },
    );
}

/// The content of the stats panel. `modifier` gives its size.
#[composable]
fn StatsBody(snapshot: MutableState<Snapshot>, modifier: Modifier) {
    let snap = snapshot.get();
    let lines = stat_lines(&snap);
    Column(
        modifier.background(PANEL_COLOR).rounded_corners(24.0).padding(36.0),
        ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(14.0)),
        move || {
            Text("Stream", Modifier::empty(), text_style(44.0, TEXT_COLOR, Some(FontWeight::BOLD)));
            for (label, value, color) in lines.clone() {
                StatLine(label, value, color);
            }
        },
    );
}

#[composable]
fn StatLine(label: &'static str, value: String, color: Color) {
    Row(
        Modifier::empty().fill_max_width(),
        RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(16.0)),
        move || {
            Text(label, Modifier::empty().width(170.0), text_style(22.0, MUTED_COLOR, None));
            Text(value.clone(), Modifier::empty().weight(1.0), text_style(22.0, color, None));
        },
    );
}

fn level_color(level: crate::stats_lines::Level) -> Color {
    match level {
        crate::stats_lines::Level::Normal => TEXT_COLOR,
        crate::stats_lines::Level::Muted => MUTED_COLOR,
        crate::stats_lines::Level::Good => GOOD_COLOR,
        crate::stats_lines::Level::Warn => WARN_COLOR,
        crate::stats_lines::Level::Bad => BAD_COLOR,
    }
}

/// The lines of the stats panel: a label, a value and the value's color.
fn stat_lines(snap: &Snapshot) -> Vec<(&'static str, String, Color)> {
    let (link, link_color) = state_text(&snap.state, "the host", snap.path);
    let mut lines = vec![("Link", link, link_color)];
    let extra: Vec<(&'static str, String)> = displays().stat_lines().into_iter().chain(crate::audio::stat_lines()).collect();
    let counter_lines = crate::stats_lines::counter_lines(snap, hub().device(), &extra);
    // Keep Focus right below Link (before Stream), matching the existing panel layout.
    let mut counter_iter = counter_lines.into_iter().peekable();
    if counter_iter.peek().is_some_and(|(label, _, _)| *label == "Focus") {
        let (label, value, level) = counter_iter.next().unwrap();
        lines.push((label, value, level_color(level)));
    }
    if let Some(stream) = &snap.stream {
        let is_eac = stream.codec.eq_ignore_ascii_case("eac");
        let media = match (is_eac, stream.udp) {
            (true, true) => "hybrid USB",
            (false, true) => "UDP",
            (_, false) => "TCP",
        };
        let target = if is_eac { String::new() } else { format!(", {:.0} Mbps target", stream.target_mbps) };
        lines.push((
            "Stream",
            format!(
                "{}x{} per eye{}, {} at {} Hz, {media} media{target}",
                stream.eye[0],
                stream.eye[1],
                if stream.foveated { format!(", foveated into frames of {}x{}", stream.picture[0], stream.picture[1]) } else { String::new() },
                stream.codec,
                stream.refresh_hz
            ),
            TEXT_COLOR,
        ));
    }
    for (label, value, level) in counter_iter {
        lines.push((label, value, level_color(level)));
    }
    lines
}
