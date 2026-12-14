//! The console as a Cranpose panel: the games to play and the main settings, over the host's
//! menu (see `console.rs`). The Console row of the hand menu shows or hides it, and so does a button
//! that the mapping gives the console. A press on a button
//! sends the request to the host.
//!
//! Each opening of the console puts it in front of the head, in a `FollowingSubspace` of its own
//! that the panel's composition creates. The panel starts below and ahead of the head, tilted up like
//! a desk console. The user can carry it with a controller. The pose of the last carry is relative to
//! that subspace's origin, so the next opening puts the console at the same place relative to the
//! head.

use crate::{
    console::{self, edit_layout, size, FieldEdit, Pending, Press, Shown, View},
    field_edit::{FieldAction, FieldBuffer},
    hub::{hub, LinkState},
    keyboard_panel::{FieldPreview, KeySink, KeyboardBody},
    page_model::{self, Key, Line, Local, Look, Name, Row, LABEL},
    place, settings,
    tracking::Read,
    ui::{text_style, ACCENT_COLOR, GOOD_COLOR, KEY_COLOR, MUTED_COLOR, PANEL_COLOR, STOP_COLOR, TEXT_COLOR, WARN_COLOR},
};
use cranvr_common::menu::{Request, Tone};
use cranpose::prelude::*;
use cranpose::text::FontWeight;
use cranpose_xr::{FollowMode, FollowTarget, TrackedDimensions, FollowingSubspace, Hand, Pose, SpatialPanel, SubspaceModifier, Vibration};
use cranvr_common::controls::{Control, Controls, Hand as ControlHand, MenuHand, ModelsInGame};
use cranvr_proto::wire::Nanos;
use std::{
    rc::Rc,
    time::{Duration, Instant},
};

/// The face of the key that a page is for, such as Play
const PRIMARY_COLOR: Color = Color(0.2, 0.5, 0.33, 1.0);
/// The width of an input's name on the Controls page, and of the buttons that step through its actions
const CONTROL_LABEL: f32 = 210.0;
const STEP: f32 = 48.0;

/// Where the console starts, relative to the origin of its subspace, which lies 1 m ahead of the
/// head: 0.6 m ahead of the head and 0.4 m below it, tilted up toward it by 34 degrees. The offset
/// is in dp, a millimeter each.
const START_OFFSET: [f32; 3] = [0.0, -400.0, 400.0];
const START_TILT_DEGREES: f32 = 34.0;

/// Gives the buttons of the controllers one frame of the headset (see `controls.rs`). A button that
/// the mapping gives the console opens it here. The frame loop calls it. A headset action that fires
/// gives the hand that fired it a click, so the user knows that the press took.
pub fn on_frame(read: &Read, now: Nanos) {
    let input = read.frame.as_ref().map_or_else(Default::default, |frame| frame.input);
    #[cfg(all(feature = "scripted-hand", target_os = "android"))]
    {
        crate::scripted::note_input(&input);
        if let Some(frame) = &read.frame {
            crate::scripted::note_poses(frame);
        }
    }
    for fire in hub().controls_frame(&input, now) {
        if let Some(haptics) = hub().headset().and_then(|headset| headset.haptics) {
            let hand = match fire.hand {
                ControlHand::Left => Hand::Left,
                ControlHand::Right => Hand::Right,
            };
            haptics.vibrate(hand, Vibration::new(0.4, Duration::from_millis(40)));
        }
    }
}

/// Where the console starts in its subspace: the place of the user's last carry, else the default.
/// The launch argument `console_place=ahead` puts the default a meter straight ahead of the head and
/// upright, for a capture that shows the whole page.
pub fn start_place() -> Pose {
    let default = if crate::launch::args().string("console_place") == Some("ahead") {
        Pose::IDENTITY
    } else {
        SubspaceModifier::new().offset(START_OFFSET[0], START_OFFSET[1], START_OFFSET[2]).rotate(-START_TILT_DEGREES, 0.0, 0.0).pose()
    };
    place::start_pose("console", default)
}

/// The console, while it is open.
#[composable]
pub fn ConsolePanel(view: MutableState<View>, link_state: MutableState<LinkState>) {
    let view = view.get();
    let state = link_state.get();
    if view.open {
        // The subspace leaves the composition with the console, so the next opening snaps it to the
        // head again
        FollowingSubspace(FollowTarget::View(FollowMode::Snap(TrackedDimensions::TranslationAndYaw)), move || OpenConsole(view.clone(), state.clone()));
    }
}

