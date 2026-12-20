//! The Mac's displays in the headset, as panels.
//!
//! The host sends each display as a video stream of its own at the display's full pixel size
//! (streams `DESKTOP_STREAM` to `DESKTOP_STREAM + MAX_DISPLAYS - 1`, see `host/src/headset/native/
//! displays.rs`). The user adds displays and removes them from the hand menu. A display that is not
//! shown costs nothing: the client wishes only the displays that show (`ClientMsg::DisplayWish`),
//! and the host runs no capture and no encoder for the others. This client makes no decoder and no
//! surface for a display that is not shown.
//!
//! A `VideoDecoder` in surface mode writes the pictures of a display into the surface of a
//! `SpatialExternalSurface`. The headset's compositor shows that surface as a layer of its own and
//! samples the picture once, at the display's resolution, so text stays sharp. The panel is mono.
//!
//! Threads and what they own, for each display:
//! - the network threads call [`Displays::on_message`], [`Displays::push_unit`] and
//!   [`Displays::on_cursor`];
//! - a decode thread ([`decode_loop`]) feeds the decoder, so a decoder that waits for an input buffer
//!   never holds up the eye stream or another display;
//! - the composition thread creates and ends the surface and takes its pointer events
//!   (`display_panel.rs`).
//!
//! One uplink thread ([`uplink`]) sends the wishes, the pointers, the requests for key frames and the
//! requests to add or remove a display.
//!
//! The host says that a game runs with `HostMsg::GameRuns`. It hides no display for a game: this client
//! decides which displays to show.
//!
//! The decoder lives in a mutex because the composition thread must drop it before the surface's
//! end callback returns, while the decode thread feeds it.

use crate::{
    display_wish::{wish_for, Measured},
    menu_model::place_of,
    panel_layout::{Layout, PanelId},
};
use crate::{controls::control_of, hub::hub};
use cranpose::{AccessUnit, DecodedFrames, DecoderConfig, DecoderError, DecoderOutput, ExternalSurface, PointerEvent, PointerEventKind, VideoCodec, VideoDecoder};
use cranvr_common::controls::{mouse, Action as ControlAction, Control, Controls, Hand};
use cranvr_proto::{
    link::ClientLink,
    media::Received,
    message::{
        display_index, display_stream, window_index, window_stream, ClientDatagram, ClientMsg, Cursor, CutoutRequest, DesktopParams, DesktopWish,
        DisplayInfo, DisplayList, DisplayRequest, HostMsg, LiftedWindow, Mouse, WindowRequest, WindowTarget, MAX_DISPLAYS, MAX_WINDOWS,
    },
    wire::Codec,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
        Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

/// The number of displays that fit.
pub const SLOTS: usize = MAX_DISPLAYS as usize;
/// The number of standalone lifted-window crop streams that fit.
pub const WINDOW_SLOTS: usize = MAX_WINDOWS as usize;
/// All panel video stream slots: displays (`0..SLOTS`) followed by lifted-window crop streams (`SLOTS..STREAM_SLOTS`).
pub const STREAM_SLOTS: usize = SLOTS + WINDOW_SLOTS;

/// How long the decoder waits for a free input buffer before it refuses a picture
const INPUT_WAIT: Duration = Duration::from_millis(30);
const KEY_REQUEST_GAP: Duration = Duration::from_millis(250);
/// The pointer goes to the host this often while it points at a display, if nothing changes
const POINTER_KEEPALIVE: Duration = Duration::from_millis(50);
/// How often a decode thread logs its display's numbers, and the uplink thread logs the sum
const LOG_EVERY: Duration = Duration::from_secs(2);
const SUMMARY_EVERY: Duration = Duration::from_secs(5);
/// How long the uplink thread sleeps between turns while no display is wished
const IDLE_TURN: Duration = Duration::from_millis(500);

fn slot_of(stream: u8) -> Option<usize> {
    display_index(stream).map(usize::from)
}

fn stream_slot(stream: u8) -> Option<usize> {
    display_index(stream)
        .map(usize::from)
        .or_else(|| window_index(stream).map(|i| SLOTS + usize::from(i)))
}

fn stream_of_slot(index: usize) -> u8 {
    if index < SLOTS {
        display_stream(index as u8)
    } else {
        window_stream((index - SLOTS) as u8)
    }
}

fn stream_label(stream: u8) -> String {
    if let Some(i) = display_index(stream) {
        format!("display {}", i + 1)
    } else if let Some(i) = window_index(stream) {
        format!("window stream {}", i + 1)
    } else {
        format!("stream {stream}")
    }
}

/// What the panel needs to know about one display's stream.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    /// The host offers the display's video and shows it
    pub visible: bool,
    /// The picture's width over its height
    pub aspect: f32,
}

/// What the app sends the host about the pointer on one display.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PointerNow {
    /// Where the controller points on the picture as u and v from its top left corner
    pub hit: Option<[f32; 2]>,
    /// The mouse buttons that are down, as the bits of `cranvr_common::controls::mouse`
    pub buttons: u8,
    /// How far the thumbstick leans across (to the right) and forward, each from -1 to 1
    pub scroll: [f32; 2],
}

impl PointerNow {
    /// Whether the host has something to do with it: a controller points at the display or holds a
    /// button.
    pub fn busy(&self) -> bool {
        self.hit.is_some() || self.buttons != 0
    }

    /// Whether `other` differs enough to send. A move of a fifth of a pixel of a 4K picture does not
    /// count.
    pub fn differs(&self, other: &Self) -> bool {
        let moved = match (self.hit, other.hit) {
            (Some(a), Some(b)) => (a[0] - b[0]).abs() > 5e-5 || (a[1] - b[1]).abs() > 5e-5,
            (None, None) => false,
            _ => true,
        };
        moved || self.buttons != other.buttons || (0..2).any(|axis| (self.scroll[axis] - other.scroll[axis]).abs() > 0.02)
    }
}

/// The inputs that Cranpose's pointer reports as pointer buttons: the ones that `controls::button_of`
/// gives a button.
const CLICK_INPUTS: [Control; 5] = [Control::Trigger, Control::Grip, Control::Primary, Control::Secondary, Control::StickClick];

/// Maps a pointer position in dp on a surface of `size_dp` linearly into normalized Mac display
/// coordinates `[u, v]`, respecting an active `source_rect` crop.
fn map_pointer(pos_dp: [f32; 2], size_dp: [f32; 2], source_rect: Option<[f32; 4]>) -> [f32; 2] {
    let u = (pos_dp[0] / size_dp[0].max(1e-3)).clamp(0.0, 1.0);
    let v = (pos_dp[1] / size_dp[1].max(1e-3)).clamp(0.0, 1.0);
    match source_rect {
        Some([u0, v0, u1, v1]) => [(u0 + u * (u1 - u0)).clamp(0.0, 1.0), (v0 + v * (v1 - v0)).clamp(0.0, 1.0)],
        None => [u, v],
    }
}

/// Which quad of a display delivered a pointer event: the display panel itself or a lifted window
/// panel borrowing its coordinates. Tracking them apart prevents an `Exit` from one quad from
/// cancelling an active hover on another in the same frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PointerSurface {
    #[default]
    Panel,
    Window(u32),
}

/// How far (in normalized panel coordinates) the inactive hand must move while the active hand
/// holds no mouse button before it cleanly takes pointer ownership. Large enough to ignore wrist
/// tremor (0.01 UV) yet immediate on deliberate aiming.
const HANDOFF_DISTANCE: f32 = 0.03;

/// What one controller does at a display's panel.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct HandAt {
    /// Where the controller points on the picture as u and v from its top left corner
    hit: Option<[f32; 2]>,
    /// Where this hand sat when it entered or last yielded ownership, for smooth handoff
    handoff_origin: Option<[f32; 2]>,
    /// Which surface delivered the current hover (`Panel` or `Window`)
    surface: PointerSurface,
    /// The inputs that are down, as bits of the position in `CLICK_INPUTS`
    held: u8,
    /// The thumbstick's lean across and forward, as the headset's frame gave it
    lean: [f32; 2],
}

impl HandAt {
    fn holds(&self) -> bool {
        self.held != 0
    }

    fn set(&mut self, control: Control, down: bool) {
        if let Some(at) = CLICK_INPUTS.iter().position(|input| *input == control) {
            if down {
                self.held |= 1 << at;
            } else {
                self.held &= !(1 << at);
            }
        }
    }
}

/// The two controllers at a display's panel, and the one that owns the Mac's mouse. The Mac has one
/// mouse, so one controller at a time drives it: the one that holds a button keeps it until it lets
/// go. Else a controller that presses takes it. Else the controller that points at the panel, and the
/// one that pointed first when both do.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Pointers {
    hands: [HandAt; 2],
    owner: Option<Hand>,
}

impl Pointers {
    fn at(&mut self, hand: Hand) -> &mut HandAt {
        &mut self.hands[hand.index()]
    }

