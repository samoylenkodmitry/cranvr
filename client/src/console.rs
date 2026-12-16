//! The console: the menu that the host offers in the headset (the pages of settings and actions of
//! `cranvr_common::menu`), the requests that the user sends back, and the rules for when the console
//! shows and where.
//!
//! The cranvr app on the Mac writes the pages into `vr-menu.json`. The host adds the stream's state
//! and sends the text as `HostMsg::Menu`. A press on a button sends a request as
//! `ClientMsg::Console`. The host hands it to the app as a `vr_request` status line. The console
//! knows no setting by its meaning: it draws what the pages say and sends what an item names.
//!
//! The console also holds the room behind the panels and the sound's volume, which the client applies.
//! The Mac keeps them (its Headset page) and sends them with the menu. `settings.rs` saves the last
//! ones for the time without a link, and the client tells the Mac its own choice while the Mac has
//! none.
//!
//! This file holds the data and the rules, with no Cranpose state. `console_panel.rs` draws them
//! and places the panel.

use cranvr_common::{
    controls::{Action as ControlAction, Control, Controls, Hand, MenuHand, ModelsInGame},
    menu::{Item, Page, Request},
};
use serde_json::Value;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// The hand menu asks for the console on one of its pages (see `hand_menu.rs`): the page of the
/// controls or a page of the host. The console takes the request when it opens, or while it is open.
static PAGE_REQUEST: Mutex<Option<Shown>> = Mutex::new(None);

/// Asks for the console on its page of the controls, on the tab of the right controller.
pub fn request_controls_page() {
    request_page(Shown::Controls(Hand::Right));
}

/// Asks for the console on the page `shown`.
pub fn request_page(shown: Shown) {
    *PAGE_REQUEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(shown);
}

/// The page that the hand menu asked for, once.
pub fn take_page_request() -> Option<Shown> {
    PAGE_REQUEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
}

/// The stream's state, from the host (`HostMsg::MenuStatus`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// The headset's refresh rate in Hz
    pub refresh: f32,
    /// Frames per second that the host sends
    pub fps: f32,
    /// Frames per second that the game makes
    pub game_fps: f32,
    pub latency_ms: Option<f32>,
    /// The eye stream's bitrate now, in Mbps: the host follows the link up to the user's setting
    pub mbps: Option<f32>,
    /// The bitrate that the user set, in Mbps
    pub mbps_set: Option<f32>,
    /// The program file of the game that runs, such as "Beat Saber.exe"
    pub game: Option<String>,
}

/// The headset's room and volume as the Mac keeps them. `None` until the Mac heard the headset's own
/// choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeadsetChoices {
    pub room: Option<Room>,
    pub volume: Option<Volume>,
    pub interface: Option<Interface>,
    pub theme: Option<Theme>,
    pub super_resolution: Option<SuperResolutionLevel>,
}

/// What the console shows: the app's pages and the host's state. The UI takes a copy of it many
/// times a second, in a game too, so the pages are shared: a copy and its compare cost no walk over
/// the pages.
#[derive(Clone, Debug, Default)]
pub struct Menu {
    /// The pages of settings and actions. The first is the console's main page.
    pub pages: Arc<Vec<Page>>,
    pub status: Status,
    /// One short line from the app about something that happens now, such as a game that restarts.
    /// The app writes it into vr-menu.json while it applies.
    pub notice: Option<String>,
    /// What the buttons of the controllers do, as the cranvr app on the Mac keeps it
    pub controls: Controls,
    /// The room and the volume, as the cranvr app on the Mac keeps them
    pub headset: HeadsetChoices,
}

impl Status {
    /// The state from the host's text. A text that is no JSON object gives no state.
    pub fn parse(text: &str) -> Option<Self> {
        let s: Value = serde_json::from_str(text).ok().filter(Value::is_object)?;
        let number = |v: &Value| v.as_f64().map(|n| n as f32);
        Some(Self {
            refresh: number(&s["refresh"]).unwrap_or(0.0),
            fps: number(&s["fps"]).unwrap_or(0.0),
            game_fps: number(&s["game_fps"]).unwrap_or(0.0),
            latency_ms: number(&s["latency_ms"]),
            mbps: number(&s["mbps"]),
            mbps_set: number(&s["mbps_set"]),
            game: s["game"].as_str().map(str::to_string),
        })
    }
}