#[composable]
fn OpenConsole(view: View, state: LinkState) {
    // The request to the Mac that runs, from its press until the menu shows its result
    let pending = rememberMutableStateOf(|| None::<Pending>);
    let page = rememberMutableStateOf(|| {
        console::take_page_request()
            .or_else(|| settings::controls_page_on_launch().map(Shown::Controls))
            .or_else(|| settings::console_page_on_launch().map(Shown::Host))
            .unwrap_or_default()
    });
    // The time moves a request that runs to "no answer" or to its end: a tick composes the rows
    // again while one runs
    let tick = rememberMutableStateOf(|| 0u32);
    // A press on a page's button in the hand menu while the console is open turns the page
    LaunchedEffect((), async move |_| loop {
        if let Some(shown) = console::take_page_request() {
            page.set(shown);
        }
        if pending.get_non_reactive().is_some() {
            tick.set(tick.get_non_reactive().wrapping_add(1));
        }
        delay(Duration::from_millis(250)).await;
    });
    let _ = tick.get();
    let now = Instant::now();
    // Clear a finished request so a later menu update cannot resurrect it and the 250 ms tick stops
    if let Some(menu) = view.menu.as_ref() {
        if pending.get_non_reactive().as_ref().is_some_and(|p| p.progress(menu, now) == crate::console::Progress::Done) {
            pending.set(None);
        }
    }
    let shown = page.get();
    let local = Local { link: matches!(state, LinkState::Streaming | LinkState::Connecting), interface: view.interface };
    let no_menu = match state {
        LinkState::Streaming => "The host offers no menu. Start the cranvr app on the Mac.",
        _ => "Not connected to a host.",
    };
    let rows = match &shown {
        Shown::Controls(_) | Shown::Edit(_) => Vec::new(),
        _ => page_model::console_rows(view.menu.as_ref(), &shown, local, no_menu, pending.get().as_ref(), now),
    };
    let missing_menu_button = view.controls_editable && !view.controls.has_menu_button();
    let (width, height) = match &shown {
        Shown::Controls(_) => (size::WIDTH, console::controls_height(missing_menu_button)),
        Shown::Edit(_) => (edit_layout::WIDTH, edit_layout::HEIGHT),
        _ => (size::WIDTH, page_model::height(&rows)),
    };
    // The log says each page that shows, with its size, so a test reads what the console drew
    let said = match &shown {
        Shown::Main => "the main page".to_string(),
        Shown::Host(id) => format!("the page {id}"),
        Shown::Controls(hand) => format!("the controls of the {}", hand.label()),
        Shown::Edit(edit) => format!("editing {}", edit.label),
    };
    let keys = rows.iter().map(|row| match &row.line {
        Line::Keys { keys, .. } => keys.len(),
        _ => 0,
    });
    let summary = format!("{said}: {} rows, {} keys, {height:.0} dp tall", rows.len(), keys.sum::<usize>());
    LaunchedEffect(said, async move |_| log::info!("the console shows {summary}"));
    let start = remember(start_place).with(|pose: &Pose| *pose);
    let modifier = SubspaceModifier::new().size(width, height).layer_priority(crate::panel_layout::layer_rank::TEXT);
    let (controls, editable) = (view.controls, view.controls_editable);
    let notice = view.menu.as_ref().and_then(|menu| menu.notice.clone());
    // The 3D form draws every page as a hologram. The Controls and field editor pages keep their flat form.
    if view.interface.is_3d() && !matches!(shown, Shown::Controls(_) | Shown::Edit(_)) {
        let looks = (view.theme, crate::hologram_ui::Words::of(view.room));
        crate::hologram_ui::HologramConsole(place::movable("console", modifier, start, |_| {}), rows, page, (pending, notice), looks);
        return;
    }
    SpatialPanel(place::movable("console", modifier, start, |_| {}), move || {
        // The pointer over the console holds the pointing hand back from the game (see `hold.rs`)
        let hovered = crate::hover::hover_modifier(crate::hover::CONSOLE);
        let shown = shown.clone();
        let rows = rows.clone();
        let notice = notice.clone();
        if let Shown::Edit(edit) = shown {
            FieldEditor(edit, hovered, page, pending, notice);
            return;
        }
        Column(
            Modifier::empty().fill_max_size().then(hovered).background(PANEL_COLOR).rounded_corners(24.0).padding(size::PADDING),
            ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(size::GAP)),
            move || match &shown {
                Shown::Controls(hand) => ControlsPage(page, *hand, controls, editable),
                _ => {
                    for row in rows.clone() {
                        RowView(row, page, pending, notice.clone());
                    }
                }
            },
        );
    });
}