    /// One pointer event of the surface. `hand` is the controller whose pointer it is, `at` is
    /// the event's place as u and v, and `surface` distinguishes the display panel from a lifted window.
    /// The surface sends `Up` before `Exit` when the ray left the surface during a press, so an
    /// `Exit` always ends with the buttons up.
    fn on_event(&mut self, hand: Hand, kind: PointerEventKind, at: [f32; 2], surface: PointerSurface) {
        match kind {
            PointerEventKind::Enter | PointerEventKind::Move => {
                let other = if hand == Hand::Left { Hand::Right } else { Hand::Left };
                let slot = self.at(hand);
                if kind == PointerEventKind::Enter || slot.handoff_origin.is_none() {
                    slot.handoff_origin = Some(at);
                }
                let origin = slot.handoff_origin.unwrap_or(at);
                slot.hit = Some(at);
                slot.surface = surface;
                match self.owner {
                    None => self.owner = Some(hand),
                    Some(owner) if self.hands[owner.index()].hit.is_none() => {
                        self.owner = Some(hand);
                    }
                    Some(owner) if owner != hand && !self.hands[owner.index()].holds() => {
                        let moved = (at[0] - origin[0]).hypot(at[1] - origin[1]);
                        if moved >= HANDOFF_DISTANCE {
                            self.owner = Some(hand);
                            self.hands[hand.index()].handoff_origin = Some(at);
                            if let Some(other_hit) = self.hands[other.index()].hit {
                                self.hands[other.index()].handoff_origin = Some(other_hit);
                            }
                        }
                    }
                    _ => {}
                }
            }
            PointerEventKind::Down => self.press(hand, Control::Trigger, true, at, surface),
            PointerEventKind::Up => self.press(hand, Control::Trigger, false, at, surface),
            PointerEventKind::ButtonDown(button) => self.press(hand, control_of(button), true, at, surface),
            PointerEventKind::ButtonUp(button) => self.press(hand, control_of(button), false, at, surface),
            PointerEventKind::Exit => {
                // If the ray already entered another overlapping quad in the same frame,
                // ignore the stale Exit from the previous quad.
                if self.at(hand).hit.is_some() && self.at(hand).surface != surface {
                    return;
                }
                let lean = self.at(hand).lean;
                *self.at(hand) = HandAt { lean, ..HandAt::default() };
                if self.owner == Some(hand) {
                    let other = if hand == Hand::Left { Hand::Right } else { Hand::Left };
                    self.owner = self.hands[other.index()].hit.map(|_| other);
                }
            }
            _ => {}
        }
    }

    fn press(&mut self, hand: Hand, control: Control, down: bool, at: [f32; 2], surface: PointerSurface) {
        let other = if hand == Hand::Left { Hand::Right } else { Hand::Left };
        let slot = self.at(hand);
        slot.hit = Some(at);
        slot.handoff_origin = Some(at);
        slot.surface = surface;
        slot.set(control, down);
        // A controller that holds a button keeps the mouse against a press of the other
        let busy = self.owner.is_some_and(|owner| owner != hand && self.hands[owner.index()].holds());
        if down && !busy {
            self.owner = Some(hand);
            if let Some(other_hit) = self.hands[other.index()].hit {
                self.hands[other.index()].handoff_origin = Some(other_hit);
            }
        }
    }

    /// The thumbsticks' lean for a hand, as the headset's frame gave it, with the dead zone left out
    pub fn lean(&mut self, hand: Hand, lean: [f32; 2]) {
        self.at(hand).lean = lean;
    }

    /// What goes to the host: where the owner points, the mouse buttons that its held inputs make
    /// under the mapping, and its thumbstick's lean in the axes that the mapping gives to scrolling.
    fn now(&self, controls: &Controls) -> PointerNow {
        let Some(owner) = self.owner else { return PointerNow::default() };
        let hand = &self.hands[owner.index()];
        let Some(hit) = hand.hit else { return PointerNow::default() };
        let buttons = CLICK_INPUTS.iter().enumerate().filter(|(at, _)| hand.held & (1 << at) != 0).fold(0, |bits, (_, control)| {
            bits | match controls.action(owner, *control) {
                ControlAction::LeftClick => mouse::LEFT,
                ControlAction::RightClick => mouse::RIGHT,
                ControlAction::MiddleClick => mouse::MIDDLE,
                _ => 0,
            }
        });
        let axis = |control: Control, lean: f32| if controls.action(owner, control) == ControlAction::Scroll { lean } else { 0.0 };
        PointerNow { hit: Some(hit), buttons, scroll: [axis(Control::StickHorizontal, hand.lean[0]), axis(Control::StickVertical, hand.lean[1])] }
    }
}

#[derive(Default)]
struct Counts {
    units: u64,
    key_units: u64,
    bytes: u64,
    skipped: u64,
    refused: u64,
    key_requests: u64,
    /// Pictures that went into the decoder
    submitted: u64,
}

/// What one display's decoder and its stream hold.
#[derive(Default)]
struct Inner {
    /// This session shows displays: a headset asks for them, a flat window does not
    active: bool,
    params: Option<DesktopParams>,
    /// The parameter sets of the stream. A key frame goes to the decoder with them in front.
    config: Vec<u8>,
    surface: Option<ExternalSurface>,
    decoder: Option<VideoDecoder>,
    frames: Option<DecodedFrames>,
    /// What the decoder was made for
    built_for: Option<(ExternalSurface, [u32; 2])>,
    last_frame: Option<u32>,
    waiting_key: bool,
    last_pts_us: u64,
    counts: Counts,
    decoder_error: Option<String>,
}

/// What the headset's frame loop and the composition read. They must never wait for the decoder,
/// which holds `Inner` while it takes a picture, so these live apart from it.
struct Quick {
    visible: std::sync::atomic::AtomicBool,
    /// The picture's width over its height, as f32 bits
    aspect: AtomicU32,
    cursor_in_video: AtomicBool,
    /// Latest cursor datagram on this display
    cursor: Mutex<Option<Cursor>>,
    /// The display's owning `ExternalSurface`, for borrowed views such as a lifted window
    surface: Mutex<Option<ExternalSurface>>,
    /// The numbers last made, for when `Inner` is busy
    measured: Mutex<Measured>,
    /// The parameters that the host sent and whether this session shows displays, a copy of what `Inner`
    /// holds. The composition and the frame loop read it, and the decoder never holds it.
    params: Mutex<Option<(DesktopParams, bool)>>,
}

struct Slot {
    quick: Quick,
    inner: Mutex<Inner>,
    /// The channel to this display's decode thread, while a session runs
    units: Mutex<Option<Sender<Received>>>,
}

impl Slot {
    fn new() -> Self {
        Self {
            quick: Quick {
                visible: AtomicBool::new(false),
                aspect: AtomicU32::new((16.0f32 / 9.0).to_bits()),
                cursor_in_video: AtomicBool::new(false),
                cursor: Mutex::new(None),
                surface: Mutex::new(None),
                measured: Mutex::new(Measured::default()),
                params: Mutex::new(None),
            },
            inner: Mutex::new(Inner::default()),
            units: Mutex::new(None),
        }
    }
}

/// What the client knows of the host's displays and lifted windows, and wants of them.
#[derive(Default)]
struct State {
    /// The host's list, when it sent one
    list: Option<DisplayList>,
    /// What the user wants of each display or standalone window stream now: `None` when hidden
    wanted: [Option<DesktopWish>; STREAM_SLOTS],
    /// What the host heard last: `None` before the first wish
    sent: [Option<Option<DesktopWish>>; STREAM_SLOTS],
    /// Requests to add and to remove a display that the uplink thread has not sent yet
    adds: u8,
    removes: Vec<u8>,
    /// Lifted windows currently tracked by the host
    windows: Vec<LiftedWindow>,
    /// Liftable window under the last probed display pointer, if any
    window_target: Option<WindowTarget>,
    /// Window requests waiting to be sent by the uplink thread
    window_requests: Vec<WindowRequest>,
    /// Screen cutout requests waiting to be sent by the uplink thread
    cutout_requests: Vec<CutoutRequest>,
    /// Last lifted window focused on the Mac, to avoid spamming Focus requests while hovering
    focused_window: Option<u32>,
}

/// What the uplink thread sends: the keys that displays and crop streams ask for.
#[derive(Default)]
struct Uplink {
    key: [bool; STREAM_SLOTS],
    /// The newest frame number of each stream, for the key frame request
    frame: [u32; STREAM_SLOTS],
    /// What the controllers do at each display's panel
    pointers: [Pointers; SLOTS],
    /// What the host last heard of the pointer on each display, and whether it changed since the last send
    pointer: [PointerNow; SLOTS],
    pointer_dirty: [bool; SLOTS],
    dirty: bool,
}

/// What a game's state is known from. `Unknown` while the session offers no display.
const GAME_UNKNOWN: u8 = 0;
const GAME_NO: u8 = 1;
const GAME_YES: u8 = 2;

pub struct Displays {
    slots: [Slot; STREAM_SLOTS],
    state: Mutex<State>,
    uplink: Mutex<Uplink>,
    wake: Condvar,
    /// Whether a game runs, as the host said it with `HostMsg::GameRuns`, or `GAME_UNKNOWN`
    game_message: AtomicU8,
    /// The number of the session, which counts up at each start
    session: AtomicU64,
    /// Counts up whenever any display's `ExternalSurface` is created or destroyed
    surface_gen: AtomicU64,
}

/// The displays of the process. The activity may rebuild the composition. The link outlives it.
pub fn displays() -> &'static Displays {
    static DISPLAYS: OnceLock<Displays> = OnceLock::new();
    DISPLAYS.get_or_init(Displays::new)
}

/// What the menu shows of one display.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayView {
    pub info: DisplayInfo,
    pub measured: Measured,
    /// The host runs the display's video for this client now
    pub streaming: bool,
}

/// What the menu shows of one lifted Mac window.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowView {
    pub info: LiftedWindow,
    pub measured: Measured,
    /// The host currently streams a standalone cropped video for this window (parent display hidden)
    pub streaming: bool,
}

/// What the menu shows of all displays and lifted windows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DisplaysView {
    pub displays: Vec<DisplayView>,
    pub windows: Vec<WindowView>,
    /// The host can add one more display now
    pub can_add: bool,
    pub notice: Option<String>,
}

impl DisplaysView {
    /// The view without what changes every second: what each display or crop stream costs and
    /// whether it streams. The headset's page for the Mac shows no costs, so it reads only the rest.
    pub fn without_costs(mut self) -> Self {
        for display in &mut self.displays {
            display.measured = Measured::default();
            display.streaming = false;
        }
        for window in &mut self.windows {
            window.measured = Measured::default();
            window.streaming = false;
        }
        self
    }
}