impl PartialEq for Menu {
    fn eq(&self, other: &Self) -> bool {
        // A copy holds the same pages, so the pointers decide at once
        (Arc::ptr_eq(&self.pages, &other.pages) || self.pages == other.pages)
            && self.status == other.status
            && self.notice == other.notice
            && self.controls == other.controls
            && self.headset == other.headset
    }
}

impl Menu {
    /// The menu from the host's text. `None` for a text that is no menu: it lacks the pages, a page
    /// does not read, or the controls are missing. The stream's state comes apart
    /// (`Console::on_status`).
    pub fn parse(text: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(text).ok()?;
        Some(Self {
            pages: Arc::new(serde_json::from_value(v.get("pages")?.clone()).ok()?),
            status: Status::default(),
            notice: v["notice"].as_str().filter(|notice| !notice.is_empty()).map(str::to_string),
            controls: Controls::from_json(&v["controls"].to_string())?,
            headset: HeadsetChoices {
                room: v["headset"]["room"].as_str().and_then(Room::from_key),
                volume: v["headset"]["volume"].as_u64().and_then(|percent| Volume::from_key(&percent.to_string())),
                interface: v["headset"]["interface"].as_str().and_then(Interface::from_key),
                theme: v["headset"]["theme"].as_str().and_then(Theme::from_key),
                super_resolution: v["headset"]["super_resolution"].as_str().and_then(SuperResolutionLevel::from_key),
            },
        })
    }

    /// The page of `id`.
    pub fn page(&self, id: &str) -> Option<&Page> {
        self.pages.iter().find(|page| page.id == id)
    }

    /// The console's main page: the first.
    pub fn main(&self) -> Option<&Page> {
        self.pages.first()
    }

    /// The pages that the menus list, after the main page: their ids and the words of their buttons.
    pub fn listed(&self) -> Vec<(String, String)> {
        self.pages.iter().skip(1).filter(|page| page.listed).map(|page| (page.id.clone(), page.short.clone())).collect()
    }

    /// The item that `request` names, on any page.
    pub fn item(&self, request: &Request) -> Option<&Item> {
        self.pages.iter().find_map(|page| page.find(request.id(), request.subject()))
    }

    /// Whether the Mac's menu reports that Desktop view is enabled.
    pub fn desktop_enabled(&self) -> Option<bool> {
        self.pages.iter().find_map(|page| {
            page.find("desktop", None).and_then(|item| match item {
                Item::Toggle(toggle) => Some(toggle.on),
                _ => None,
            })
        })
    }

    /// Active capture source key reported by the host menu (`"auto"`, `"headset_adb"`,
    /// `"headset_screen_share"`, or `"mac"`).
    pub fn capture_source(&self) -> Option<&str> {
        self.pages.iter().find_map(|page| {
            page.find("capture_source", None).and_then(|item| match item {
                Item::Choice(choice) => Some(choice.value.as_str()),
                _ => None,
            })
        })
    }
}

/// How long a request to the Mac may run before the console says that it got no answer. A game's
/// start waits for Steam and for Wine, which can take a minute.
pub const ANSWER_TIME: Duration = Duration::from_secs(90);
/// How long an action shows its words of a running action before the Mac says that it runs. The
/// host sends the menu at most once a second, and the app writes it within 150 ms.
pub const ECHO_TIME: Duration = Duration::from_millis(2500);

/// A request to the Mac that takes a while, such as a game's start or a new refresh rate. The console
/// shows that it runs from the press until the host's menu shows its result or a new notice.
#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub request: Request,
    since: Instant,
    /// The notice that the menu showed at the press: a new notice answers the request
    notice: Option<String>,
}