pub(crate) fn bold(size: f32) -> TextStyle {
    text_style(size, TEXT_COLOR, Some(FontWeight::BOLD))
}

pub(crate) fn tone_color(tone: Tone) -> Color {
    match tone {
        Tone::Normal => TEXT_COLOR,
        Tone::Muted => MUTED_COLOR,
        Tone::Good => GOOD_COLOR,
        Tone::Warn => WARN_COLOR,
    }
}

/// The name at the start of a row of keys: a setting's label, or a title with its detail. It gives
/// the width of each key after a title, which stand at the row's end.
#[composable]
pub fn RowName(name: &Name) -> Option<f32> {
    match name {
        Name::None => None,
        Name::Setting(label) => {
            Text(label.clone(), Modifier::empty().width(LABEL).padding_symmetric(0.0, 8.0), text_style(22.0, TEXT_COLOR, None));
            None
        }
        Name::Title { title, detail, width } => {
            let (title, detail) = (title.clone(), detail.clone());
            Column(Modifier::empty().weight(1.0), ColumnSpec::default(), move || {
                Text(title.clone(), Modifier::empty(), text_style(22.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                if !detail.is_empty() {
                    Text(detail.clone(), Modifier::empty(), text_style(18.0, MUTED_COLOR, None));
                }
            });
            Some(*width)
        }
    }
}

/// One row of the console, as `page_model.rs` lays it out.
#[composable]
fn RowView(row: Row, page: MutableState<Shown>, pending: MutableState<Option<Pending>>, notice: Option<String>) {
    let height = row.height;
    match row.line {
        Line::Title { text, status } => {
            Row(Modifier::empty().fill_max_width().height(height), RowSpec::default(), move || {
                Text(text.clone(), Modifier::empty().weight(1.0), bold(34.0));
                if !status.is_empty() {
                    Text(status.clone(), Modifier::empty(), text_style(22.0, MUTED_COLOR, None));
                }
            });
        }
        // Only a hologram draws its title beside an emblem and a name over objects
        Line::Header { text, .. } => {
            Text(text, Modifier::empty().height(height), bold(34.0));
        }
        Line::Label(text) => {
            Text(text, Modifier::empty().fill_max_width().height(height), text_style(22.0, TEXT_COLOR, None));
        }
        Line::Heading(text) => {
            Text(text, Modifier::empty().height(height), text_style(26.0, MUTED_COLOR, Some(FontWeight::BOLD)));
        }
        Line::Text { text, tone } => {
            Text(text, Modifier::empty().fill_max_width().height(height), text_style(22.0, tone_color(tone), None));
        }
        Line::Keys { name, keys, .. } => {
            Row(
                Modifier::empty().fill_max_width().height(height),
                RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(size::GAP)),
                move || {
                    let width = RowName(&name);
                    for key in keys.clone() {
                        KeyView(key, width, page, pending, notice.clone());
                    }
                },
            );
        }
    }
}

/// A key of a row: its width is `width`, or a share of the row.
#[composable]
fn KeyView(key: Key, width: Option<f32>, page: MutableState<Shown>, pending: MutableState<Option<Pending>>, notice: Option<String>) {
    let color = match key.look {
        Look::Normal => KEY_COLOR,
        Look::Selected => ACCENT_COLOR,
        Look::Primary => PRIMARY_COLOR,
        Look::Danger => STOP_COLOR,
    };
    let modifier = Modifier::empty().height(size::BUTTON).background(color).rounded_corners(12.0);
    let modifier = match width {
        Some(width) => modifier.width(width),
        None => modifier.weight(1.0),
    };
    let press = key.press.clone();
    Button(
        modifier,
        ButtonSpec::default(),
        move || run(&press, page, pending, notice.clone()),
        move || {
            Text(key.label.clone(), Modifier::empty(), bold(20.0));
        },
    );
}

/// Does what a key says: asks the host, opens a page or changes a setting of the client. A request
/// to the host shows on its key until the menu shows its result.
pub(crate) fn run(press: &Press, page: MutableState<Shown>, pending: MutableState<Option<Pending>>, notice: Option<String>) {
    match press {
        Press::Host(request) => {
            if matches!(request, Request::Run { .. })
                && pending.with(|active| active.as_ref().is_some_and(|p| p.is(request) && p.elapsed(Instant::now()) < crate::console::ECHO_TIME))
            {
                return;
            }
            pending.set(Some(Pending::new(request.clone(), notice, Instant::now())));
            hub().send_request(request);
        }
        Press::None => {}
        Press::Open(id) => page.set(Shown::Host(id.clone())),
        Press::Edit(edit) => page.set(Shown::Edit(edit.clone())),
        Press::Back => page.set(Shown::Main),
        Press::Close => hub().close_console(),
        Press::Controls => page.set(Shown::Controls(ControlHand::Right)),
        Press::Disconnect => hub().disconnect(),
        Press::Exit => exit_app(),
    }
}

/// Callback pair for `FieldEditorBody`, wrapped for `PartialEq` stability across recompositions.
#[derive(Clone)]
pub(crate) struct EditCallbacks {
    pub(crate) save: Rc<dyn Fn(String)>,
    pub(crate) cancel: Rc<dyn Fn()>,
}

impl PartialEq for EditCallbacks {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.save, &other.save) && Rc::ptr_eq(&self.cancel, &other.cancel)
    }
}