impl Displays {
    fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| Slot::new()),
            state: Mutex::new(State::default()),
            uplink: Mutex::new(Uplink::default()),
            wake: Condvar::new(),
            game_message: AtomicU8::new(GAME_UNKNOWN),
            session: AtomicU64::new(0),
            surface_gen: AtomicU64::new(0),
        }
    }

    /// A session begins. A headset shows displays and lifted windows and asks the host for them.
    /// Returns `(stream, receiver)` pairs for each decode thread.
    pub fn session_start(&self, in_headset: bool) -> Vec<(u8, mpsc::Receiver<Received>)> {
        self.game_message.store(GAME_UNKNOWN, Ordering::Relaxed);
        // The number changes under the state's lock, so a list never carries the number of another session
        let mut state = self.state.lock().unwrap();
        self.session.fetch_add(1, Ordering::Relaxed);
        *state = State::default();
        drop(state);
        *self.uplink.lock().unwrap() = Uplink::default();
        self.slots
            .iter()
            .enumerate()
            .map(|(index, slot)| {
                let (sender, receiver) = mpsc::channel();
                *slot.units.lock().unwrap() = Some(sender);
                let mut inner = slot.inner.lock().unwrap();
                // The surface belongs to the composition and stays. Everything else starts again.
                *inner = Inner { surface: inner.surface.take(), active: in_headset, waiting_key: true, ..Inner::default() };
                *slot.quick.cursor.lock().unwrap() = None;
                self.publish(slot, &inner);
                (stream_of_slot(index), receiver)
            })
            .collect()
    }

    /// The session ended: the decoders go and the panels hide.
    pub fn session_end(&self) {
        for slot in &self.slots {
            *slot.units.lock().unwrap() = None;
            let mut inner = slot.inner.lock().unwrap();
            inner.active = false;
            inner.params = None;
            inner.decoder = None;
            inner.frames = None;
            inner.built_for = None;
            self.publish(slot, &inner);
        }
        *self.state.lock().unwrap() = State::default();
        self.game_message.store(GAME_UNKNOWN, Ordering::Relaxed);
    }

    /// Copies what the frame loop and the composition read into `quick`.
    fn publish(&self, slot: &Slot, inner: &Inner) {
        let shown = inner.params.filter(|_| inner.active);
        if let Some(p) = shown {
            slot.quick.aspect.store((p.size[0] as f32 / p.size[1].max(1) as f32).to_bits(), Ordering::Relaxed);
        }
        slot.quick.cursor_in_video.store(inner.params.is_some_and(|p| p.cursor_in_video), Ordering::Relaxed);
        slot.quick.visible.store(shown.is_some(), Ordering::Relaxed);
        *slot.quick.params.lock().unwrap() = inner.params.map(|p| (p, inner.active));
        if shown.is_none() {
            *slot.quick.cursor.lock().unwrap() = None;
        }
    }

    /// What the host says: the list of displays, lifted windows, the state of a stream, the
    /// parameter sets of a stream and whether a game runs.
    pub fn on_message(&self, message: &HostMsg) {
        match message {
            HostMsg::DisplayStream { stream, params } => self.on_params(*stream, *params),
            HostMsg::DecoderConfig { stream, config, .. } => {
                if let Some(slot) = stream_slot(*stream).map(|i| &self.slots[i]) {
                    let mut inner = slot.inner.lock().unwrap();
                    inner.config.clone_from(config);
                    // The decoder may wait for the parameter sets
                    inner.rebuild(self, *stream);
                }
            }
            HostMsg::Displays(list) => {
                log::info!(
                    "displays: the host lists {}{}{}",
                    list.displays.iter().map(|d| format!("{} ({}x{} points{})", d.name, d.points[0], d.points[1], if d.removable { ", removable" } else { "" })).collect::<Vec<_>>().join(", "),
                    if list.can_add { "; it can add one" } else { "" },
                    list.notice.as_deref().map_or(String::new(), |n| format!("; it says: {n}"))
                );
                self.state.lock().unwrap().list = Some(list.clone());
                // A display that left the list loses its stream
                for index in 0..SLOTS {
                    let slot = &self.slots[index];
                    let stream = display_stream(index as u8);
                    if !list.displays.iter().any(|d| d.stream == stream) {
                        let mut inner = slot.inner.lock().unwrap();
                        if inner.params.take().is_some() {
                            inner.rebuild(self, stream);
                            self.publish(slot, &inner);
                        }
                    }
                }
            }
            HostMsg::Windows(windows) => {
                log::info!(
                    "windows: host tracks {} lifted window(s){}",
                    windows.len(),
                    if windows.is_empty() {
                        String::new()
                    } else {
                        format!(
                            ": {}",
                            windows
                                .iter()
                                .map(|w| format!("{} {:?} ({}x{} px, stream {})", w.window_id, w.title, w.size_px[0], w.size_px[1], w.crop_stream))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    }
                );
                {
                    let mut state = self.state.lock().unwrap();
                    state.windows.clone_from(windows);
                    if let Some(focused) = state.focused_window {
                        if !windows.iter().any(|w| w.window_id == focused) {
                            state.focused_window = None;
                        }
                    }
                }
                for index in SLOTS..STREAM_SLOTS {
                    let slot = &self.slots[index];
                    let stream = stream_of_slot(index);
                    if !windows.iter().any(|w| w.crop_stream == stream) {
                        let mut inner = slot.inner.lock().unwrap();
                        if inner.params.take().is_some() {
                            inner.rebuild(self, stream);
                            self.publish(slot, &inner);
                        }
                    }
                }
            }
            HostMsg::WindowTarget(target) => {
                self.state.lock().unwrap().window_target.clone_from(target);
            }
            HostMsg::GameRuns(runs) => {
                log::info!("displays: the host says that a game {}", if *runs { "runs" } else { "does not run" });
                self.game_message.store(if *runs { GAME_YES } else { GAME_NO }, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    fn on_params(&self, stream: u8, params: Option<DesktopParams>) {
        let Some(index) = stream_slot(stream) else { return };
        let slot = &self.slots[index];
        let mut inner = slot.inner.lock().unwrap();
        let label = stream_label(stream);
        match params {
            Some(p) => log::info!(
                "displays: the host offers {}x{} pixels ({}x{} points) for {label}, up to {} a second, {:.0} Mbps, mirrored: {}",
                p.size[0],
                p.size[1],
                p.points[0],
                p.points[1],
                p.max_fps,
                p.bitrate_bps as f64 / 1e6,
                p.flipped
            ),
            None => log::info!("displays: the host runs no video of {label} for this client"),
        }
        inner.params = params;
        inner.waiting_key = true;
        inner.rebuild(self, stream);
        self.publish(slot, &inner);
    }

    /// The network thread hands over a whole picture. The decode thread of its stream takes it.
    pub fn push_unit(&self, unit: Received) {
        if let Some(slot) = stream_slot(unit.meta.stream).map(|i| &self.slots[i]) {
            if let Some(sender) = slot.units.lock().unwrap().as_ref() {
                sender.send(unit).ok();
            }
        }
    }

    /// The decoder checks continuity when the next picture arrives.
    pub fn on_lost(&self, stream: u8, frame: u32) {
        if stream_slot(stream).is_some() {
            self.request_key_frame(stream, frame);
        }
    }

    fn request_key_frame(&self, stream: u8, frame: u32) {
        let Some(index) = stream_slot(stream) else { return };
        let mut uplink = self.uplink.lock().unwrap();
        uplink.key[index] = true;
        uplink.frame[index] = frame;
        uplink.dirty = true;
        drop(uplink);
        self.wake.notify_all();
    }

    /// The Mac's cursor moved on a display. The newest datagram wins.
    pub fn on_cursor(&self, stream: u8, cursor: Cursor) {
        if let Some(slot) = slot_of(stream).map(|i| &self.slots[i]) {
            let mut newest = slot.quick.cursor.lock().unwrap();
            if newest.is_none_or(|old| cursor.seq.wrapping_sub(old.seq) < u32::MAX / 2) {
                *newest = Some(cursor);
            }
        }
    }

    /// The composition makes the surface of a display or standalone window stream: its decoder starts when the stream is ready.
    pub fn set_surface(&self, stream: u8, surface: Option<ExternalSurface>) {
        let Some(index) = stream_slot(stream) else { return };
        *self.slots[index].quick.surface.lock().unwrap() = surface.clone();
        self.surface_gen.fetch_add(1, Ordering::Relaxed);
        let mut inner = self.slots[index].inner.lock().unwrap();
        log::info!("displays: the surface of {} {}", stream_label(stream), if surface.is_some() { "is there" } else { "is gone" });
        inner.surface = surface;
        inner.rebuild(self, stream);
    }

    /// Counts up whenever any surface is created or destroyed, so borrowed views can react promptly.
    pub fn surface_generation(&self) -> u64 {
        self.surface_gen.load(Ordering::Relaxed)
    }

    /// The owning `ExternalSurface` of a display or crop stream, for a borrowed view such as a lifted window.
    pub fn surface(&self, stream: u8) -> Option<ExternalSurface> {
        let index = stream_slot(stream)?;
        self.slots[index].quick.surface.lock().unwrap().clone()
    }

    /// What the panel of a display or crop stream needs. It never waits for the decoder.
    pub fn view(&self, stream: u8) -> View {
        match stream_slot(stream) {
            Some(index) => {
                let quick = &self.slots[index].quick;
                View { visible: quick.visible.load(Ordering::Relaxed), aspect: f32::from_bits(quick.aspect.load(Ordering::Relaxed)) }
            }
            None => View { visible: false, aspect: 16.0 / 9.0 },
        }
    }

    /// Where the Mac's cursor is on the picture of a display as u and v, when it is on the display.
    pub fn cursor(&self, stream: u8) -> Option<[f32; 2]> {
        let index = slot_of(stream)?;
        self.slots[index].quick.cursor.lock().unwrap().filter(|c| c.on).map(|c| [c.u, c.v])
    }

    /// Whether the cursor is part of the pictures of the display. The client then draws none.
    pub fn cursor_in_video(&self, stream: u8) -> bool {
        slot_of(stream).is_some_and(|index| self.slots[index].quick.cursor_in_video.load(Ordering::Relaxed))
    }

    /// Whether a game runs on the host, as the host said it. `None` before it says anything.
    pub fn game_runs(&self) -> Option<bool> {
        match self.game_message.load(Ordering::Relaxed) {
            GAME_YES => Some(true),
            GAME_NO => Some(false),
            _ => None,
        }
    }

    /// The list for the menu
    pub fn menu_view(&self) -> DisplaysView {
        let state = self.state.lock().unwrap();
        let infos: Vec<DisplayInfo> = state.list.as_ref().map(|list| list.displays.clone()).unwrap_or_default();
        let win_infos: Vec<LiftedWindow> = state.windows.clone();
        let can_add = state.list.as_ref().is_some_and(|l| l.can_add);
        let notice = state.list.as_ref().and_then(|l| l.notice.clone());
        drop(state);
        let displays = infos
            .into_iter()
            .map(|info| {
                let index = stream_slot(info.stream);
                let measured = index.map(|i| *self.slots[i].quick.measured.lock().unwrap()).unwrap_or_default();
                let streaming = index.is_some_and(|i| self.slots[i].quick.visible.load(Ordering::Relaxed));
                DisplayView { info, measured, streaming }
            })
            .collect();
        let windows = win_infos
            .into_iter()
            .map(|info| {
                let index = stream_slot(info.crop_stream);
                let measured = index.map(|i| *self.slots[i].quick.measured.lock().unwrap()).unwrap_or_default();
                let streaming = index.is_some_and(|i| self.slots[i].quick.visible.load(Ordering::Relaxed));
                WindowView { info, measured, streaming }
            })
            .collect();
        DisplaysView { displays, windows, can_add, notice }
    }

    /// Computes wishes for all existing shown displays and all shown standalone lifted windows
    /// (lifted windows whose parent display is hidden). Shared-swapchain lifted windows and hidden
    /// panels get `None`.
    pub fn existing_wishes(&self, layout: &Layout) -> [Option<DesktopWish>; STREAM_SLOTS] {
        let (listed_displays, lifted_windows) = {
            let state = self.state.lock().unwrap();
            let displays: Vec<u8> = state.list.as_ref().map(|l| l.displays.iter().map(|d| d.stream).collect()).unwrap_or_default();
            (displays, state.windows.clone())
        };
        let limit = [decoder_width(), launch_width()].into_iter().flatten().min();
        stream_wishes_of(layout, &listed_displays, &lifted_windows, limit)
    }

    /// The displays and standalone window streams that the user wants shown now: `None` for a
    /// hidden panel or a shared-swapchain window. The uplink thread sends the changes.
    pub fn set_wanted(&self, wanted: [Option<DesktopWish>; STREAM_SLOTS]) {
        let mut state = self.state.lock().unwrap();
        if state.wanted == wanted {
            return;
        }
        state.wanted = wanted;
        drop(state);
        self.uplink.lock().unwrap().dirty = true;
        self.wake.notify_all();
    }

    /// Asks the host whether the window under `[u, v]` on display `stream` can be lifted.
    pub fn probe_window(&self, stream: u8, at: [f32; 2]) {
        {
            let mut state = self.state.lock().unwrap();
            state.window_target = None;
            state.window_requests.push(WindowRequest::Probe { stream, at });
        }
        self.uplink.lock().unwrap().dirty = true;
        self.wake.notify_all();
    }

    /// Asks the host to lift the window under `[u, v]` on display `stream` onto a panel of its own.
    pub fn lift_window(&self, stream: u8, at: [f32; 2]) {
        {
            let mut state = self.state.lock().unwrap();
            state.window_target = None;
            state.window_requests.push(WindowRequest::Lift { stream, at });
        }
        self.uplink.lock().unwrap().dirty = true;
        self.wake.notify_all();
    }

    /// Asks the host to drop a lifted window and remove its panel.
    pub fn drop_window(&self, window_id: u32) {
        {
            let mut state = self.state.lock().unwrap();
            if state.focused_window == Some(window_id) {
                state.focused_window = None;
            }
            state.window_requests.push(WindowRequest::Drop { window_id });
        }
        self.uplink.lock().unwrap().dirty = true;
        self.wake.notify_all();
    }

    /// Asks the host to cut a free-style polygon from one display into a transparent PNG.
    pub fn request_cutout(&self, request: CutoutRequest) {
        self.state.lock().unwrap().cutout_requests.push(request);
        self.uplink.lock().unwrap().dirty = true;
        self.wake.notify_all();
    }

    /// Asks the host to raise and focus a lifted window when its panel gains focus.
    pub fn focus_window(&self, window_id: u32) {
        let should_send = {
            let mut state = self.state.lock().unwrap();
            if state.focused_window == Some(window_id) {
                false
            } else {
                state.focused_window = Some(window_id);
                state.window_requests.push(WindowRequest::Focus { window_id });
                true
            }
        };
        if should_send {
            self.uplink.lock().unwrap().dirty = true;
            self.wake.notify_all();
        }
    }

    /// Clears the last focused lifted window (for example after clicking on a display panel),
    /// so returning focus to a lifted window raises it again.
    pub fn clear_focused_window(&self) {
        self.state.lock().unwrap().focused_window = None;
    }

    /// Latest liftable window target reported by the host for a pointer probe, if any.
    pub fn window_target(&self) -> Option<WindowTarget> {
        self.state.lock().unwrap().window_target.clone()
    }

    /// Clears the cached pointer probe target (when the display pointer menu closes).
    pub fn clear_window_target(&self) {
        self.state.lock().unwrap().window_target = None;
    }

    /// Current lifted windows tracked by the host.
    pub fn lifted_windows(&self) -> Vec<LiftedWindow> {
        self.state.lock().unwrap().windows.clone()
    }

    /// Latest metadata and bounds for one lifted window, if still open.
    pub fn lifted_window(&self, window_id: u32) -> Option<LiftedWindow> {
        self.state.lock().unwrap().windows.iter().find(|w| w.window_id == window_id).cloned()
    }

    /// Changes what the controllers do at a display's panel. What the host should hear then follows
    /// from the mapping, and goes out when it differs from what went last.
    pub fn update_pointers(&self, stream: u8, change: impl FnOnce(&mut Pointers)) {
        let Some(index) = slot_of(stream) else { return };
        // The console's lock must not be taken under the uplink's
        let controls = hub().controls();
        let mut uplink = self.uplink.lock().unwrap();
        change(&mut uplink.pointers[index]);
        let pointer = uplink.pointers[index].now(&controls);
        self.send_if_changed(index, uplink, pointer);
    }

    /// Forgets what the controllers did at a display's panel: nothing points at it and no button is down.
    pub fn reset_pointers(&self, stream: u8) {
        let Some(index) = slot_of(stream) else { return };
        let mut uplink = self.uplink.lock().unwrap();
        uplink.pointers[index] = Pointers::default();
        self.send_if_changed(index, uplink, PointerNow::default());
    }

    /// Sets the pointer that goes to the host, for the pointer test, which has no controller.
    pub fn set_pointer(&self, stream: u8, pointer: PointerNow) {
        let Some(index) = slot_of(stream) else { return };
        let uplink = self.uplink.lock().unwrap();
        self.send_if_changed(index, uplink, pointer);
    }

    /// The pointer goes to the host when it differs from the one that went last.
    fn send_if_changed(&self, index: usize, mut uplink: std::sync::MutexGuard<'_, Uplink>, pointer: PointerNow) {
        if pointer.differs(&uplink.pointer[index]) || pointer.busy() != uplink.pointer[index].busy() {
            uplink.pointer[index] = pointer;
            uplink.pointer_dirty[index] = true;
            uplink.dirty = true;
            drop(uplink);
            self.wake.notify_all();
        }
    }

    /// A controller's ray on a display surface or lifted window panel, returning the mapped
    /// normalized `[u, v]` on the display.
    pub fn on_pointer_event_cropped(
        &self,
        stream: u8,
        event: &PointerEvent,
        size: [f32; 2],
        source_rect: Option<[f32; 4]>,
        surface: PointerSurface,
    ) -> [f32; 2] {
        let at = map_pointer([event.position.x, event.position.y], size, source_rect);
        let hand = if event.id.0 == 1 { Hand::Left } else { Hand::Right };
        self.update_pointers(stream, |pointers| pointers.on_event(hand, event.kind, at, surface));
        at
    }

    /// The user asks the host to add a display.
    pub fn request_add(&self) {
        self.state.lock().unwrap().adds += 1;
        self.uplink.lock().unwrap().dirty = true;
        self.wake.notify_all();
    }

    /// The user asks the host to remove an added display.
    pub fn request_remove(&self, stream: u8) {
        self.state.lock().unwrap().removes.push(stream);
        self.uplink.lock().unwrap().dirty = true;
        self.wake.notify_all();
    }

    /// The streams that the host lists and the number of the session, for the layout: `None` before
    /// the session's first list.
    pub fn listed_streams(&self) -> Option<(u64, Vec<u8>)> {
        let state = self.state.lock().unwrap();
        state.list.as_ref().map(|list| (self.session.load(Ordering::Relaxed), list.displays.iter().map(|d| d.stream).collect()))
    }

    /// The lines of the stats panel: a label and a value for each display or crop stream that runs.
    pub fn stat_lines(&self) -> Vec<(&'static str, String)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                // The decoder holds `Inner` while it waits for an input buffer: the line is then
                // the one last made
                let inner = slot.inner.try_lock().ok()?;
                let line = lines_of(index, &inner)?;
                let label = if index == 0 {
                    "Desktop"
                } else if index < SLOTS {
                    "Display"
                } else {
                    "Window"
                };
                Some((label, line))
            })
            .collect()
    }
}

impl Inner {
    /// Makes the decoder that the state calls for, or drops the one that it does not. A decoder
    /// is made when the surface, the stream and its parameter sets are all there.
    fn rebuild(&mut self, owner: &Displays, stream: u8) {
        let wanted = match (&self.surface, self.params) {
            (Some(surface), Some(p)) if self.active && !self.config.is_empty() => Some((surface.clone(), p.size)),
            _ => None,
        };
        if wanted == self.built_for && (wanted.is_none() || self.decoder.is_some()) {
            return;
        }
        // The old decoder stops writing to the surface before the new one starts
        self.decoder = None;
        self.frames = None;
        self.built_for = None;
        let (Some((surface, size)), Some(params)) = (wanted, self.params) else { return };
        let codec = match params.codec {
            Codec::H264 => VideoCodec::H264,
            Codec::Hevc | Codec::Eac => VideoCodec::Hevc,
            Codec::Av1 => VideoCodec::Av1,
        };
        // This decoder has a thread of its own, so it may wait longer for an input buffer than the
        // default 4 ms: a picture that is refused breaks the chain and costs a key frame
        let mut config = DecoderConfig::new(codec, size[0], size[1], DecoderOutput::Surface(surface.clone()));
        config.input_wait = INPUT_WAIT;
        match VideoDecoder::new(config) {
            Ok(decoder) => {
                log::info!("displays: decoder of {} started for {}x{}", stream_label(stream), size[0], size[1]);
                self.frames = Some(decoder.frames());
                self.decoder = Some(decoder);
                self.built_for = Some((surface, size));
                self.decoder_error = None;
                self.waiting_key = true;
                self.last_frame = None;
                // The host sends a key frame when the wish comes and when it hears of a loss
                self.counts.key_requests += 1;
                if let Some(index) = stream_slot(stream) {
                    let mut uplink = owner.uplink.lock().unwrap();
                    uplink.key[index] = true;
                    uplink.dirty = true;
                }
                owner.wake.notify_all();
            }
            Err(e) => {
                log::warn!("displays: no decoder for {}: {e}", stream_label(stream));
                self.decoder_error = Some(e.to_string());
            }
        }
    }

    fn on_unit(&mut self, owner: &Displays, stream: u8, unit: &Received) {
        let meta = &unit.meta;
        self.counts.units += 1;
        self.counts.bytes += unit.payload().len() as u64;
        self.counts.key_units += u64::from(meta.key);
        let in_order = self.last_frame.is_none_or(|last| meta.frame == last.wrapping_add(1));
        self.last_frame = Some(meta.frame);
        if let Some(index) = stream_slot(stream) {
            owner.uplink.lock().unwrap().frame[index] = meta.frame;
        }
        if meta.key {
            self.waiting_key = false;
        } else if !in_order {
            self.waiting_key = true;
        }
        if !meta.key && self.waiting_key {
            self.counts.skipped += 1;
            self.counts.key_requests += 1;
            owner.request_key_frame(stream, meta.frame);
            return;
        }
        let Some(decoder) = self.decoder.as_mut() else {
            self.counts.skipped += 1;
            return;
        };
        // The decoder wants the parameter sets in front of each key frame
        let mut with_config;
        let data: &[u8] = if meta.key {
            with_config = Vec::with_capacity(self.config.len() + unit.payload().len());
            with_config.extend_from_slice(&self.config);
            with_config.extend_from_slice(unit.payload());
            &with_config
        } else {
            unit.payload()
        };
        // The timestamp rises from one picture to the next
        let pts_us = (unit.completed / 1000).max(self.last_pts_us + 1);
        self.last_pts_us = pts_us;
        match decoder.submit(AccessUnit { data, timestamp: Duration::from_micros(pts_us), metadata: u64::from(meta.frame) }) {
            Ok(()) => self.counts.submitted += 1,
            Err(e) => {
                self.counts.refused += 1;
                if !matches!(e, DecoderError::Full) {
                    log::warn!("displays: the decoder of {} refused picture {}: {e}", stream_label(stream), meta.frame);
                }
                self.waiting_key = true;
                self.counts.key_requests += 1;
                owner.request_key_frame(stream, meta.frame);
            }
        }
    }
}

/// The numbers for the stats panel and the log, for one display.
#[derive(Clone, Debug, Default, PartialEq)]
struct Stats {
    running: bool,
    size: [u32; 2],
    received_fps: f32,
    decoded_fps: f32,
    mbps: f32,
    decode_mean_ms: f32,
    decode_last_ms: f32,
    decode_max_ms: f32,
    dropped: u64,
    late: u64,
    skipped: u64,
    refused: u64,
    key_requests: u64,
    error: Option<String>,
}

/// Remembers the counts at the last look, so the next look gives rates.
struct Rates {
    at: Instant,
    units: u64,
    bytes: u64,
    decoded: u64,
    /// The decoder's own count starts from 0 with each decoder
    decoder_decoded: u64,
    /// Pictures that the decoders output in all, as of the last look
    decoded_before: u64,
}

impl Rates {
    fn new() -> Self {
        Self { at: Instant::now(), units: 0, bytes: 0, decoded: 0, decoder_decoded: 0, decoded_before: 0 }
    }

    fn look(&mut self, inner: &Inner) -> Stats {
        let seconds = self.at.elapsed().as_secs_f32().max(1e-3);
        self.at = Instant::now();
        let decoder = inner.frames.as_ref().map(DecodedFrames::stats).unwrap_or_default();
        self.decoded += if decoder.decoded >= self.decoder_decoded { decoder.decoded - self.decoder_decoded } else { decoder.decoded };
        self.decoder_decoded = decoder.decoded;
        let c = &inner.counts;
        let ms = |d: Duration| d.as_secs_f32() * 1000.0;
        let stats = Stats {
            running: inner.decoder.is_some(),
            size: inner.params.map_or([0, 0], |p| p.size),
            received_fps: c.units.saturating_sub(self.units) as f32 / seconds,
            decoded_fps: self.decoded.saturating_sub(self.decoded_before) as f32 / seconds,
            mbps: c.bytes.saturating_sub(self.bytes) as f32 * 8.0 / 1e6 / seconds,
            decode_mean_ms: ms(decoder.mean_decode),
            decode_last_ms: ms(decoder.last_decode),
            decode_max_ms: ms(decoder.max_decode),
            dropped: decoder.dropped,
            late: decoder.late,
            skipped: c.skipped,
            refused: c.refused,
            key_requests: c.key_requests,
            error: inner.decoder_error.clone(),
        };
        self.units = c.units;
        self.bytes = c.bytes;
        self.decoded_before = self.decoded;
        stats
    }
}

fn lines_of(index: usize, inner: &Inner) -> Option<String> {
    let params = inner.params.filter(|_| inner.active)?;
    let decoder = inner.frames.as_ref().map(DecodedFrames::stats).unwrap_or_default();
    let ms = |d: Duration| d.as_secs_f32() * 1000.0;
    let c = &inner.counts;
    let state = match (&inner.decoder_error, inner.decoder.is_some()) {
        (Some(e), _) => format!("no decoder: {e}"),
        (None, true) => "decoding".to_string(),
        (None, false) => "waiting for the surface or the stream".to_string(),
    };
    Some(format!(
        "{}{state}; {}x{} pixels; {} pictures ({} key, {} skipped, {} refused), {:.1} MB; decoder {} decoded, {:.2} ms mean, {:.2} ms last, {:.2} ms longest, {} dropped",
        if index == 0 {
            String::new()
        } else if index < SLOTS {
            format!("{}: ", index + 1)
        } else {
            format!("{}: ", index - SLOTS + 1)
        },
        params.size[0],
        params.size[1],
        c.units,
        c.key_units,
        c.skipped,
        c.refused,
        c.bytes as f64 / 1e6,
        decoder.decoded,
        ms(decoder.mean_decode),
        ms(decoder.last_decode),
        ms(decoder.max_decode),
        decoder.dropped,
    ))
}

/// Takes the pictures of one display or crop stream from the network threads and feeds its decoder
/// until the session ends. It also logs the stream's numbers.
pub fn decode_loop(stream: u8, units: &mpsc::Receiver<Received>, stop: &AtomicBool) {
    let Some(index) = stream_slot(stream) else { return };
    let owner = displays();
    let slot = &owner.slots[index];
    let mut rates = Rates::new();
    let mut log_at = Instant::now();
    let label = stream_label(stream);
    while !stop.load(Ordering::Relaxed) {
        // A display or crop stream that is not shown gets no picture: the thread only wakes to look at `stop`
        match units.recv_timeout(Duration::from_millis(250)) {
            Ok(unit) => slot.inner.lock().unwrap().on_unit(owner, stream, &unit),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if log_at.elapsed() >= LOG_EVERY {
            log_at = Instant::now();
            let s = rates.look(&slot.inner.lock().unwrap());
            *slot.quick.measured.lock().unwrap() = Measured {
                size: (s.size != [0, 0]).then_some(s.size),
                received_fps: s.received_fps,
                decoded_fps: s.decoded_fps,
                mbps: s.mbps,
                decode_ms: s.decode_mean_ms,
            };
            if s.size != [0, 0] && (s.received_fps > 0.0 || s.running) {
                log::info!(
                    "displays: {label}: {:.1} pictures/s received and {:.1}/s decoded of {}x{}, {:.1} Mbps, decoder {} (decode {:.2} ms mean, {:.2} ms last, {:.2} ms longest, {} dropped, {} late), {} skipped, {} refused, {} key requests{}",
                    s.received_fps,
                    s.decoded_fps,
                    s.size[0],
                    s.size[1],
                    s.mbps,
                    if s.running { "runs" } else { "waits" },
                    s.decode_mean_ms,
                    s.decode_last_ms,
                    s.decode_max_ms,
                    s.dropped,
                    s.late,
                    s.skipped,
                    s.refused,
                    s.key_requests,
                    s.error.map_or(String::new(), |e| format!(", {e}"))
                );
            }
        }
    }
}

/// The widest picture that the headset's decoder takes, once asked.
fn decoder_width() -> Option<u32> {
    static WIDTH: OnceLock<Option<u32>> = OnceLock::new();
    *WIDTH.get_or_init(|| VideoDecoder::capabilities(VideoCodec::Hevc).ok().and_then(|limits| limits.max_width))
}

/// What the client asks of each display that shows in `layout`: `None` for the others. A display that
/// is not shown is not asked for, and costs the Mac and the headset nothing.
pub fn wishes_of(layout: &Layout) -> [Option<DesktopWish>; SLOTS] {
    let shown = layout.displays_shown();
    let mut wishes = [None; SLOTS];
    // A test may ask for less than the rules do (`desktop_width`)
    let limit = [decoder_width(), launch_width()].into_iter().flatten().min();
    for &stream in &shown {
        if let Some(index) = slot_of(stream) {
            wishes[index] = Some(wish_for(place_of(layout, stream), layout.in_game(), shown.len(), limit));
        }
    }
    wishes
}

/// Unified stream wishes across shown displays and shown standalone lifted windows (those whose
/// parent display is hidden). Shared-swapchain lifted windows and hidden panels get `None`.
/// Standalone lifted window streams share the same multi-stream and in-game caps as displays.
pub fn stream_wishes_of(
    layout: &Layout,
    listed_displays: &[u8],
    lifted_windows: &[LiftedWindow],
    limit: Option<u32>,
) -> [Option<DesktopWish>; STREAM_SLOTS] {
    let shown_displays: Vec<u8> = layout
        .displays_shown()
        .into_iter()
        .filter(|stream| listed_displays.contains(stream))
        .collect();
    let standalone_windows: Vec<&LiftedWindow> = lifted_windows
        .iter()
        .filter(|w| layout.shown(PanelId::Window(w.window_id)) && !shown_displays.contains(&w.parent_stream))
        .collect();
    let total_streams = shown_displays.len() + standalone_windows.len();
    let mut wishes = [None; STREAM_SLOTS];
    for &stream in &shown_displays {
        if let Some(index) = slot_of(stream) {
            wishes[index] = Some(wish_for(place_of(layout, stream), layout.in_game(), total_streams, limit));
        }
    }
    for win in standalone_windows {
        if let Some(index) = stream_slot(win.crop_stream) {
            wishes[index] = Some(wish_for(crate::display_wish::Place::Room, layout.in_game(), total_streams, limit));
        }
    }
    wishes
}

/// The widest picture that the launch extra `desktop_width` allows, for a test
fn launch_width() -> Option<u32> {
    crate::launch::args().int("desktop_width").and_then(|width| u32::try_from(width).ok()).filter(|&width| width >= 640)
}

/// The datagram for the mouse on a display
fn pointer_datagram(stream: u8, seq: u32, pointer: &PointerNow) -> ClientDatagram {
    ClientDatagram::DisplayMouse {
        stream,
        mouse: Mouse { seq, sent: cranvr_proto::clock::now_ns(), hit: pointer.hit, buttons: pointer.buttons, scroll: pointer.scroll },
    }
}

/// The wish that ends a display's video.
const NO_WISH: DesktopWish = DesktopWish { enabled: false, max_width: 0, max_fps: 0 };

/// Sends the wishes, the requests to add and remove a display, lifted-window requests and the
/// requests for key frames, until the session ends. It also logs, every few seconds, what all
/// displays and crop streams cost: a game with nothing shown logs zero pictures.
pub fn uplink(link: &ClientLink, stop: &AtomicBool) {
    let owner = displays();
    if !owner.slots[0].inner.lock().unwrap().active || crate::launch::args().boolean("desktop") == Some(false) {
        return;
    }
    let mut last_key = [Instant::now() - KEY_REQUEST_GAP; STREAM_SLOTS];
    let mut last_send = [Instant::now(); SLOTS];
    let mut seq = [0u32; SLOTS];
    let mut pointers_sent = 0u64;
    let (mut summary_at, mut seen) = (Instant::now(), (0u64, 0u64));
    while !stop.load(Ordering::Relaxed) {
        // With no stream wished nothing needs the 20 ms turns (a key frame, a pointer's keep-alive): every
        // change wakes the loop at once, so it sleeps longer then
        let idle = {
            let state = owner.state.lock().unwrap();
            state.wanted.iter().all(Option::is_none) && state.window_requests.is_empty() && state.cutout_requests.is_empty()
        };
        let (keys, frames, pointers, pointer_dirty) = {
            let guard = owner.uplink.lock().unwrap();
            let (mut uplink, _) = owner.wake.wait_timeout_while(guard, if idle { IDLE_TURN } else { Duration::from_millis(20) }, |u| !u.dirty).unwrap();
            // A request for a key frame waits in `uplink.key` until it went out: it may come before the
            // gap since the last request has passed. The next turn of the loop, at most 20 ms later, sees it.
            uplink.dirty = false;
            (uplink.key, uplink.frame, uplink.pointer, std::mem::take(&mut uplink.pointer_dirty))
        };
        // The wishes that changed, the displays to add/remove and any window requests
        let (changes, adds, removes, window_requests, cutout_requests) = {
            let mut state = owner.state.lock().unwrap();
            let mut changes = Vec::new();
            for index in 0..STREAM_SLOTS {
                let wanted = state.wanted[index];
                match state.sent[index] {
                    Some(sent) if sent == wanted => {}
                    // Nothing was asked for yet, so there is nothing to end
                    None if wanted.is_none() => state.sent[index] = Some(None),
                    _ => {
                        state.sent[index] = Some(wanted);
                        changes.push((stream_of_slot(index), wanted));
                    }
                }
            }
            (
                changes,
                std::mem::take(&mut state.adds),
                std::mem::take(&mut state.removes),
                std::mem::take(&mut state.window_requests),
                std::mem::take(&mut state.cutout_requests),
            )
        };
        for (stream, wanted) in changes {
            let wish = wanted.unwrap_or(NO_WISH);
            log::info!(
                "displays: {} the video of {}{}",
                if wish.enabled { "asking for" } else { "ending" },
                stream_label(stream),
                if wish.enabled { format!(" at up to {} pixels across and {} pictures a second", wish.max_width, wish.max_fps) } else { String::new() }
            );
            link.duplex.send_control(&ClientMsg::DisplayWish { stream, wish }).ok();
        }
        for _ in 0..adds {
            link.duplex.send_control(&ClientMsg::Display(DisplayRequest::Add)).ok();
        }
        for stream in removes {
            link.duplex.send_control(&ClientMsg::Display(DisplayRequest::Remove { stream })).ok();
        }
        for request in window_requests {
            link.duplex.send_control(&ClientMsg::Window(request)).ok();
        }
        for request in cutout_requests {
            link.duplex.send_control(&ClientMsg::ScreenCutout(request)).ok();
        }
        for index in 0..STREAM_SLOTS {
            if keys[index] && last_key[index].elapsed() >= KEY_REQUEST_GAP {
                last_key[index] = Instant::now();
                link.duplex.send_control(&ClientMsg::RequestKeyFrame { stream: stream_of_slot(index), frame: frames[index] }).ok();
                owner.uplink.lock().unwrap().key[index] = false;
            }
        }
        for index in 0..SLOTS {
            let pointer = pointers[index];
            if pointer_dirty[index] || (pointer.busy() && last_send[index].elapsed() >= POINTER_KEEPALIVE) {
                last_send[index] = Instant::now();
                let datagram = pointer_datagram(display_stream(index as u8), seq[index], &pointer);
                seq[index] = seq[index].wrapping_add(1);
                link.duplex.send_datagram(&datagram).ok();
                pointers_sent += 1;
            }
        }
        if summary_at.elapsed() >= SUMMARY_EVERY {
            summary_at = Instant::now();
            let (received, submitted, wished) = owner.totals();
            log::info!(
                "displays: {wished} wished; in the last {} s: {} pictures received, {} sent to a decoder; {pointers_sent} pointer datagrams sent in all",
                SUMMARY_EVERY.as_secs(),
                received.saturating_sub(seen.0),
                submitted.saturating_sub(seen.1)
            );
            seen = (received, submitted);
        }
    }
}

impl Displays {
    /// Pictures that arrived and pictures that went into a decoder, since the session began, and the
    /// number of displays that the client wishes now.
    fn totals(&self) -> (u64, u64, usize) {
        let mut sum = (0, 0);
        for slot in &self.slots {
            if let Ok(inner) = slot.inner.try_lock() {
                sum = (sum.0 + inner.counts.units, sum.1 + inner.counts.submitted);
            }
        }
        (sum.0, sum.1, self.state.lock().unwrap().wanted.iter().flatten().count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranpose::PointerButton;
    use cranvr_proto::{message::DESKTOP_STREAM, wire::Codec};

    fn params(stream: u8) -> DesktopParams {
        DesktopParams {
            stream,
            codec: Codec::Hevc,
            size: [3840, 2160],
            points: [1920.0, 1080.0],
            max_fps: 60.0,
            bitrate_bps: 40_000_000,
            full_range: true,
            flipped: false,
            cursor_in_video: true,
        }
    }

    fn info(stream: u8, removable: bool) -> DisplayInfo {
        DisplayInfo { stream, name: format!("Display {}", stream - DESKTOP_STREAM + 1), points: [1920, 1080], removable }
    }

    fn wish(width: u32) -> DesktopWish {
        DesktopWish { enabled: true, max_width: width, max_fps: 30 }
    }

    /// A set of displays that no other test shares, in a session that shows displays
    fn fresh() -> Displays {
        let owner = Displays::new();
        let _units = owner.session_start(true);
        owner
    }

    #[test]
    fn the_host_says_that_a_game_runs() {
        let owner = fresh();
        assert_eq!(owner.game_runs(), None);
        owner.on_message(&HostMsg::GameRuns(true));
        assert_eq!(owner.game_runs(), Some(true));
        owner.on_message(&HostMsg::GameRuns(false));
        assert_eq!(owner.game_runs(), Some(false));
        // A new session knows nothing of a game
        owner.session_end();
        assert_eq!(owner.game_runs(), None);
    }

    #[test]
    fn the_menu_lists_the_hosts_displays() {
        let owner = fresh();
        assert!(owner.menu_view().displays.is_empty());
        owner.on_message(&HostMsg::Displays(DisplayList { displays: vec![info(1, false), info(2, true)], can_add: true, notice: Some("one".into()) }));
        let view = owner.menu_view();
        assert_eq!(view.displays.iter().map(|d| d.info.stream).collect::<Vec<_>>(), vec![1, 2]);
        assert!(view.can_add);
        assert_eq!(view.notice.as_deref(), Some("one"));
        let (session, streams) = owner.listed_streams().unwrap();
        assert_eq!(streams, vec![1, 2]);
        // The next session lists nothing until its host does, and its lists carry a new number
        owner.session_end();
        let _units = owner.session_start(false);
        assert_eq!(owner.listed_streams(), None);
        owner.on_message(&HostMsg::Displays(DisplayList { displays: vec![info(1, false)], can_add: false, notice: None }));
        assert_eq!(owner.listed_streams(), Some((session + 1, vec![1])));
    }

    #[test]
    fn only_the_displays_that_exist_are_asked_for() {
        let mut layout = Layout::default();
        layout.follow_host(Some((1, vec![1, 2, 3])));
        layout.set_shown(PanelId::Display(1), true);
        layout.set_shown(PanelId::Display(2), true);
        layout.set_shown(PanelId::Display(3), true);
        // Before the host's list no display exists
        let owner = fresh();
        assert_eq!(owner.existing_wishes(&layout), [None; STREAM_SLOTS]);
        owner.on_message(&HostMsg::Displays(DisplayList { displays: vec![info(1, false), info(3, true)], can_add: false, notice: None }));
        let wishes = owner.existing_wishes(&layout);
        assert!(wishes[0].is_some() && wishes[1].is_none() && wishes[2].is_some() && wishes[3].is_none());
    }

    #[test]
    fn a_display_that_leaves_the_list_loses_its_stream() {
        let owner = fresh();
        owner.on_message(&HostMsg::DisplayStream { stream: 2, params: Some(params(2)) });
        assert!(owner.slots[1].quick.params.lock().unwrap().is_some());
        owner.on_message(&HostMsg::Displays(DisplayList { displays: vec![info(1, false)], can_add: true, notice: None }));
        assert!(owner.slots[1].quick.params.lock().unwrap().is_none());
        assert!(!owner.view(2).visible);
    }

    #[test]
    fn a_change_of_the_wish_and_a_request_to_add_wake_the_uplink() {
        let owner = fresh();
        owner.uplink.lock().unwrap().dirty = false;
        owner.set_wanted([None; STREAM_SLOTS]);
        assert!(!owner.uplink.lock().unwrap().dirty, "the same wish is nothing new");
        let mut wanted = [None; STREAM_SLOTS];
        wanted[0] = Some(wish(2560));
        owner.set_wanted(wanted);
        assert!(owner.uplink.lock().unwrap().dirty);
        owner.uplink.lock().unwrap().dirty = false;
        owner.request_add();
        owner.request_remove(3);
        let state = owner.state.lock().unwrap();
        assert_eq!((state.adds, state.removes.clone()), (1, vec![3]));
        assert!(owner.uplink.lock().unwrap().dirty);
    }

    #[test]
    fn lifted_window_wishes_zero_stream_when_parent_shown_or_hidden_and_caps_in_game() {
        let mut layout = Layout::default();
        layout.follow_host(Some((1, vec![1])));
        layout.follow_windows(&[42], true);
        let win = LiftedWindow {
            window_id: 42,
            parent_stream: DESKTOP_STREAM,
            crop_stream: window_stream(0),
            title: "Terminal".into(),
            bounds_uv: [0.25, 0.25, 0.75, 0.75],
            size_px: [1600, 1000],
            points: [800, 500],
        };
        // Parent display shown -> shared swapchain -> crop stream gets None!
        let shared = stream_wishes_of(&layout, &[1], std::slice::from_ref(&win), None);
        assert!(shared[0].is_some() && shared[SLOTS].is_none());

        // Parent display hidden -> standalone crop stream wished at full room rate!
        layout.set_shown(PanelId::Display(DESKTOP_STREAM), false);
        let standalone = stream_wishes_of(&layout, &[1], std::slice::from_ref(&win), None);
        assert!(standalone[0].is_none());
        assert_eq!(standalone[SLOTS].map(|w| (w.max_width, w.max_fps)), Some((3840, 60)));

        // Lifted window hidden -> 0 streams wished!
        layout.set_shown(PanelId::Window(42), false);
        let hidden = stream_wishes_of(&layout, &[1], std::slice::from_ref(&win), None);
        assert!(hidden.iter().all(Option::is_none));

        // During a game -> standalone crop stream follows the same cap as displays (2560 @ 30)!
        layout.set_in_game(true);
        layout.set_shown(PanelId::Window(42), true);
        let in_game = stream_wishes_of(&layout, &[1], std::slice::from_ref(&win), None);
        assert!(in_game[0].is_none());
        assert_eq!(in_game[SLOTS].map(|w| (w.max_width, w.max_fps)), Some((2560, 30)));
    }

    #[test]
    fn a_pointer_goes_to_the_display_that_the_ray_is_on() {
        let owner = fresh();
        owner.uplink.lock().unwrap().pointer_dirty = [false; SLOTS];
        owner.update_pointers(3, |pointers| pointers.on_event(Hand::Right, PointerEventKind::Enter, [0.5, 0.5], PointerSurface::Panel));
        let uplink = owner.uplink.lock().unwrap();
        assert_eq!(uplink.pointer_dirty, [false, false, true, false]);
        assert_eq!(uplink.pointer[2].hit, Some([0.5, 0.5]));
        drop(uplink);
        // A stream that is no display's changes nothing
        owner.update_pointers(0, |pointers| pointers.on_event(Hand::Right, PointerEventKind::Enter, [0.1, 0.1], PointerSurface::Panel));
        assert_eq!(owner.uplink.lock().unwrap().pointer_dirty, [false, false, true, false]);
        // A ray that leaves lets the display's pointer go
        owner.reset_pointers(3);
        assert_eq!(owner.uplink.lock().unwrap().pointer[2], PointerNow::default());
    }

    #[test]
    fn the_cursor_of_a_display_is_the_newest_datagram_on_the_display() {
        let owner = fresh();
        owner.on_cursor(2, Cursor { seq: 5, u: 0.2, v: 0.3, on: true });
        owner.on_cursor(2, Cursor { seq: 4, u: 0.9, v: 0.9, on: true });
        assert_eq!(owner.cursor(2), Some([0.2, 0.3]));
        owner.on_cursor(2, Cursor { seq: 6, u: 0.25, v: 0.3, on: true });
        assert_eq!(owner.cursor(2), Some([0.25, 0.3]));
        owner.on_cursor(2, Cursor { seq: 7, u: 0.0, v: 0.0, on: false });
        assert_eq!(owner.cursor(2), None);
        assert_eq!(owner.cursor(1), None);
    }

    const AT: [f32; 2] = [0.25, 0.75];

    fn now(pointers: &Pointers) -> PointerNow {
        pointers.now(&Controls::default())
    }

    fn panel_event(pointers: &mut Pointers, hand: Hand, kind: PointerEventKind, at: [f32; 2]) {
        pointers.on_event(hand, kind, at, PointerSurface::Panel);
    }

    fn pointing(hand: Hand, at: [f32; 2]) -> Pointers {
        let mut pointers = Pointers::default();
        panel_event(&mut pointers, hand, PointerEventKind::Enter, at);
        pointers
    }

    #[test]
    fn exit_from_display_panel_does_not_drop_active_hover_on_lifted_window() {
        let mut pointers = pointing(Hand::Right, [0.4, 0.4]);
        pointers.on_event(Hand::Right, PointerEventKind::Enter, [0.45, 0.45], PointerSurface::Window(1));
        pointers.on_event(Hand::Right, PointerEventKind::Exit, [0.4, 0.4], PointerSurface::Panel);
        assert_eq!(now(&pointers).hit, Some([0.45, 0.45]));
        pointers.on_event(Hand::Right, PointerEventKind::Exit, [0.45, 0.45], PointerSurface::Window(1));
        assert_eq!(now(&pointers).hit, None);
    }

    #[test]
    fn pointer_events_on_cropped_panel_map_linearly_into_crop_coordinates() {
        let crop = Some([0.4, 0.2, 0.6, 0.4]);
        let size = [800.0, 450.0];
        assert_eq!(map_pointer([0.0, 0.0], size, crop), [0.4, 0.2]);
        let mid = map_pointer([400.0, 225.0], size, crop);
        assert!((mid[0] - 0.5).abs() < 1e-5 && (mid[1] - 0.3).abs() < 1e-5, "{mid:?}");
        assert_eq!(map_pointer([800.0, 450.0], size, crop), [0.6, 0.4]);
        let full = map_pointer([200.0, 225.0], size, None);
        assert!((full[0] - 0.25).abs() < 1e-5 && (full[1] - 0.5).abs() < 1e-5, "{full:?}");
    }

    #[test]
    fn a_ray_on_the_surface_is_a_point_on_the_picture_a_press_and_a_release() {
        assert_eq!(now(&Pointers::default()), PointerNow::default());
        let mut pointers = pointing(Hand::Right, AT);
        assert_eq!(now(&pointers), PointerNow { hit: Some(AT), buttons: 0, scroll: [0.0; 2] });
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Move, [0.3, 0.7]);
        assert_eq!(now(&pointers).hit, Some([0.3, 0.7]));
        // The trigger is the left button in the standard mapping
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Down, [0.3, 0.7]);
        assert_eq!(now(&pointers).buttons, mouse::LEFT);
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Up, [0.3, 0.7]);
        assert_eq!((now(&pointers).buttons, now(&pointers).hit), (0, Some([0.3, 0.7])));
        // The ray leaves: nothing points and nothing presses
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Exit, [0.3, 0.7]);
        assert_eq!(now(&pointers), PointerNow::default());
        assert!(!PointerNow::default().busy() && PointerNow { hit: Some(AT), ..PointerNow::default() }.busy());
    }

    #[test]
    fn each_input_that_cranpose_reports_is_looked_up_in_the_mapping_of_its_hand() {
        let mut pointers = pointing(Hand::Right, AT);
        let press = |pointers: &mut Pointers, button| panel_event(pointers, Hand::Right, PointerEventKind::ButtonDown(button), AT);
        // A is the right button and the press of the stick is the middle button
        press(&mut pointers, PointerButton::Secondary);
        assert_eq!(now(&pointers).buttons, mouse::RIGHT);
        press(&mut pointers, PointerButton::Middle);
        assert_eq!(now(&pointers).buttons, mouse::RIGHT | mouse::MIDDLE);
        // The grip and the second face button do nothing mouse-like in the standard mapping
        press(&mut pointers, PointerButton::Back);
        press(&mut pointers, PointerButton::Forward);
        assert_eq!(now(&pointers).buttons, mouse::RIGHT | mouse::MIDDLE);
        panel_event(&mut pointers, Hand::Right, PointerEventKind::ButtonUp(PointerButton::Secondary), AT);
        assert_eq!(now(&pointers).buttons, mouse::MIDDLE);
        // The user gives each hand its own mapping: the right trigger is the right button, and the
        // left controller's X is the left button
        let mut controls = Controls::default();
        controls.set(Hand::Right, Control::Trigger, ControlAction::RightClick);
        controls.set(Hand::Left, Control::Primary, ControlAction::LeftClick);
        let mut right = pointing(Hand::Right, AT);
        panel_event(&mut right, Hand::Right, PointerEventKind::Down, AT);
        assert_eq!(right.now(&controls).buttons, mouse::RIGHT);
        let mut left = pointing(Hand::Left, AT);
        panel_event(&mut left, Hand::Left, PointerEventKind::ButtonDown(PointerButton::Secondary), AT);
        assert_eq!(left.now(&controls).buttons, mouse::LEFT);
        assert_eq!(left.now(&Controls::default()).buttons, mouse::RIGHT, "the right hand's mapping did not leak into the left's");
        // An input whose action is not a mouse button presses nothing
        let mut headset = Controls::default();
        headset.set(Hand::Right, Control::Primary, ControlAction::Recenter);
        assert_eq!(pointers.now(&headset).buttons, mouse::MIDDLE);
    }

    #[test]
    fn the_mac_has_one_mouse_and_one_controller_owns_it() {
        let mut pointers = pointing(Hand::Left, [0.2, 0.2]);
        // The second controller to point does not take it
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Enter, [0.8, 0.8]);
        assert_eq!(now(&pointers).hit, Some([0.2, 0.2]));
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Move, [0.81, 0.8]);
        assert_eq!(now(&pointers).hit, Some([0.2, 0.2]));
        // A press takes it
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Down, [0.81, 0.8]);
        assert_eq!((now(&pointers).hit, now(&pointers).buttons), (Some([0.81, 0.8]), mouse::LEFT));
        // While the right controller holds a button, a press of the left does not take the mouse
        panel_event(&mut pointers, Hand::Left, PointerEventKind::Down, [0.2, 0.2]);
        assert_eq!((now(&pointers).hit, now(&pointers).buttons), (Some([0.81, 0.8]), mouse::LEFT));
        // The right lets go, and the left's next press takes it
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Up, [0.81, 0.8]);
        panel_event(&mut pointers, Hand::Left, PointerEventKind::Up, [0.2, 0.2]);
        panel_event(&mut pointers, Hand::Left, PointerEventKind::Down, [0.2, 0.2]);
        assert_eq!((now(&pointers).hit, now(&pointers).buttons), (Some([0.2, 0.2]), mouse::LEFT));
        // The owner leaves: the other controller that still points takes over, with nothing held
        panel_event(&mut pointers, Hand::Left, PointerEventKind::Up, [0.2, 0.2]);
        panel_event(&mut pointers, Hand::Left, PointerEventKind::Exit, [0.2, 0.2]);
        assert_eq!((now(&pointers).hit, now(&pointers).buttons), (Some([0.81, 0.8]), 0));
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Exit, [0.81, 0.8]);
        assert_eq!(now(&pointers), PointerNow::default());
    }

    #[test]
    fn moving_the_other_controller_deliberately_hands_over_pointer_ownership() {
        let mut pointers = pointing(Hand::Left, [0.2, 0.2]);
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Enter, [0.8, 0.8]);
        // Small tremor stays with the current owner
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Move, [0.81, 0.8]);
        assert_eq!(now(&pointers).hit, Some([0.2, 0.2]));
        // Deliberate movement past the deadzone transfers pointer ownership cleanly
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Move, [0.74, 0.8]);
        assert_eq!(now(&pointers).hit, Some([0.74, 0.8]));
        // While right holds a button, moving left cannot steal it
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Down, [0.74, 0.8]);
        panel_event(&mut pointers, Hand::Left, PointerEventKind::Move, [0.35, 0.2]);
        assert_eq!((now(&pointers).hit, now(&pointers).buttons), (Some([0.74, 0.8]), mouse::LEFT));
        // After release, deliberate left movement takes it back
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Up, [0.74, 0.8]);
        panel_event(&mut pointers, Hand::Left, PointerEventKind::Move, [0.42, 0.2]);
        assert_eq!(now(&pointers).hit, Some([0.42, 0.2]));
    }

    #[test]
    fn a_controller_that_leaves_with_a_button_down_lets_it_go() {
        let mut pointers = pointing(Hand::Right, AT);
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Down, AT);
        panel_event(&mut pointers, Hand::Right, PointerEventKind::ButtonDown(PointerButton::Secondary), AT);
        assert_eq!(now(&pointers).buttons, mouse::LEFT | mouse::RIGHT);
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Exit, AT);
        assert_eq!(now(&pointers), PointerNow::default());
        // It comes back with nothing held
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Enter, AT);
        assert_eq!(now(&pointers).buttons, 0);
    }

    #[test]
    fn the_owners_thumbstick_scrolls_in_the_axes_that_its_mapping_gives_to_scrolling() {
        let mut pointers = pointing(Hand::Right, AT);
        pointers.lean(Hand::Right, [0.4, -0.8]);
        pointers.lean(Hand::Left, [1.0, 1.0]);
        assert_eq!(now(&pointers).scroll, [0.4, -0.8], "only the controller that owns the mouse scrolls");
        let mut controls = Controls::default();
        controls.set(Hand::Right, Control::StickHorizontal, ControlAction::Nothing);
        assert_eq!(pointers.now(&controls).scroll, [0.0, -0.8]);
        controls.set(Hand::Right, Control::StickVertical, ControlAction::Nothing);
        assert_eq!(pointers.now(&controls).scroll, [0.0, 0.0]);
        // A lean at no panel scrolls nothing, and the headset's frame gives the lean, not the events
        let mut away = Pointers::default();
        away.lean(Hand::Right, [0.5, 0.5]);
        assert_eq!(now(&away), PointerNow::default());
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Move, [0.3, 0.3]);
        assert_eq!(now(&pointers).scroll, [0.4, -0.8]);
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Exit, [0.3, 0.3]);
        panel_event(&mut pointers, Hand::Right, PointerEventKind::Enter, [0.3, 0.3]);
        assert_eq!(now(&pointers).scroll, [0.4, -0.8]);
    }

    #[test]
    fn each_display_names_its_stream_in_the_mouse_datagram() {
        let pointer = PointerNow { hit: Some([0.1, 0.2]), buttons: mouse::LEFT | mouse::RIGHT, scroll: [0.3, 0.6] };
        for (stream, seq) in [(DESKTOP_STREAM, 4), (3, 6)] {
            match pointer_datagram(stream, seq, &pointer) {
                ClientDatagram::DisplayMouse { stream: named, mouse } => {
                    assert_eq!((named, mouse.seq, mouse.hit, mouse.buttons, mouse.scroll), (stream, seq, Some([0.1, 0.2]), mouse::LEFT | mouse::RIGHT, [0.3, 0.6]))
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn the_wish_of_the_layout_follows_the_displays_that_show() {
        let mut layout = Layout::default();
        // Before the host lists displays the layout asks for none
        assert!(wishes_of(&layout).iter().all(Option::is_none));
        layout.follow_host(Some((1, vec![1, 2])));
        let wishes = wishes_of(&layout);
        assert!(wishes[0].is_some() && wishes[1..].iter().all(Option::is_none));
        layout.set_shown(crate::panel_layout::PanelId::Display(2), true);
        layout.toggle_pinned(2);
        let wishes = wishes_of(&layout);
        // Two displays show: the first asks for less, and the one on the hand asks for the hand's size
        let hand = crate::display_wish::hand_width((crate::display_panel::hand_display_width() * 1000.0).round() as u32, false);
        assert_eq!(wishes[1].map(|w| (w.max_width, w.max_fps)), Some((hand, 30)));
        assert!(hand >= 1920);
        assert_eq!(wishes[0].map(|w| w.max_fps), Some(30));
        layout.set_in_game(true);
        assert!(wishes_of(&layout).iter().all(Option::is_none), "a game starts with no display shown");
    }
}