/// Where a request to the Mac stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// The Mac works on it
    Running,
    /// The Mac gave no answer within `ANSWER_TIME`
    NoAnswer,
    /// The menu shows its result, or the Mac said why it failed
    Done,
}

impl Pending {
    /// The request of `request` at `now`, while the menu shows `notice`.
    pub fn new(request: Request, notice: Option<String>, now: Instant) -> Self {
        Self { request, since: now, notice }
    }

    /// Where the request stands in the host's `menu` at `now`. A change is done when the menu shows
    /// the new value. An action runs while the Mac marks its button busy, and for `ECHO_TIME` after
    /// the press before the Mac's menu can say so.
    pub fn progress(&self, menu: &Menu, now: Instant) -> Progress {
        if menu.notice.is_some() && menu.notice != self.notice {
            return Progress::Done;
        }
        let waited = now.saturating_duration_since(self.since);
        let running = match &self.request {
            Request::Set { value, .. } => menu.item(&self.request).and_then(Item::value) != Some(value.as_str()),
            Request::Run { id, subject } => {
                let busy = menu.item(&self.request).and_then(|item| item.button(id, subject.as_deref())).is_some_and(|button| button.busy);
                busy || waited < ECHO_TIME
            }
        };
        if !running {
            Progress::Done
        } else if waited > ANSWER_TIME {
            Progress::NoAnswer
        } else {
            Progress::Running
        }
    }

    /// Whether this request is the press of the option `value` of `id`, or of the action `id`.
    pub fn is(&self, request: &Request) -> bool {
        self.request == *request
    }

    /// How long this request has been in flight at `now`.
    pub fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.since)
    }
}

/// What the headset shows behind the panels while no game runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Room {
    /// The user's room, through the headset's cameras
    #[default]
    Passthrough,
    /// The host's own scene, as the stream shows it
    Scene,
}

impl Room {
    pub const ALL: [Room; 2] = [Room::Passthrough, Room::Scene];

    /// The text under which `settings.rs` saves the choice
    pub fn key(self) -> &'static str {
        match self {
            Room::Passthrough => "passthrough",
            Room::Scene => "scene",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|room| room.key() == key.trim())
    }
}

/// How the headset draws the hand menu and the console.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Interface {
    /// The hand menu and the Stream page as glowing glass objects (`hologram_ui.rs`), the other
    /// pages as trays of 3D keys, switches and sliders under the words (`spatial_ui.rs`)
    #[default]
    ThreeD,
    /// Flat panels
    Flat,
}

impl Interface {
    pub const ALL: [Interface; 2] = [Interface::ThreeD, Interface::Flat];

    /// The text under which `settings.rs` saves the choice, and the Mac's value
    pub fn key(self) -> &'static str {
        match self {
            Interface::ThreeD => "3d",
            Interface::Flat => "flat",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|interface| interface.key() == key.trim())
    }

    pub fn is_3d(self) -> bool {
        self == Interface::ThreeD
    }
}

/// The colors of the 3D menus (#111).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Theme {
    /// Cyan glass
    #[default]
    Cyan,
    /// Violet glass with gold for the chosen options
    Amber,
}

impl Theme {
    pub const ALL: [Theme; 2] = [Theme::Cyan, Theme::Amber];

    /// The text under which `settings.rs` saves the choice, and the Mac's value
    pub fn key(self) -> &'static str {
        match self {
            Theme::Cyan => "cyan",
            Theme::Amber => "amber",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|theme| theme.key() == key.trim())
    }
}

/// On-headset super-resolution and sharpening level applied in the streamed XR pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum SuperResolutionLevel {
    #[default]
    Off = 0,
    Low = 1,
    Medium = 2,
    High = 3,
}

impl SuperResolutionLevel {
    pub const ALL: [Self; 4] = [Self::Off, Self::Low, Self::Medium, Self::High];

    pub fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.key() == key.trim())
    }

    pub fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Low,
            2 => Self::Medium,
            3 => Self::High,
            _ => Self::Off,
        }
    }

    pub fn sharpness(self) -> Option<f32> {
        match self {
            Self::Off => None,
            Self::Low => Some(0.5),
            Self::Medium => Some(0.75),
            Self::High => Some(1.0),
        }
    }
}