/// Center of the Clear button inside `Shown::Edit`, in dp from the console's top-left corner.
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
pub(crate) fn edit_clear_point() -> [f32; 2] {
    let w = (edit_layout::KEYBOARD[0] - 2.0 * edit_layout::GAP) / 3.0;
    let x = edit_layout::PADDING + w + edit_layout::GAP + w / 2.0;
    let y = edit_layout::PADDING + edit_layout::TITLE + edit_layout::GAP + edit_layout::PREVIEW + edit_layout::GAP + edit_layout::ACTIONS / 2.0;
    [x, y]
}

/// Center of keyboard key `(row, col)` inside `Shown::Edit`, in dp from the console's top-left corner.
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
pub(crate) fn edit_key_point(rows: [&[crate::mac_keyboard::KeySpec]; 5], row: usize, col: usize) -> Option<[f32; 2]> {
    let [kx, ky] = crate::keyboard_panel::key_center(rows, row, col, edit_layout::KEYBOARD)?;
    Some([edit_layout::PADDING + kx, edit_layout::KEYBOARD_TOP + ky])
}

/// Default test value for each typed field during `scripted_pointer=fields`.
/// Keeps the 4-field game walk under Horizon OS's ~26 s USB reset window while exercising
/// backslash, space, shift, colon, equals, digits and letters.
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
pub(crate) fn field_test_value(id: &str) -> Option<&'static str> {
    Some(match id {
        "game.dll_overrides" => "d3d9=n",
        "game.steam_app_id" => "620",
        "game.env" => "a=1",
        "game.args" => r"C:\My Mod",
        "game.vulkan_args" => "+gfx_strAPI VLK",
        "game.direct3d_args" => "-force-d3d11",
        "wine.dll_overrides" => "d3d9=n",
        "wine.env" => "a=1",
        _ => return None,
    })
}

/// Which console panel size applies to a planned `scripted_pointer=fields` tap.
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FieldWalkSurface {
    Console { height: f32 },
    Edit,
}

/// One controller tap in a `scripted_pointer=fields` walk.
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FieldWalkTap {
    pub(crate) surface: FieldWalkSurface,
    pub(crate) point: [f32; 2],
    pub(crate) pause_before_ms: u64,
    pub(crate) settle_ms: u64,
    pub(crate) pull_ms: u64,
    pub(crate) rest_ms: u64,
}

/// One field edited by a planned `scripted_pointer=fields` walk.
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FieldWalkTarget {
    pub(crate) id: String,
    pub(crate) subject: Option<String>,
    pub(crate) previous: String,
    pub(crate) value: String,
    pub(crate) edit_point: [f32; 2],
    pub(crate) page_height: f32,
}

/// Complete single-controller tap plan for `scripted_pointer=fields`.
/// Cranpose allows one `ScriptedController` per hand per process, so opening the page and editing
/// every requested field must share a single timeline.
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
#[derive(Clone, Debug)]
pub(crate) struct FieldWalkPlan {
    pub(crate) open_point: Option<([f32; 2], f32)>,
    pub(crate) targets: Vec<FieldWalkTarget>,
    pub(crate) taps: Vec<FieldWalkTap>,
    pub(crate) total_ms: u64,
}

#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
fn set_simulated_field(menu: &mut console::Menu, page_id: &str, id: &str, subject: Option<&str>, value: &str) {
    let pages = std::sync::Arc::make_mut(&mut menu.pages);
    if let Some(page) = pages.iter_mut().find(|page| page.id == page_id) {
        if let Some(cranvr_common::menu::Item::Field(field)) = page.items.iter_mut().find(|item| match item {
            cranvr_common::menu::Item::Field(field) => field.id == id && field.subject.as_deref() == subject,
            _ => false,
        }) {
            field.value = value.to_owned();
        }
    }
}

/// Plans all taps for `scripted_pointer=fields` into one contiguous timeline, advancing a simulated
/// menu after each field so subsequent `Edit` coordinates reflect `DETAIL_EXTRA` row growth.
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
pub(crate) fn plan_fields_walk(
    menu: &console::Menu,
    page_id: &str,
    open_from_main: bool,
    wanted: &[String],
    local: Local,
) -> Option<FieldWalkPlan> {
    use crate::mac_keyboard::{find_special, plan_typing, KeyboardState};
    use cranvr_common::menu::Item;
    use cranvr_proto::message::KeyCode;

    let now = Instant::now();
    let mut taps = Vec::new();
    let mut open_point = None;
    let push_tap = |taps: &mut Vec<FieldWalkTap>, tap: FieldWalkTap, total_ms: &mut u64| {
        *total_ms += tap.pause_before_ms + 1 + tap.settle_ms + tap.pull_ms + tap.rest_ms;
        taps.push(tap);
    };
    let mut total_ms = 0u64;

    if open_from_main {
        let rows = page_model::console_rows(Some(menu), &Shown::Main, local, "", None, now);
        let (row, key) = page_model::find_key(&rows, &Press::Open(page_id.to_owned()))?;
        let point = page_model::key_point(&rows, row, key)?;
        let height = page_model::height(&rows);
        open_point = Some((point, height));
        push_tap(
            &mut taps,
            FieldWalkTap {
                surface: FieldWalkSurface::Console { height },
                point,
                pause_before_ms: 300,
                settle_ms: 400,
                pull_ms: 120,
                rest_ms: 120,
            },
            &mut total_ms,
        );
    }

    let page = menu.page(page_id)?;
    let requested: Vec<(String, Option<String>, String)> = page
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Field(field) if wanted.contains(&field.id) => {
                let value = field_test_value(&field.id)?;
                Some((field.id.clone(), field.subject.clone(), value.to_owned()))
            }
            _ => None,
        })
        .collect();
    if requested.is_empty() {
        return None;
    }

    let mut simulated = menu.clone();
    let mut targets = Vec::with_capacity(requested.len());
    for (index, (id, subject, target_value)) in requested.into_iter().enumerate() {
        let previous = simulated
            .page(page_id)
            .and_then(|p| p.find(&id, subject.as_deref()))
            .and_then(Item::value)
            .unwrap_or("")
            .to_owned();
        let rows = page_model::console_rows(Some(&simulated), &Shown::Host(page_id.to_owned()), local, "", None, now);
        let page_height = page_model::height(&rows);
        let Some((row, key)) = page_model::find_field_edit(&rows, &id, subject.as_deref()) else {
            continue;
        };
        let Some(edit_point) = page_model::key_point(&rows, row, key) else {
            continue;
        };
        let Some(steps) = plan_typing(&target_value) else {
            continue;
        };
        // After a prior field's Return, give the Mac host one menu-poll cycle (~1.0 s + 150 ms)
        // to echo vr-menu.json so row heights match `simulated` before aiming at the next Edit.
        let pause_before_edit = if index == 0 { 300 } else { 1300 };
        push_tap(
            &mut taps,
            FieldWalkTap {
                surface: FieldWalkSurface::Console { height: page_height },
                point: edit_point,
                pause_before_ms: pause_before_edit,
                settle_ms: 350,
                pull_ms: 120,
                rest_ms: 120,
            },
            &mut total_ms,
        );

        let mut first_in_edit = true;
        if !previous.is_empty() {
            push_tap(
                &mut taps,
                FieldWalkTap {
                    surface: FieldWalkSurface::Edit,
                    point: edit_clear_point(),
                    pause_before_ms: 200,
                    settle_ms: 250,
                    pull_ms: 100,
                    rest_ms: 100,
                },
                &mut total_ms,
            );
            first_in_edit = false;
        }
        let mut keyboard = KeyboardState::default();
        for (r, c) in steps {
            if let Some(point) = edit_key_point(keyboard.rows(), r, c) {
                push_tap(
                    &mut taps,
                    FieldWalkTap {
                        surface: FieldWalkSurface::Edit,
                        point,
                        pause_before_ms: if first_in_edit { 200 } else { 0 },
                        settle_ms: 220,
                        pull_ms: 100,
                        rest_ms: 100,
                    },
                    &mut total_ms,
                );
                first_in_edit = false;
            }
            let spec = keyboard.rows()[r][c];
            keyboard.press(spec);
        }
        if let Some((rr, rc)) = find_special(keyboard.rows(), KeyCode::Return) {
            if let Some(point) = edit_key_point(keyboard.rows(), rr, rc) {
                push_tap(
                    &mut taps,
                    FieldWalkTap {
                        surface: FieldWalkSurface::Edit,
                        point,
                        pause_before_ms: if first_in_edit { 200 } else { 0 },
                        settle_ms: 250,
                        pull_ms: 100,
                        rest_ms: 100,
                    },
                    &mut total_ms,
                );
            }
        }
        set_simulated_field(&mut simulated, page_id, &id, subject.as_deref(), &target_value);
        targets.push(FieldWalkTarget { id, subject, previous, value: target_value, edit_point, page_height });
    }
    if targets.is_empty() {
        return None;
    }
    Some(FieldWalkPlan { open_point, targets, taps, total_ms })
}