/// How loud the host's sound plays, as a multiple of the level that the host sends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Volume {
    P100,
    #[default]
    P150,
    P200,
    P300,
}

impl Volume {
    pub const ALL: [Volume; 4] = [Volume::P100, Volume::P150, Volume::P200, Volume::P300];

    pub fn percent(self) -> u32 {
        match self {
            Volume::P100 => 100,
            Volume::P150 => 150,
            Volume::P200 => 200,
            Volume::P300 => 300,
        }
    }

    /// The factor that multiplies each sample
    pub fn gain(self) -> f32 {
        self.percent() as f32 / 100.0
    }

    /// The text under which `settings.rs` saves the choice
    pub fn key(self) -> String {
        self.percent().to_string()
    }

    pub fn from_key(key: &str) -> Option<Self> {
        let percent = key.trim().parse::<u32>().ok()?;
        Self::ALL.into_iter().find(|volume| volume.percent() == percent)
    }

    pub fn label(self) -> String {
        format!("{}%", self.percent())
    }
}

/// A text field of a host page that the console edits with its keyboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldEdit {
    /// The host page to return to (`None` for the main page).
    pub return_page: Option<String>,
    pub id: String,
    pub subject: Option<String>,
    pub label: String,
    pub value: String,
}

impl FieldEdit {
    pub fn return_shown(&self) -> Shown {
        match &self.return_page {
            Some(id) => Shown::Host(id.clone()),
            None => Shown::Main,
        }
    }
}

/// What a key of the console does: ask the host, open a page, edit a field, or work the console
/// and the link.
#[derive(Clone, Debug, PartialEq)]
pub enum Press {
    /// A request to the Mac: a change of a setting or an action
    Host(Request),
    /// A non-actionable key while its action already runs or its game already plays
    None,
    /// Opens a page of the host, by its id
    Open(String),
    /// Opens the keyboard editor for a text field of a host page
    Edit(FieldEdit),
    /// Back to the main page
    Back,
    Close,
    /// Opens the page of the controls
    Controls,
    Disconnect,
    Exit,
}

/// What decides whether the room shows behind the panels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backdrop {
    pub room: Room,
    /// A game runs on the host
    pub game_runs: bool,
}

impl Backdrop {
    /// Whether the room shows through the headset's cameras. It does while no game runs and the
    /// user chose the room. A headset that cannot show the room (`available` is false) keeps the
    /// host's scene, because the app's own background is black.
    pub fn shows_room(&self, available: bool) -> bool {
        available && self.room == Room::Passthrough && !self.game_runs
    }
}

/// Whether a game runs on the host. The host's hiding of the desktop tells it (`desktop_hides`, see
/// `desktop.rs`): the host hides the desktop while a game sends frames and while it loads, and it
/// says so as soon as that changes. `None` means that the host offers no desktop. The menu then
/// tells: its status names the game that is connected. The menu comes at most once a second, so it
/// is the slower signal. With neither, no game counts.
pub fn game_runs(menu: Option<&Menu>, desktop_hides: Option<bool>) -> bool {
    desktop_hides.unwrap_or_else(|| menu.is_some_and(|menu| menu.status.game.is_some()))
}

/// The sizes of the console's parts in dp. A dp is a millimeter in the room.
pub mod size {
    pub const WIDTH: f32 = 620.0;
    pub const PADDING: f32 = 26.0;
    pub const GAP: f32 = 10.0;
    pub const TITLE: f32 = 40.0;
    pub const TEXT: f32 = 30.0;
    pub const BUTTON: f32 = 46.0;
    pub const HEADING: f32 = 34.0;
}