/// Console screen for editing one typed field of a host page using the shared keyboard.
#[composable]
fn FieldEditor(edit: FieldEdit, hovered: Modifier, page: MutableState<Shown>, pending: MutableState<Option<Pending>>, notice: Option<String>) {
    let active = rememberMutableStateOf(|| (edit.clone(), notice.clone()));
    if active.get_non_reactive().0 != edit || active.get_non_reactive().1 != notice {
        active.set((edit.clone(), notice.clone()));
    }
    let callbacks = remember(move || {
        let save = Rc::new(move |value: String| {
            let (current, current_notice) = active.get_non_reactive();
            let trimmed = value.trim().to_owned();
            let request = Request::Set { id: current.id.clone(), subject: current.subject.clone(), value: trimmed };
            pending.set(Some(Pending::new(request.clone(), current_notice, Instant::now())));
            hub().send_request(&request);
            page.set(current.return_shown());
        });
        let cancel = Rc::new(move || {
            let (current, _) = active.get_non_reactive();
            page.set(current.return_shown());
        });
        EditCallbacks { save, cancel }
    })
    .with(Clone::clone);
    FieldEditorBody((edit.id, edit.subject), edit.label, edit.value, hovered, callbacks);
}

#[composable]
pub(crate) fn FieldEditorBody(field_key: (String, Option<String>), label: String, initial: String, extra: Modifier, callbacks: EditCallbacks) {
    let buffer = rememberMutableStateOf(|| FieldBuffer::new(initial.clone()));
    let shown_key = rememberMutableStateOf(|| field_key.clone());
    if shown_key.get_non_reactive() != field_key {
        buffer.set(FieldBuffer::new(initial));
        shown_key.set(field_key);
    }
    let preview = buffer.get().with_cursor();
    let sink = remember({
        let callbacks = callbacks.clone();
        move || {
            KeySink(Rc::new(move |output| {
                let mut next = buffer.get_non_reactive();
                match next.apply(output) {
                    FieldAction::Changed => buffer.set(next),
                    FieldAction::Submit => (callbacks.save)(next.text().to_owned()),
                    FieldAction::Cancel => (callbacks.cancel)(),
                    FieldAction::None => {}
                }
            }))
        }
    })
    .with(Clone::clone);
    Column(
        Modifier::empty().fill_max_size().then(extra).background(PANEL_COLOR).rounded_corners(24.0).padding(edit_layout::PADDING),
        ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(edit_layout::GAP)),
        move || {
            Text(label.clone(), Modifier::empty().fill_max_width().height(edit_layout::TITLE), bold(28.0));
            FieldPreview(preview.clone(), Modifier::empty().fill_max_width().height(edit_layout::PREVIEW));
            let callbacks = callbacks.clone();
            Row(
                Modifier::empty().fill_max_width().height(edit_layout::ACTIONS),
                RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(edit_layout::GAP)),
                move || {
                    let save = Rc::clone(&callbacks.save);
                    Button(
                        Modifier::empty().weight(1.0).fill_max_height().background(PRIMARY_COLOR).rounded_corners(12.0),
                        ButtonSpec::default(),
                        move || save(buffer.get_non_reactive().text().to_owned()),
                        move || {
                            Text("Save", Modifier::empty(), bold(20.0));
                        },
                    );
                    Button(
                        Modifier::empty().weight(1.0).fill_max_height().background(KEY_COLOR).rounded_corners(12.0),
                        ButtonSpec::default(),
                        move || {
                            let mut next = buffer.get_non_reactive();
                            next.clear();
                            buffer.set(next);
                        },
                        move || {
                            Text("Clear", Modifier::empty(), bold(20.0));
                        },
                    );
                    let cancel = Rc::clone(&callbacks.cancel);
                    Button(
                        Modifier::empty().weight(1.0).fill_max_height().background(KEY_COLOR).rounded_corners(12.0),
                        ButtonSpec::default(),
                        move || cancel(),
                        move || {
                            Text("Cancel", Modifier::empty(), bold(20.0));
                        },
                    );
                },
            );
            KeyboardBody(Modifier::empty().fill_max_width().height(edit_layout::KEYBOARD[1]), sink.clone());
        },
    );
}

/// The hand that carries the hand menu while both controllers are tracked. The Mac keeps the choice
/// with the controls.
#[composable]
fn MenuHandSetting(current: MenuHand, editable: bool) {
    Text("Hand menu with two controllers", Modifier::empty().height(size::TEXT), text_style(22.0, TEXT_COLOR, None));
    if !editable {
        Text(current.label(), Modifier::empty().height(size::BUTTON).padding_symmetric(0.0, 8.0), bold(20.0));
        return;
    }
    Row(
        Modifier::empty().fill_max_width(),
        RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(size::GAP)),
        move || {
            for choice in MenuHand::ALL {
                let color = if choice == current { ACCENT_COLOR } else { KEY_COLOR };
                Button(
                    Modifier::empty().height(size::BUTTON).background(color).rounded_corners(12.0).weight(1.0),
                    ButtonSpec::default(),
                    move || hub().choose_menu_hand(choice),
                    move || {
                        Text(choice.label(), Modifier::empty(), bold(18.0));
                    },
                );
            }
        },
    );
}

/// When the controllers' models show in a game. The Mac keeps the choice with the controls. The
/// long middle choice takes the most room.
#[composable]
fn ModelsSetting(current: ModelsInGame, editable: bool) {
    Text("Controller models during a game", Modifier::empty().height(size::TEXT), text_style(22.0, TEXT_COLOR, None));
    if !editable {
        Text(current.label(), Modifier::empty().height(size::BUTTON).padding_symmetric(0.0, 8.0), bold(20.0));
        return;
    }
    Row(
        Modifier::empty().fill_max_width(),
        RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(size::GAP)),
        move || {
            for choice in ModelsInGame::ALL {
                let share = if choice == ModelsInGame::WhilePointing { 3.0 } else { 1.0 };
                let color = if choice == current { ACCENT_COLOR } else { KEY_COLOR };
                Button(
                    Modifier::empty().height(size::BUTTON).background(color).rounded_corners(12.0).weight(share),
                    ButtonSpec::default(),
                    move || hub().choose_models(choice),
                    move || {
                        Text(choice.label(), Modifier::empty(), bold(18.0));
                    },
                );
            }
        },
    );
}