/// The height of the Controls page in dp: the title, the two tabs for the controllers, one row for
/// each of the eight inputs, the menu hand, the controller models, two lines of notes and the buttons
/// at the bottom. A controller with no menu button leaves its row empty, so both pages have one
/// height.
pub fn controls_height(missing_menu_button: bool) -> f32 {
    use size::*;
    let rows = |heights: &[f32]| heights.iter().map(|h| h + GAP).sum::<f32>();
    let extra = if missing_menu_button { rows(&[TEXT, BUTTON]) } else { 0.0 };
    2.0 * PADDING + rows(&[TITLE, BUTTON]) + extra + Control::ALL.len() as f32 * (BUTTON + GAP) + rows(&[TEXT, BUTTON, TEXT, BUTTON, TEXT, TEXT, BUTTON])
}

/// How long the headset waits for the Mac to repeat a change of the controls that the user made in
/// the console. A menu with other controls that comes later wins.
const ECHO_WAIT: Duration = Duration::from_secs(3);

/// Layout constants for the console's field editor (`Shown::Edit`), in dp.
/// Shared by `console_panel.rs` and `scripted.rs` so scripted key aims match the rendered panel.
pub mod edit_layout {
    use crate::keyboard_panel::KEYBOARD_SIZE;

    pub const PADDING: f32 = 20.0;
    pub const GAP: f32 = super::size::GAP;
    pub const TITLE: f32 = 36.0;
    pub const PREVIEW: f32 = 56.0;
    pub const ACTIONS: f32 = super::size::BUTTON;
    pub const KEYBOARD: [f32; 2] = KEYBOARD_SIZE;
    pub const WIDTH: f32 = KEYBOARD[0] + 2.0 * PADDING;
    pub const KEYBOARD_TOP: f32 = PADDING + TITLE + GAP + PREVIEW + GAP + ACTIONS + GAP;
    pub const HEIGHT: f32 = KEYBOARD_TOP + KEYBOARD[1] + PADDING;
}

/// The page of the console that shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Shown {
    /// The host's main page, with the links to the others
    #[default]
    Main,
    /// A page of the host, by its id
    Host(String),
    /// The buttons of one controller
    Controls(Hand),
    /// The keyboard editor for one typed field of a host page
    Edit(FieldEdit),
}

/// The parts of [`View`] that affect panels outside the open console: whether the console is open,
/// its look, and the button mapping. Reading this instead of `View` avoids recomposing the root
/// tree on every periodic `MenuStatus` update while the console is closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chrome {
    pub open: bool,
    pub room: Room,
    pub interface: Interface,
    pub theme: Theme,
    pub controls: Controls,
}

/// What the UI draws of the console.
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub open: bool,
    pub menu: Option<Menu>,
    pub room: Room,
    pub volume: Volume,
    pub interface: Interface,
    pub theme: Theme,
    pub super_resolution: SuperResolutionLevel,
    /// What the buttons do. The mapping that the Mac last sent, or the headset's copy of it while
    /// no link runs.
    pub controls: Controls,
    /// The Mac's app keeps the controls and the headset changes them through it, so a change needs a
    /// link
    pub controls_editable: bool,
}

/// The console's state: its menu and whether it shows.
#[derive(Default)]
pub struct Console {
    menu: Option<Menu>,
    open: bool,
    /// Whether a game ran at the last menu
    game_ran: Option<bool>,
    /// The stream's state, which comes apart from the menu
    status: Status,
    /// What the buttons of the controllers do. The Mac owns the mapping (`app.json`): its menu
    /// sets it, and the headset keeps the last one for the time without a link.
    controls: Controls,
    /// A change that the user made here and that the Mac has not repeated in a menu yet
    pending_controls: Option<(Controls, Instant)>,
    /// An interface switch picked locally that the Mac has not echoed back in a menu yet
    pending_interface: Option<(Interface, Instant)>,
    /// The console stays open when the link ends. A launch option sets it, for a run without a
    /// controller that could open the console.
    keep_open: bool,
    /// The client's own settings. The hub loads the saved ones when the app starts.
    room: Room,
    volume: Volume,
    interface: Interface,
    theme: Theme,
    super_resolution: SuperResolutionLevel,
}

impl Console {
    pub fn chrome(&self) -> Chrome {
        Chrome {
            open: self.open,
            room: self.room,
            interface: self.interface,
            theme: self.theme,
            controls: self.controls,
        }
    }