/// The page for the buttons of the controllers: the two controllers as tabs, and for each input of
/// the shown controller the action that it does, with a button on each side that picks the previous
/// or the next action. The Mac's app keeps the mapping, so a change goes to it. Without a link the
/// page shows the mapping that the headset kept and changes nothing.
#[composable]
fn ControlsPage(page: MutableState<Shown>, hand: ControlHand, controls: Controls, editable: bool) {
    Text("Controls", Modifier::empty().height(size::TITLE), bold(34.0));
    Row(
        Modifier::empty().fill_max_width(),
        RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(size::GAP)),
        move || {
            for tab in ControlHand::BOTH {
                Button(
                    Modifier::empty().height(size::BUTTON).background(if tab == hand { ACCENT_COLOR } else { KEY_COLOR }).rounded_corners(12.0).weight(1.0),
                    ButtonSpec::default(),
                    move || page.set(Shown::Controls(tab)),
                    move || {
                        Text(tab.label(), Modifier::empty(), bold(22.0));
                    },
                );
            }
        },
    );
    if editable && !controls.has_menu_button() {
        Text("No button opens the hand menu.", Modifier::empty().height(size::TEXT), text_style(20.0, WARN_COLOR, None));
        Button(
            Modifier::empty().fill_max_width().height(size::BUTTON).background(PRIMARY_COLOR).rounded_corners(12.0),
            ButtonSpec::default(),
            || hub().restore_menu_buttons(),
            || {
                Text("Put Open the menu on Left Menu and B", Modifier::empty(), bold(20.0));
            },
        );
    }
    for control in Control::ALL {
        ControlRow(hand, control, controls, editable);
    }
    MenuHandSetting(controls.menu_hand, editable);
    ModelsSetting(controls.models_in_game, editable);
    let (first, second) = if editable {
        ("A game still gets every button.", "A mouse action works on the Mac's desktop.")
    } else {
        ("Connect to the Mac to change the buttons.", "A game still gets every button.")
    };
    Text(first, Modifier::empty().height(size::TEXT), text_style(20.0, MUTED_COLOR, None));
    Text(second, Modifier::empty().height(size::TEXT), text_style(20.0, MUTED_COLOR, None));
    Row(
        Modifier::empty().fill_max_width(),
        RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(size::GAP)),
        move || {
            if editable {
                Button(
                    Modifier::empty().height(size::BUTTON).background(KEY_COLOR).rounded_corners(12.0).weight(1.0),
                    ButtonSpec::default(),
                    || hub().reset_controls(),
                    || {
                        Text("Standard", Modifier::empty(), bold(22.0));
                    },
                );
            }
            Button(
                Modifier::empty().height(size::BUTTON).background(KEY_COLOR).rounded_corners(12.0).weight(1.0),
                ButtonSpec::default(),
                move || page.set(Shown::Main),
                || {
                    Text("Back", Modifier::empty(), bold(22.0));
                },
            );
        },
    );
}

/// One input of a controller with the action that it does. The right controller has no menu button:
/// its row says so and keeps the row's height, so the page does not change its size with the tab.
#[composable]
fn ControlRow(hand: ControlHand, control: Control, controls: Controls, editable: bool) {
    let action = controls.action(hand, control);
    let exists = control.exists(hand);
    Row(
        Modifier::empty().fill_max_width().height(size::BUTTON),
        RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(size::GAP)),
        move || {
            Text(control.label(hand), Modifier::empty().width(CONTROL_LABEL).padding_symmetric(0.0, 8.0), text_style(20.0, TEXT_COLOR, None));
            if !exists {
                Text("This controller has none", Modifier::empty().weight(1.0).padding_symmetric(0.0, 8.0), text_style(20.0, MUTED_COLOR, None));
            } else if editable {
                Button(
                    Modifier::empty().width(STEP).height(size::BUTTON).background(KEY_COLOR).rounded_corners(12.0),
                    ButtonSpec::default(),
                    move || hub().step_control(hand, control, -1),
                    || {
                        Text("<", Modifier::empty(), bold(22.0));
                    },
                );
                Text(action.label(), Modifier::empty().weight(1.0).padding_symmetric(0.0, 8.0), bold(20.0));
                Button(
                    Modifier::empty().width(STEP).height(size::BUTTON).background(KEY_COLOR).rounded_corners(12.0),
                    ButtonSpec::default(),
                    move || hub().step_control(hand, control, 1),
                    || {
                        Text(">", Modifier::empty(), bold(22.0));
                    },
                );
            } else {
                Text(action.label(), Modifier::empty().weight(1.0).padding_symmetric(0.0, 8.0), bold(20.0));
            }
        },
    );
}

/// Ends the link, then closes the app. The hub outlives the activity, so a link that stayed open
/// would go on sending the headset's tracking to the host.
fn exit_app() {
    hub().disconnect();
    cranpose::request_exit();
}

#[cfg(test)]
#[path = "tests/console_panel.rs"]
mod tests;