    pub fn view(&self) -> View {
        View {
            open: self.open,
            menu: self.menu.clone(),
            room: self.room,
            volume: self.volume,
            interface: self.interface,
            theme: self.theme,
            super_resolution: self.super_resolution,
            controls: self.controls,
            controls_editable: self.menu.is_some(),
        }
    }

    /// The pages of the host's menu that the menus list (see `Menu::listed`)
    pub fn listed_pages(&self) -> Vec<(String, String)> {
        self.menu.as_ref().map(Menu::listed).unwrap_or_default()
    }

    /// True when the connected Mac reports that Desktop view is off.
    pub fn desktop_off(&self) -> bool {
        self.menu.as_ref().and_then(Menu::desktop_enabled) == Some(false)
    }

    /// Active capture source key and whether a game currently runs according to the host menu.
    pub fn capture_source_and_game(&self) -> (Option<String>, bool) {
        match self.menu.as_ref() {
            Some(menu) => (menu.capture_source().map(str::to_owned), menu.status.game.is_some()),
            None => (None, false),
        }
    }

    /// The mapping that the headset uses now.
    pub fn controls(&self) -> Controls {
        self.controls
    }

    /// Takes the mapping that the headset kept from an earlier link.
    pub fn set_controls(&mut self, controls: Controls) {
        self.controls = controls;
    }

    /// The user picks the next (`step` 1) or the previous (`step` -1) action for one button. The
    /// choice shows at once. Returns the mapping to send to the Mac, or `None` when no link runs,
    /// because the Mac keeps the mapping.
    pub fn step_control(&mut self, hand: Hand, control: Control, step: i32, now: Instant) -> Option<Controls> {
        self.menu.as_ref()?;
        let offers = control.offers();
        let at = offers.iter().position(|action| *action == self.controls.action(hand, control)).unwrap_or(0) as i32;
        let next = offers[(at + step).rem_euclid(offers.len() as i32) as usize];
        self.pick_control(hand, control, next, now)
    }

    /// The user picks `action` for one button. See `step_control`.
    pub fn pick_control(&mut self, hand: Hand, control: Control, action: ControlAction, now: Instant) -> Option<Controls> {
        self.menu.as_ref()?;
        let mut next = self.controls;
        next.set(hand, control, action).then_some(())?;
        self.show_controls(next, now)
    }

    /// The user picks when the controllers' models show in a game. See `step_control`.
    pub fn pick_models(&mut self, choice: ModelsInGame, now: Instant) -> Option<Controls> {
        self.menu.as_ref()?;
        let next = Controls { models_in_game: choice, ..self.controls };
        self.show_controls(next, now)
    }

    /// The user picks the hand that carries the hand menu. See `step_control`.
    pub fn pick_menu_hand(&mut self, choice: MenuHand, now: Instant) -> Option<Controls> {
        self.menu.as_ref()?;
        let next = Controls { menu_hand: choice, ..self.controls };
        self.show_controls(next, now)
    }

    /// The user asks for the standard mapping. See `step_control`.
    pub fn reset_controls(&mut self, now: Instant) -> Option<Controls> {
        self.menu.as_ref()?;
        self.show_controls(Controls::default(), now)
    }

    /// Assigns Open the menu to the left menu button and B while keeping every other binding.
    pub fn restore_menu_buttons(&mut self, now: Instant) -> Option<Controls> {
        self.menu.as_ref()?;
        let mut next = self.controls;
        next.restore_menu_buttons();
        self.show_controls(next, now)
    }

    fn show_controls(&mut self, next: Controls, now: Instant) -> Option<Controls> {
        self.controls = next;
        self.pending_controls = Some((next, now));
        Some(next)
    }

    pub fn set_room(&mut self, room: Room) {
        self.room = room;
    }

    pub fn set_volume(&mut self, volume: Volume) {
        self.volume = volume;
    }

    pub fn set_interface(&mut self, interface: Interface) {
        self.interface = interface;
    }

    /// Switches the interface immediately and ignores older in-flight menu snapshots until the Mac
    /// echoes `interface` or `ECHO_WAIT` passes.
    pub fn pick_interface(&mut self, interface: Interface, now: Instant) {
        self.interface = interface;
        self.pending_interface = Some((interface, now));
    }

    /// Returns true when the Mac's reported `chosen` interface may replace the local one.
    pub fn should_apply_interface(&mut self, chosen: Interface, now: Instant) -> bool {
        let waiting = match self.pending_interface {
            Some((asked, since)) if chosen == asked || now.saturating_duration_since(since) > ECHO_WAIT => {
                self.pending_interface = None;
                false
            }
            Some(_) => true,
            None => false,
        };
        !waiting && chosen != self.interface
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    pub fn set_super_resolution(&mut self, super_resolution: SuperResolutionLevel) {
        self.super_resolution = super_resolution;
    }

    /// What decides the room behind the panels. `desktop_hides` is the host's hiding of the desktop
    /// (see `game_runs`).
    pub fn backdrop(&self, desktop_hides: Option<bool>) -> Backdrop {
        Backdrop { room: self.room, game_runs: game_runs(self.menu.as_ref(), desktop_hides) }
    }

    /// Shows the console, or hides it.
    fn toggle(&mut self) {
        self.open = !self.open;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn open(&mut self) {
        self.open = true;
    }

    /// Opens the console and keeps it open when the link ends.
    pub fn pin(&mut self) {
        self.keep_open = true;
        self.open = true;
    }

    /// Keeps the console closed when the first menu comes with no game: it counts as a menu that
    /// came already. A press opens it as always.
    pub fn hold_closed(&mut self) {
        self.game_ran = Some(false);
        self.open = false;
    }

    /// A new menu from the host. The console shows when the first menu comes and while no game
    /// runs, and it hides when a game starts. The user's own toggle holds until the game starts or
    /// stops. Returns the mapping that the headset must keep for the time without a link, when the
    /// menu changed it.
    pub fn on_menu(&mut self, menu: Menu) -> Option<Controls> {
        self.on_menu_at(menu, Instant::now())
    }

    pub fn on_menu_at(&mut self, mut menu: Menu, now: Instant) -> Option<Controls> {
        menu.status = self.status.clone();
        let mut changed = None;
        let controls = menu.controls;
        // A change of the user's shows at once and the Mac repeats it a moment later. A menu that
        // was on its way before the Mac saw the change must not undo it.
        let waiting = match self.pending_controls {
            Some((asked, since)) if controls == asked || now.saturating_duration_since(since) > ECHO_WAIT => {
                self.pending_controls = None;
                false
            }
            Some(_) => true,
            None => false,
        };
        if !waiting && controls != self.controls {
            self.controls = controls;
            changed = Some(controls);
        }
        self.menu = Some(menu);
        self.follow_game();
        changed
    }

    /// The stream's state from the host. A game's start or end shows or hides the console as a menu
    /// does.
    pub fn on_status(&mut self, status: Status) {
        if let Some(menu) = &mut self.menu {
            menu.status = status.clone();
        }
        self.status = status;
        self.follow_game();
    }

    /// The console shows when the first menu comes and while no game runs, and it hides when a game
    /// starts. The user's own toggle holds until the game starts or stops.
    fn follow_game(&mut self) {
        if self.menu.is_none() {
            return;
        }
        let runs = self.status.game.is_some();
        if self.game_ran != Some(runs) {
            self.game_ran = Some(runs);
            self.open = !runs;
        }
    }

    /// The link ended: the menu is gone.
    pub fn clear(&mut self) {
        self.menu = None;
        self.game_ran = None;
        self.status = Status::default();
        self.open = self.keep_open;
        self.pending_controls = None;
        self.pending_interface = None;
    }

    /// Shows the console, or hides it: the action of a button, such as the menu button.
    pub fn toggle_open(&mut self) {
        self.toggle();
    }
}

#[cfg(test)]
#[path = "tests/console.rs"]
mod tests;
