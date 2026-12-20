//! What the network threads and the UI share.
//!
//! Cranpose state belongs to the UI thread. The network and decoder threads write into plain
//! structures behind mutexes in this file. A `LaunchedEffect` of the UI copies a [`Snapshot`] into
//! Cranpose state a few times a second. The decoder's frames, the headset's properties and haptics
//! and the table of the streamed frames' views also pass through here.

use crate::{
    audio,
    connection::Connection,
    console::{Backdrop, Console, Interface, Menu, Room, SuperResolutionLevel, View as ConsoleView, Volume},
    controls::{Fire, Runner},
    displays::displays,
    discovery::FoundHost,
    settings,
    tracking::{Display, Feed, Replaced},
    usb::{Path, UsbMac},
};
use cranpose::{CropRect, DecodedFrames, ExternalSurface};
use cranpose_xr::{
    CompressedFrames, FieldOfView, FoveatedEncoding, Haptics, HeadsetProperties, Pose as XrPose, Sharpening, StreamStats, StreamedView,
    StreamedViews, SuperResolution,
};
use cranvr_common::controls::{Action as ControlAction, Control, Controls, Hand, MenuHand, ModelsInGame};
use cranvr_common::foveation::{Foveation, FoveationConfig};
use cranvr_proto::{
    clock::now_ns,
    message::{Focus, FoveationParams, GameScreen, Input, Recording, Screenshot},
    wire::{Fov, Nanos, Pose},
};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

/// Where the link stands.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkState {
    Idle,
    Connecting,
    /// The Mac does not know this headset yet. Its user compares the code that both show and allows
    /// the headset there. `host` is the name that the Mac gave itself.
    Waiting { code: String, host: String },
    Streaming,
    Failed(String),
}

/// The stream that the host chose.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamInfo {
    /// One eye's image in pixels
    pub eye: [u32; 2],
    /// The decoded picture: both eyes side by side
    pub picture: [u32; 2],
    pub codec: String,
    /// Whether the host foveates its pictures: the decoded frame holds the compressed layout
    pub foveated: bool,
    pub refresh_hz: f32,
    /// The eye stream's bitrate: the user's setting at the start, then the host's target for the link
    pub target_mbps: f32,
    pub udp: bool,
}

/// What the decoder does.
#[derive(Clone, Debug, PartialEq)]
pub enum DecoderView {
    /// No stream yet
    Idle,
    /// The stream runs and the app is not in a headset, so nothing decodes. This is the case in a
    /// flat window.
    NoHeadset,
    /// The decoder could not start
    Failed(String),
    Running,
}

/// The numbers that the stats panel shows. Rates cover the last stats interval. Counts run from
/// the start of the session.
#[derive(Clone, Debug, PartialEq)]
pub struct Stats {
    /// Frames that arrived whole, per second
    pub received_fps: f32,
    /// Frames that the decoder output, per second
    pub decoded_fps: f32,
    pub received_mbps: f32,
    pub decoder: DecoderView,
    pub decode_last_ms: f32,
    pub decode_mean_ms: f32,
    pub decode_max_ms: f32,
    /// Frames that the decoder dropped or refused
    pub decoder_dropped: u64,
    pub packets_expected: u64,
    pub packets_received: u64,
    pub units_complete: u64,
    /// Units that needed the parity packets to complete: the FEC recoveries
    pub units_recovered: u64,
    pub units_lost: u64,
    pub packets_recovered: u64,
    pub key_requests: u64,
    /// The round trip of the clock pings
    pub rtt_ms: Option<f32>,
    /// The host's start of a send to the last packet's arrival, averaged
    pub network_ms: Option<f32>,
    /// The tracking sample to the end of the decode, averaged
    pub sample_to_decode_ms: Option<f32>,
    /// The tracking sample to the display time of the headset frame that shows the frame,
    /// averaged. The streamed scene gives the display time when it takes the frame.
    pub sample_to_display_ms: Option<f32>,
    pub haptic_pulses: u64,
    /// What the streamed scene did with the decoded frames, per second: frames that it showed,
    /// frames that it never showed. The last is headset frames that showed the last picture again
    pub shown_fps: f32,
    pub skipped_fps: f32,
    pub repeated_fps: f32,
    /// The headset's own frames a second. `headset_gap_ms` is the longest gap between two of them
    /// in a stats interval
    pub headset_fps: f32,
    pub headset_gap_ms: f32,
    /// The headset frames that the sender took too late to send, since the app started
    pub replaced: Replaced,
    /// The newest head pose that the headset reported: x, y, z in meters
    pub head_position: Option<[f32; 3]>,
    /// The newest head orientation that the client sent (x, y, z, w). `rendered_orientation` is the
    /// orientation of the left eye in the newest frame that arrived. The host rendered that frame
    /// for it. When a phone lies on a desk, the two values show that the host takes the tracking.
    /// The frames follow it.
    pub head_orientation: Option<[f32; 4]>,
    pub rendered_orientation: Option<[f32; 4]>,
    /// The share of the frames with a target that came after the headset frame of their own point,
    /// in percent
    pub late_pct: f32,
    /// Whether the poses come from the headset or are placeholders (see `tracking.rs`)
    pub tracking_live: bool,
    /// What opening the sealed packets cost in the last stats interval. `open_us_per_frame` counts
    /// every packet, so a desktop panel and the sound add to it. `open_us_per_packet` is the mean
    /// for one packet. `open_core_pct` is the share of one core in percent.
    pub open_us_per_frame: f32,
    pub open_us_per_packet: f32,
    pub open_core_pct: f32,
    /// Packets that failed to open since the session began: changed, replayed or too old
    pub packets_rejected: u64,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            received_fps: 0.0,
            decoded_fps: 0.0,
            received_mbps: 0.0,
            decoder: DecoderView::Idle,
            decode_last_ms: 0.0,
            decode_mean_ms: 0.0,
            decode_max_ms: 0.0,
            decoder_dropped: 0,
            packets_expected: 0,
            packets_received: 0,
            units_complete: 0,
            units_recovered: 0,
            units_lost: 0,
            packets_recovered: 0,
            key_requests: 0,
            rtt_ms: None,
            network_ms: None,
            sample_to_decode_ms: None,
            sample_to_display_ms: None,
            haptic_pulses: 0,
            shown_fps: 0.0,
            skipped_fps: 0.0,
            repeated_fps: 0.0,
            headset_fps: 0.0,
            headset_gap_ms: 0.0,
            replaced: Replaced::default(),
            head_position: None,
            head_orientation: None,
            rendered_orientation: None,
            late_pct: 0.0,
            tracking_live: false,
            open_us_per_frame: 0.0,
            open_us_per_packet: 0.0,
            open_core_pct: 0.0,
            packets_rejected: 0,
        }
    }
}

/// The picture that the UI shows of the link.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub state: LinkState,
    pub stream: Option<StreamInfo>,
    pub stats: Stats,
    /// The Macs that answered the search (see `discovery.rs`). `Hub::snapshot` fills it.
    pub found: Vec<FoundHost>,
    /// The Mac that answers behind the USB cable (see `usb.rs`). `Hub::snapshot` fills it.
    pub usb: Option<UsbMac>,
    /// The way that the link goes, once a connection has chosen it
    pub path: Option<Path>,
    /// How much of the headset the app has (see `focus.rs`). `Hub::snapshot` fills it.
    pub focus: Focus,
}

impl Snapshot {
    pub(crate) fn idle() -> Self {
        Self { state: LinkState::Idle, stream: None, stats: Stats::default(), found: Vec::new(), usb: None, path: None, focus: Focus::Focused }
    }
}

/// How the media reaches the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaChoice {
    /// TCP for a loopback address, which is a USB link through `adb reverse`, and UDP otherwise
    Auto,
    Udp,
    Tcp,
}

/// Lock-free unpack timing counters for direct GPU `EAC-NV12` streams, matching `DecoderStats`.
#[derive(Clone, Default)]
pub struct CompressedStats {
    inner: Arc<CompressedCounters>,
}

#[derive(Default)]
struct CompressedCounters {
    submitted: AtomicU64,
    decoded: AtomicU64,
    dropped: AtomicU64,
    last_ns: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
}

impl PartialEq for CompressedStats {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl CompressedStats {
    pub(crate) fn record_decoded(&self, elapsed: Duration) {
        let ns = elapsed.as_nanos().min(u128::from(u64::MAX)) as u64;
        self.inner.submitted.fetch_add(1, Ordering::Relaxed);
        self.inner.decoded.fetch_add(1, Ordering::Relaxed);
        self.inner.last_ns.store(ns, Ordering::Relaxed);
        self.inner.total_ns.fetch_add(ns, Ordering::Relaxed);
        self.inner.max_ns.fetch_max(ns, Ordering::Relaxed);
    }

    pub(crate) fn record_dropped(&self) {
        self.inner.submitted.fetch_add(1, Ordering::Relaxed);
        self.inner.dropped.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> cranpose::DecoderStats {
        let decoded = self.inner.decoded.load(Ordering::Relaxed);
        let total = self.inner.total_ns.load(Ordering::Relaxed);
        cranpose::DecoderStats {
            submitted: self.inner.submitted.load(Ordering::Relaxed),
            decoded,
            dropped: self.inner.dropped.load(Ordering::Relaxed),
            refused: 0,
            late: 0,
            last_decode: Duration::from_nanos(self.inner.last_ns.load(Ordering::Relaxed)),
            mean_decode: Duration::from_nanos(total.checked_div(decoded).unwrap_or(0)),
            max_decode: Duration::from_nanos(self.inner.max_ns.load(Ordering::Relaxed)),
        }
    }
}

/// One combined stereo decoder stream, two parallel per-eye decoder streams (`[left, right]`),
/// or a direct GPU `EAC-NV12` compressed frame stream.
#[derive(Clone, PartialEq)]
pub enum StreamFrames {
    Combined(DecodedFrames),
    Stereo([DecodedFrames; 2]),
    Compressed { frames: CompressedFrames, stats: CompressedStats },
}

impl StreamFrames {
    pub(crate) fn stats(&self) -> cranpose::DecoderStats {
        match self {
            StreamFrames::Combined(frames) => frames.stats(),
            StreamFrames::Stereo([left, right]) => {
                let (l, r) = (left.stats(), right.stats());
                cranpose::DecoderStats {
                    submitted: l.submitted.min(r.submitted),
                    decoded: l.decoded.min(r.decoded),
                    dropped: l.dropped + r.dropped,
                    refused: l.refused + r.refused,
                    late: l.late + r.late,
                    last_decode: l.last_decode.max(r.last_decode),
                    mean_decode: l.mean_decode.max(r.mean_decode),
                    max_decode: l.max_decode.max(r.max_decode),
                }
            }
            StreamFrames::Compressed { stats, .. } => stats.snapshot(),
        }
    }
}

/// OpenXR surface swapchain handle(s) for zero-copy direct projection (`XR_KHR_android_surface_swapchain`).
#[derive(Clone, PartialEq)]
pub enum DirectSurfaces {
    Combined(ExternalSurface),
    Stereo([ExternalSurface; 2]),
}

/// How the streamed eye picture reaches the headset: through buffered `AHardwareBuffer` frames
/// (foveated unwarp, SGSR, or flat screens) or directly into OpenXR Android surface
/// swapchains with zero GPU copy pass.
#[derive(Clone, PartialEq)]
pub enum StreamTarget {
    Buffered(StreamFrames),
    Direct {
        size: (u32, u32),
        slices: u8,
        frames: Option<StreamFrames>,
    },
}

/// The streamed scene target of the running session and a counter that changes with it
#[derive(Default)]
struct StreamSlot {
    target: Option<StreamTarget>,
    /// Counts each change, so the UI sees a new decoder or mode switch
    generation: u64,
}

/// What the headset reports once for the session
#[derive(Clone)]
pub struct HeadsetInfo {
    pub properties: HeadsetProperties,
    pub haptics: Option<Haptics>,
}

/// What a phone or a tablet reports about its screen. The Hello gives the host the screen's
/// shape and the rate at which the screen refreshes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhoneInfo {
    /// The screen's size in pixels with the long side first: the app shows the picture in landscape
    pub screen: [u32; 2],
    /// The screen's refresh rate in Hz, measured from the frame clock
    pub refresh_hz: f32,
}

/// What the client runs on. It decides where the head comes from and whether anything decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    /// A flat window on a computer, for development: no sensors and no decoder
    Window,
    /// A headset: the runtime gives the head pose and the controllers
    Headset,
    /// A phone or a tablet: the screen shows the picture flat and the motion sensors give the head
    Phone,
}

impl Device {
    /// Whether the device gives a head pose of its own for each frame, decodes the host's video and
    /// plays its sound. A window does none of this: the sender makes placeholder samples there.
    pub fn is_live(self) -> bool {
        self != Device::Window
    }
}

/// A frame that went into the decoder, with what the headset needs to show and time it.
#[derive(Clone, Copy, Debug)]
pub struct Sent {
    /// The decoder returns this number with the frame
    pub metadata: u64,
    pub views: StreamedViews,
    pub frame: u32,
    pub tracking_sample: Nanos,
    /// The last packet of the frame arrived
    pub received: Nanos,
    /// The frame went into the decoder
    pub submitted: Nanos,
    /// The display time that the host aimed for, on the client's clock. 0 when the host gave none.
    pub target_display: Nanos,
}

/// A frame that the headset's frame loop took out of the decoder. The streamed scene keeps up to
/// three taken frames in a queue and shows the one whose target lies closest to the display time.
/// The app is told when a frame enters the queue and not when it shows, so the display time is the
/// one that the frame will have if it is not late for its target.
#[derive(Clone, Copy, Debug)]
pub struct Shown {
    pub sent: Sent,
    /// The decoder's time for the newest picture when the headset took the frame
    pub decode_time: Duration,
    /// When the headset's display shows the frame: the display time closest to its target, but not
    /// before the display time of the headset frame that took it. A frame with no target shows at
    /// the display time of that headset frame.
    pub display_time: Nanos,
    /// The time between two display frames
    pub period: Nanos,
    /// When the frame loop took the frame, or would have taken it for its own point if the frame
    /// came early: the display time minus the time from the take to the display of the headset
    /// frame
    pub picked: Nanos,
    /// Whether the frame came after the headset frame of its own point
    pub late: bool,
}

/// The frames in the decoder and the frames that the headset took, in the order of arrival.
#[derive(Default)]
struct StreamTable {
    sent: VecDeque<Sent>,
    shown: VecDeque<Shown>,
}

/// The frames that the table keeps. The decoder holds a few, so this is far more than needed.
const TABLE_LEN: usize = 128;

/// How long a link that streamed and then ended waits before the client connects again. The host
/// restarts when the console changes a setting, which takes a few seconds.
const RECONNECT_AFTER: Duration = Duration::from_secs(2);

/// The connection that the user asked for. The client keeps it up: a link that streamed and ended
/// without the user's say connects again. A connection that never streamed stays failed, so the
/// panel shows why.
struct Wanted {
    /// The address that the user pressed or typed. Each connection chooses its own way to the
    /// Mac behind it (see `usb::target`).
    host: String,
    /// The start of the host's key fingerprint, when the host came from the search or an earlier
    /// connection reached it
    fingerprint: Option<[u8; 8]>,
    media: MediaChoice,
    streamed: bool,
    failed_at: Option<Instant>,
    /// The link dropped while the headset app was hidden, so reconnect runs immediately on return
    paused_while_hidden: bool,
}

impl Wanted {
    /// Forgets that the link streamed, so a failure stays on screen and no new try follows.
    fn give_up(&mut self) {
        self.streamed = false;
        self.failed_at = None;
        self.paused_while_hidden = false;
    }

    /// Notes the link's state and says whether the client should connect again at `now`.
    /// While `Hidden`, reconnects wait until the headset returns to the app, then fire immediately.
    fn due(&mut self, state: &LinkState, focus: Focus, now: Instant) -> bool {
        match state {
            LinkState::Streaming => {
                self.streamed = true;
                self.failed_at = None;
                self.paused_while_hidden = false;
                false
            }
            LinkState::Failed(_) if self.streamed && focus == Focus::Hidden => {
                self.paused_while_hidden = true;
                self.failed_at = None;
                false
            }
            LinkState::Failed(_) if self.streamed => {
                if self.paused_while_hidden {
                    self.paused_while_hidden = false;
                    self.failed_at = None;
                    return true;
                }
                now.duration_since(*self.failed_at.get_or_insert(now)) >= RECONNECT_AFTER
            }
            LinkState::Failed(_) | LinkState::Idle | LinkState::Connecting | LinkState::Waiting { .. } => false,
        }
    }
}

pub struct Hub {
    snapshot: Mutex<Snapshot>,
    headset: Mutex<Option<HeadsetInfo>>,
    /// Whether the app is the phone's. The phone's UI says so when it composes.
    is_phone: AtomicBool,
    phone: Mutex<Option<PhoneInfo>>,
    /// The size of the window in pixels, which the phone's UI reads from its layout
    screen: Mutex<Option<[u32; 2]>>,
    stream: Mutex<StreamSlot>,
    table: Mutex<StreamTable>,
    /// The numbers that frames carry through the decoder. They never repeat in a process, so a
    /// frame of an earlier session finds no entry in the table of a later one.
    next_metadata: AtomicU64,
    pub feed: Feed,
    /// What the streamed scene did with the frames: shown, skipped and repeated
    pub stream_stats: StreamStats,
    /// The id of the connection whose reports count. 0 means none.
    current: AtomicU64,
    last_id: AtomicU64,
    connection: Mutex<Option<Connection>>,
    wanted: Mutex<Option<Wanted>>,
    /// The Macs that answered the search
    found: Mutex<Vec<FoundHost>>,
    /// The Mac that answers behind the USB cable
    usb: Mutex<Option<UsbMac>>,
    console: Mutex<Console>,
    /// Follows the buttons of the controllers from frame to frame (see `controls.rs`)
    runner: Mutex<Runner>,
    /// The headset actions that fired and that the UI has not run yet
    fires: Mutex<Vec<Fire>>,
    /// The Mac asked to open the hand menu, and the UI has not opened it yet
    menu_asked: AtomicBool,
    /// The Mac's presses on the headset's own page that the UI has not done yet
    headset_requests: Mutex<Vec<cranvr_common::menu::Request>>,
    /// The headset's own page that went to the Mac last, with the connection that took it
    headset_page_sent: Mutex<Option<(u64, String)>>,
    // What the headset's page shows changed since the last page went to the Mac
    headset_page_changed: AtomicBool,
    /// The connection id for which the Mac's window shows the Headset card and wants counters (0 = none)
    counters_for: AtomicU64,
    /// The counters page that went to the Mac last, with the connection that took it
    counters_sent: Mutex<Option<(u64, String)>>,
    /// Signals `stats_loop` to send a counters page right away when the Mac opens the Headset card.
    counters_immediate: AtomicBool,
    /// The connection for which the headset told the Mac its room and volume
    told_choices: AtomicU64,
    /// The saved settings of the console were loaded. A rebuilt composition must not load them
    /// again, because the choices in memory are newer when a save failed.
    settings_loaded: AtomicBool,
    /// The Mac's state of its recording of what the headset shows (see `record_gem.rs`)
    recording: Mutex<RecordingSlot>,
    /// The Mac's state of its headset screenshoter (see `record_gem.rs`)
    screenshot: Mutex<ScreenshotSlot>,
    /// What the game shows between its scenes (see `game_screen.rs`)
    game_screen: Mutex<GameScreenSlot>,
    /// The headset asked the Mac to enable Desktop view, so display 1 should show on arrival
    show_desktop_pending: AtomicBool,
    /// True once this launch has connected (automatically or manually) or explicitly disconnected,
    /// preventing repeated automatic connects after user disconnect or a failed first attempt.
    auto_connected: AtomicBool,
    /// True once the USB thread has completed its first cable probe so LAN auto-connect never
    /// beats an attached USB cable on launch.
    usb_probed: AtomicBool,
    /// Live on-headset SGSR super-resolution level (`SuperResolutionLevel as u8`), read lock-free in `views_of`.
    super_resolution: AtomicU8,
    /// Recommended native eye resolution `(w << 32) | h` reported by OpenXR, read lock-free in `views_of`.
    native_eye: AtomicU64,
    /// Whether the OpenXR runtime supports `XR_FB_composition_layer_settings` sharpening on projection layers.
    layer_settings: AtomicBool,
    /// Whether unfoveated streams may use zero-copy direct surface projection.
    direct_surface_enabled: AtomicBool,
    /// OpenXR direct projection surface(s) delivered by `DirectStreamedScene` / `DirectStereoStreamedScene`.
    direct_surfaces: Mutex<Option<((u32, u32), DirectSurfaces)>>,
}

/// The game's screen, the connection that sent it and a count of its changes
#[derive(Default)]
struct GameScreenSlot {
    link: u64,
    screen: Option<GameScreen>,
    changes: u64,
}

/// The state of the Mac's recording, the connection that sent it and a count of its changes
#[derive(Default)]
struct RecordingSlot {
    link: u64,
    state: Recording,
    changes: u64,
}

/// The state of the Mac's headset screenshoter, the connection that sent it and a count of its changes
#[derive(Default)]
struct ScreenshotSlot {
    link: u64,
    state: Screenshot,
    changes: u64,
}

/// The one hub of the process. The activity may rebuild the composition, and the link outlives it.
/// Whether the headset's page should be made for the link `id` (0 for none): the link streams, and
/// what the page reads `changed` since the last page went, or the link `sent` last got none.
fn headset_page_due(id: u64, streaming: bool, changed: bool, sent: Option<u64>) -> bool {
    id != 0 && streaming && (changed || sent != Some(id))
}

/// Whether the headset's counters page should be made and sent for the link `id` (0 for none): only
/// while the link streams and the Mac's window explicitly asked for counters on this link.
pub(crate) fn counters_due(id: u64, streaming: bool, wanted_for: u64) -> bool {
    id != 0 && streaming && wanted_for == id
}

pub fn hub() -> &'static Hub {
    static HUB: OnceLock<Hub> = OnceLock::new();
    HUB.get_or_init(Hub::new)
}

impl Hub {
    pub(crate) fn new() -> Self {
        Self {
            snapshot: Mutex::new(Snapshot::idle()),
            headset: Mutex::new(None),
            is_phone: AtomicBool::new(false),
            phone: Mutex::new(None),
            screen: Mutex::new(None),
            stream: Mutex::new(StreamSlot::default()),
            table: Mutex::new(StreamTable::default()),
            next_metadata: AtomicU64::new(1),
            feed: Feed::default(),
            stream_stats: StreamStats::new(),
            current: AtomicU64::new(0),
            last_id: AtomicU64::new(0),
            connection: Mutex::new(None),
            wanted: Mutex::new(None),
            found: Mutex::new(Vec::new()),
            usb: Mutex::new(None),
            console: Mutex::new(Console::default()),
            runner: Mutex::new(Runner::default()),
            fires: Mutex::new(Vec::new()),
            menu_asked: AtomicBool::new(false),
            headset_requests: Mutex::new(Vec::new()),
            headset_page_sent: Mutex::new(None),
            headset_page_changed: AtomicBool::new(true),
            counters_for: AtomicU64::new(0),
            counters_sent: Mutex::new(None),
            counters_immediate: AtomicBool::new(false),
            told_choices: AtomicU64::new(0),
            settings_loaded: AtomicBool::new(false),
            recording: Mutex::new(RecordingSlot::default()),
            screenshot: Mutex::new(ScreenshotSlot::default()),
            game_screen: Mutex::new(GameScreenSlot::default()),
            show_desktop_pending: AtomicBool::new(false),
            auto_connected: AtomicBool::new(false),
            usb_probed: AtomicBool::new(false),
            super_resolution: AtomicU8::new(SuperResolutionLevel::default() as u8),
            native_eye: AtomicU64::new(0),
            layer_settings: AtomicBool::new(false),
            direct_surface_enabled: AtomicBool::new(false),
            direct_surfaces: Mutex::new(None),
        }
    }

    pub fn link_state(&self) -> LinkState {
        self.snapshot.lock().unwrap().state.clone()
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut snapshot = self.snapshot.lock().unwrap().clone();
        snapshot.found = self.found.lock().unwrap().clone();
        snapshot.usb = self.usb.lock().unwrap().clone();
        snapshot.focus = if self.device().is_live() { crate::focus::current() } else { Focus::Focused };
        snapshot
    }

    /// The Macs that answered the search
    pub fn found(&self) -> Vec<FoundHost> {
        self.found.lock().unwrap().clone()
    }

    /// Notes the Mac that answers behind the USB cable, or that none does. The cable's thread
    /// calls it.
    pub fn set_usb(&self, usb: Option<UsbMac>) {
        *self.usb.lock().unwrap() = usb;
    }

    pub fn usb(&self) -> Option<UsbMac> {
        self.usb.lock().unwrap().clone()
    }

    /// Notes the Macs that answered the search. The search thread calls it after each round.
    pub fn set_found(&self, found: Vec<FoundHost>) {
        *self.found.lock().unwrap() = found;
    }

    /// Whether the search should ask the network: no link runs and none is being made.
    pub fn is_searching(&self) -> bool {
        matches!(self.snapshot.lock().unwrap().state, LinkState::Idle | LinkState::Failed(_))
    }

    /// Starts a connection to `host`, an address with an optional port. `fingerprint` is the start
    /// of the host's key fingerprint when the host came from the search. An earlier connection ends
    /// first.
    pub fn connect(&'static self, host: String, fingerprint: Option<[u8; 8]>, media: MediaChoice) {
        self.auto_connected.store(true, Ordering::Release);
        self.start(host, fingerprint, media, false);
    }

    /// Forgets the saved host key for `typed_address`, the last attempted host (covering USB cable
    /// links whose address is not placed in the text field), and optionally the detected USB Mac.
    /// Also removes any legacy shared `usb-network:{port}` address entry for USB targets without
    /// deleting an unrelated host's fingerprint entry. Returns true when at least one stored key
    /// existed.
    pub fn forget_host_key(&self, typed_address: &str, include_usb: bool) -> bool {
        let mut removed = false;
        let is_usb_addr = |addr: &str| {
            crate::usb::is_loopback(addr)
                || addr
                    .trim()
                    .parse::<std::net::SocketAddr>()
                    .is_ok_and(|sa| matches!(sa, std::net::SocketAddr::V6(v6) if v6.ip().is_unicast_link_local()))
        };
        let typed = crate::connection::host_name(typed_address);
        if !typed.is_empty() {
            removed |= settings::forget_host_key(&typed);
            if is_usb_addr(typed_address) {
                removed |= settings::forget_host_key_entry(&crate::usb_network::host_name(crate::usb::port_of(typed_address)));
            }
        }
        if let Some(wanted) = self.wanted.lock().unwrap().as_ref() {
            removed |= settings::forget_host_key(&crate::connection::host_name(&wanted.host));
            if is_usb_addr(&wanted.host) {
                removed |= settings::forget_host_key_entry(&crate::usb_network::host_name(crate::usb::port_of(&wanted.host)));
            }
            if let Some(fp) = wanted.fingerprint {
                removed |= settings::forget_host_key_by_fingerprint(&fp);
            }
        }
        if include_usb {
            if let Some(mac) = self.usb.lock().unwrap().as_ref() {
                removed |= settings::forget_host_key(&crate::connection::host_name(&mac.address.to_string()));
                removed |= settings::forget_host_key_entry(&crate::usb_network::host_name(mac.address.port()));
                if let Some(fp) = mac.fingerprint() {
                    removed |= settings::forget_host_key_by_fingerprint(&fp);
                }
            }
        }
        removed
    }

    /// Marks that the USB probe thread has completed at least one check on this launch.
    pub fn note_usb_probed(&self) {
        self.usb_probed.store(true, Ordering::Release);
    }

    fn usb_can_auto_connect(&self) -> bool {
        self.usb.lock().unwrap().as_ref().is_some_and(|mac| {
            let known = mac.fingerprint().is_some_and(|fp| settings::host_key_by_fingerprint(&fp).is_some());
            crate::usb::should_auto_connect(mac, known)
        })
    }

    /// Connects once at launch to a paired Mac answering behind the USB cable when no explicit
    /// `connect` launch argument was given, Auto-connect is on, and the user has not disconnected.
    pub fn try_auto_connect_usb(&'static self, mac: &UsbMac) -> bool {
        if !self.device().is_live() || !settings::auto_connect_on_launch() || self.auto_connected.load(Ordering::Acquire) {
            return false;
        }
        if self.snapshot.lock().unwrap().state != LinkState::Idle {
            return false;
        }
        let known = mac.fingerprint().is_some_and(|fp| settings::host_key_by_fingerprint(&fp).is_some());
        if !crate::usb::should_auto_connect(mac, known) {
            return false;
        }
        if self.auto_connected.swap(true, Ordering::AcqRel) {
            return false;
        }
        log::info!("auto-connecting to paired Mac behind the USB cable at {}", mac.address);
        self.start(mac.address.to_string(), mac.fingerprint(), settings::media_choice(), false);
        true
    }

    /// Connects once at launch to the sole paired, compatible Mac answering on the LAN after the
    /// first USB check finds no eligible cable link (issue #80). Suppressed after manual connect,
    /// manual disconnect, or toggling Auto-connect off.
    pub fn try_auto_connect_lan(&'static self, found: &[FoundHost]) -> bool {
        if !self.device().is_live()
            || !settings::auto_connect_on_launch()
            || !self.usb_probed.load(Ordering::Acquire)
            || self.auto_connected.load(Ordering::Acquire)
        {
            return false;
        }
        if self.snapshot.lock().unwrap().state != LinkState::Idle || self.usb_can_auto_connect() {
            return false;
        }
        let Some(host) = crate::discovery::auto_connect_candidate(found) else {
            return false;
        };
        if self.auto_connected.swap(true, Ordering::AcqRel) {
            return false;
        }
        log::info!("auto-connecting to single paired Mac on the LAN: {} ({})", host.name, host.address);
        self.start(host.address_text(), Some(host.fingerprint), settings::media_choice(), false);
        true
    }

    fn start(&'static self, host: String, fingerprint: Option<[u8; 8]>, media: MediaChoice, streamed: bool) {
        self.end_connection();
        let id = self.last_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.current.store(id, Ordering::Release);
        *self.snapshot.lock().unwrap() = Snapshot { state: LinkState::Connecting, ..Snapshot::idle() };
        *self.wanted.lock().unwrap() = Some(Wanted { host: host.clone(), fingerprint, media, streamed, failed_at: None, paused_while_hidden: false });
        *self.connection.lock().unwrap() = Some(Connection::start(self, id, host, fingerprint, media));
    }

    /// Ends the connection, because the user asked. Its threads end in the background.
    pub fn disconnect(&self) {
        self.auto_connected.store(true, Ordering::Release);
        *self.wanted.lock().unwrap() = None;
        self.end_connection();
    }

    fn end_connection(&self) {
        self.current.store(0, Ordering::Release);
        self.counters_for.store(0, Ordering::Release);
        self.counters_immediate.store(false, Ordering::Release);
        *self.counters_sent.lock().unwrap() = None;
        if let Some(connection) = self.connection.lock().unwrap().take() {
            connection.stop();
        }
        self.console.lock().unwrap().clear();
        crate::cutout::cutouts().on_disconnect();
        *self.snapshot.lock().unwrap() = Snapshot::idle();
    }

    /// Clears the live state of a session that ended on its own, so the headset leaves any game
    /// scene and returns to the room at once.
    pub(crate) fn session_ended(&self, id: u64) {
        if self.current.load(Ordering::Acquire) != id {
            return;
        }
        self.counters_for.store(0, Ordering::Release);
        self.counters_immediate.store(false, Ordering::Release);
        *self.counters_sent.lock().unwrap() = None;
        self.console.lock().unwrap().clear();
        crate::cutout::cutouts().on_disconnect();
        let mut screen = self.game_screen.lock().unwrap();
        if screen.link == id && screen.screen.take().is_some() {
            screen.changes += 1;
        }
    }

    #[cfg(test)]
    pub(crate) fn activate_for_test(&self, id: u64) {
        self.current.store(id, Ordering::Release);
    }

    /// Connects again when a link that streamed has ended and a pause has passed, unless the user
    /// ended the connection. The UI calls it a few times a second.
    pub fn reconnect_if_due(&'static self) {
        let state = self.snapshot.lock().unwrap().state.clone();
        let focus = if self.device().is_live() { crate::focus::current() } else { Focus::Focused };
        let again = {
            let mut wanted = self.wanted.lock().unwrap();
            wanted
                .as_mut()
                .and_then(|wanted| wanted.due(&state, focus, Instant::now()).then(|| (wanted.host.clone(), wanted.fingerprint, wanted.media)))
        };
        if let Some((host, fingerprint, media)) = again {
            log::info!("the link ended: connecting to {host} again");
            self.start(host, fingerprint, media, true);
        }
    }

    /// Lets the connection `id` change the snapshot. A connection that was replaced or ended by the
    /// user changes nothing.
    pub fn report(&self, id: u64, update: impl FnOnce(&mut Snapshot)) {
        if self.current.load(Ordering::Acquire) != id {
            return;
        }
        let streaming = {
            let mut snapshot = self.snapshot.lock().unwrap();
            update(&mut snapshot);
            snapshot.state == LinkState::Streaming
        };
        // A link that streamed for any time counts, also when the UI never saw the state
        if let Some(wanted) = self.wanted.lock().unwrap().as_mut().filter(|_| streaming) {
            wanted.streamed = true;
        }
    }

    /// The connection `id` met a failure that ends only when the user acts: the Mac's user said no
    /// or did not answer, the Mac's key changed, or the apps speak no common version. It stops
    /// retrying. A cable that fell back to Wi-Fi would otherwise ask the Mac's user again every few
    /// seconds.
    pub(crate) fn give_up(&self, id: u64) {
        if self.current.load(Ordering::Acquire) != id {
            return;
        }
        if let Some(wanted) = self.wanted.lock().unwrap().as_mut() {
            wanted.give_up();
        }
    }

    /// Notes which Mac the connection `id` reached. A connection to a typed address learns it
    /// there, so a later connection can tell the Mac's cable from its Wi-Fi.
    pub(crate) fn learn_mac(&self, id: u64, fingerprint: [u8; 8]) {
        if self.current.load(Ordering::Acquire) != id {
            return;
        }
        if let Some(wanted) = self.wanted.lock().unwrap().as_mut() {
            wanted.fingerprint.get_or_insert(fingerprint);
        }
    }

    /// Tells the hub what the headset is. Both are `None` outside a headset. Called on the UI
    /// thread when the app composes.
    pub fn attach(&self, properties: Option<HeadsetProperties>, haptics: Option<Haptics>) {
        let packed_eye = properties.as_ref().map_or(0, |props| {
            let [w, h] = props.eye_image_sizes[0].recommended;
            (u64::from(w) << 32) | u64::from(h)
        });
        let layer_settings = properties.as_ref().is_some_and(|props| props.layer_settings);
        self.native_eye.store(packed_eye, Ordering::Relaxed);
        self.layer_settings.store(layer_settings, Ordering::Relaxed);
        *self.headset.lock().unwrap() = properties.map(|properties| HeadsetInfo { properties, haptics });
    }

    pub fn headset(&self) -> Option<HeadsetInfo> {
        self.headset.lock().unwrap().clone()
    }

    /// Tells the hub that the app is the phone's: a screen with motion sensors and no headset.
    /// Called on the UI thread when the app composes, before any connection starts.
    pub fn attach_phone(&self) {
        self.is_phone.store(true, Ordering::Release);
    }

    /// Notes the phone's screen and its refresh rate. The phone's frame loop calls it once the
    /// rate is known and again when either value changes.
    pub fn set_phone_info(&self, info: PhoneInfo) {
        *self.phone.lock().unwrap() = Some(info);
    }

    pub fn phone(&self) -> Option<PhoneInfo> {
        *self.phone.lock().unwrap()
    }

    /// Notes the size of the phone's window in pixels. The layout knows it. The frame loop reads it
    /// for the views that the Hello carries.
    pub fn set_screen(&self, size: [u32; 2]) {
        *self.screen.lock().unwrap() = Some(size);
    }

    pub fn screen(&self) -> Option<[u32; 2]> {
        *self.screen.lock().unwrap()
    }

    /// What the app runs on
    pub fn device(&self) -> Device {
        if self.headset.lock().unwrap().is_some() {
            Device::Headset
        } else if self.is_phone.load(Ordering::Acquire) {
            Device::Phone
        } else {
            Device::Window
        }
    }

    /// Hands the decoder's target to the UI, which gives it to the streamed scene.
    pub(crate) fn set_stream(&self, target: StreamTarget) {
        let mut slot = self.stream.lock().unwrap();
        slot.target = Some(target);
        slot.generation += 1;
    }

    /// Takes the target of a decoder back from the UI. A newer decoder may have replaced it
    /// already, as when a new session starts while the last one ends. Its target then stays.
    pub(crate) fn clear_stream(&self, target: &StreamTarget) {
        let mut slot = self.stream.lock().unwrap();
        if slot.target.as_ref() == Some(target) {
            slot.target = None;
            slot.generation += 1;
        }
    }

    /// The streamed target and the count of changes
    pub fn stream(&self) -> (u64, Option<StreamTarget>) {
        let slot = self.stream.lock().unwrap();
        (slot.generation, slot.target.clone())
    }

    /// True when the client should ask the host for vertically flipped unfoveated eye frames so
    /// every sharpening level stays on zero-copy `XR_KHR_android_surface_swapchain`.
    pub(crate) fn wants_direct_surface_flip(&self) -> bool {
        self.device() == Device::Headset
            && self.direct_surface_enabled.load(Ordering::Relaxed)
            && self.layer_settings.load(Ordering::Relaxed)
    }

    /// True when the current stream should bypass `AImageReader`/GLES and decode straight into
    /// OpenXR Android surface swapchain(s). Keeps direct surface active with super-resolution
    /// enabled when the runtime supports hardware compositor sharpening (`XR_FB_composition_layer_settings`).
    pub(crate) fn wants_direct_surface(&self, foveated: bool) -> bool {
        self.device() == Device::Headset
            && !foveated
            && self.direct_surface_enabled.load(Ordering::Relaxed)
            && (self.layer_settings.load(Ordering::Relaxed)
                || SuperResolutionLevel::from_u8(self.super_resolution.load(Ordering::Relaxed)) == SuperResolutionLevel::Off)
    }

    /// Stores the OpenXR direct surface swapchain created by `DirectStreamedScene`.
    pub fn set_direct_surface(&self, size: (u32, u32), surface: ExternalSurface) {
        *self.direct_surfaces.lock().unwrap() = Some((size, DirectSurfaces::Combined(surface)));
    }

    /// Stores the OpenXR stereo direct surface swapchains created by `DirectStereoStreamedScene`.
    pub fn set_direct_surfaces(&self, eye_size: (u32, u32), surfaces: [ExternalSurface; 2]) {
        *self.direct_surfaces.lock().unwrap() = Some((eye_size, DirectSurfaces::Stereo(surfaces)));
    }

    /// Clears stored direct surfaces when the direct scene unmounts.
    pub fn clear_direct_surfaces(&self) {
        *self.direct_surfaces.lock().unwrap() = None;
    }

    /// Returns stored direct surface(s) if they match `size` and `slices`.
    pub(crate) fn direct_surfaces(&self, size: (u32, u32), slices: u8) -> Option<DirectSurfaces> {
        let guard = self.direct_surfaces.lock().unwrap();
        let (stored_size, surfaces) = guard.as_ref()?;
        if *stored_size != size {
            return None;
        }
        match (slices >= 2, surfaces) {
            (true, DirectSurfaces::Stereo(_)) | (false, DirectSurfaces::Combined(_)) => Some(surfaces.clone()),
            _ => None,
        }
    }

    /// Views refused by the headset, used before any decoded frame matches the table.
    pub fn empty_views(&self) -> StreamedViews {
        StreamedViews { left: NO_VIEW, right: NO_VIEW, target_display_time: None, space_warp: None, sharpening: Sharpening::None }
    }

    /// A number for the next frame that goes into a decoder
    pub(crate) fn new_metadata(&self) -> u64 {
        self.next_metadata.fetch_add(1, Ordering::Relaxed)
    }

    /// Notes a frame that goes into the decoder, before the decoder can return it.
    /// When a second slice of the same stereo frame arrives later, updates its arrival and
    /// submission timestamps in place while keeping the same `metadata`.
    pub(crate) fn frame_sent(&self, sent: Sent) {
        let mut table = self.table.lock().unwrap();
        if let Some(existing) = table.sent.iter_mut().rev().find(|s| s.metadata == sent.metadata) {
            existing.received = existing.received.max(sent.received);
            existing.submitted = existing.submitted.max(sent.submitted);
            return;
        }
        if table.sent.len() >= TABLE_LEN {
            table.sent.pop_front();
        }
        table.sent.push_back(sent);
    }

    /// The views of the frame that carries `metadata`. The headset's frame loop calls this once
    /// for each decoded frame that it takes into its queue, at the start of a headset frame.
    /// `frames` are the decoder's.
    ///
    /// The views carry the host's target display time on the runtime's clock, so the scene shows
    /// the frame at its point. The call also gives the frame's timing: the frame loop took the
    /// frame now. The headset frame that does so reaches the display `lead` after this moment.
    pub fn views_of(&self, frames: &StreamFrames, metadata: u64, direct: bool) -> StreamedViews {
        let mut table = self.table.lock().unwrap();
        let Some(sent) = table.sent.iter().rev().find(|sent| sent.metadata == metadata).copied() else {
            // A frame that the table lost has views that the headset refuses and logs
            return self.empty_views();
        };
        let mut views = sent.views;
        let level = SuperResolutionLevel::from_u8(self.super_resolution.load(Ordering::Relaxed));
        let layer_settings = self.layer_settings.load(Ordering::Relaxed);
        if direct && layer_settings {
            views.left.super_resolution = None;
            views.right.super_resolution = None;
            views.sharpening = compositor_sharpening(level);
        } else {
            let packed = self.native_eye.load(Ordering::Relaxed);
            let native_eye = (packed != 0).then_some([(packed >> 32) as u32, packed as u32]);
            apply_super_resolution(&mut views, native_eye, level, layer_settings);
        }
        // A phone's scene shows the newest frame, so it has no target. The connection reports the
        // phone's timing when the frame arrives (see `connection.rs`).
        if self.device() == Device::Phone {
            return views;
        }
        let Some(display) = self.feed.display() else { return views };
        if !direct && sent.target_display != 0 {
            views.target_display_time = self.feed.to_runtime_time(sent.target_display);
        }
        let intake = now_ns();
        let timing = intake_timing(display, intake, sent.target_display, direct);
        if table.shown.len() >= TABLE_LEN {
            table.shown.pop_front();
        }
        table.shown.push_back(Shown {
            sent,
            decode_time: frames.stats().last_decode,
            display_time: timing.display_time,
            period: display.period,
            picked: timing.picked,
            late: timing.late,
        });
        views
    }

    /// The console's menu from the host, for the connection `id`.
    pub(crate) fn set_menu(&self, id: u64, text: &str) {
        if self.current.load(Ordering::Acquire) != id {
            return;
        }
        match Menu::parse(text) {
            Some(menu) => {
                let choices = menu.headset;
                let changed = self.console.lock().unwrap().on_menu(menu);
                // The headset keeps the mapping for the time without a link
                if let Some(controls) = changed {
                    settings::remember_controls(&controls);
                }
                self.take_choices(id, choices);
            }
            None => log::warn!("the host sent a menu that the console cannot read"),
        }
    }

    /// The stream's state for the console from the host, for the connection `id`.
    pub(crate) fn set_menu_status(&self, id: u64, text: &str) {
        if self.current.load(Ordering::Acquire) != id {
            return;
        }
        match crate::console::Status::parse(text) {
            Some(status) => {
                // The stats panel shows the bitrate that the host follows now
                if let Some(mbps) = status.mbps {
                    self.report(id, |snapshot| {
                        if let Some(stream) = &mut snapshot.stream {
                            stream.target_mbps = mbps;
                        }
                    });
                }
                self.console.lock().unwrap().on_status(status);
            }
            None => log::warn!("the host sent a state of the stream that the console cannot read"),
        }
    }

    /// The room and the volume that the Mac keeps. A choice that the Mac has not heard yet is the
    /// headset's own: it goes to the Mac once for each connection. A choice of the Mac applies here
    /// and stays for the time without a link.
    fn take_choices(&self, id: u64, choices: crate::console::HeadsetChoices) {
        let (room, volume, interface, theme, super_resolution) = {
            let console = self.console.lock().unwrap();
            let view = console.view();
            (view.room, view.volume, view.interface, view.theme, view.super_resolution)
        };
        let untold = choices.room.is_none()
            || choices.volume.is_none()
            || choices.interface.is_none()
            || choices.theme.is_none()
            || choices.super_resolution.is_none();
        if untold && self.told_choices.swap(id, Ordering::AcqRel) != id {
            use cranvr_common::menu::Request;
            if choices.room.is_none() {
                self.send_request(&Request::set("headset_room", room.key()));
            }
            if choices.volume.is_none() {
                self.send_request(&Request::set("headset_volume", volume.key()));
            }
            if choices.interface.is_none() {
                self.send_request(&Request::set("headset_interface", interface.key()));
            }
            if choices.theme.is_none() {
                self.send_request(&Request::set("headset_theme", theme.key()));
            }
            if choices.super_resolution.is_none() {
                self.send_request(&Request::set("headset_super_resolution", super_resolution.key()));
            }
        }
        // A launch that fixes the super-resolution level keeps it for A/B tests
        if let Some(chosen) = choices.super_resolution.filter(|chosen| *chosen != super_resolution && !settings::super_resolution_fixed()) {
            log::info!("the Mac sets super resolution to {}", chosen.key());
            self.super_resolution.store(chosen as u8, Ordering::Relaxed);
            self.console.lock().unwrap().set_super_resolution(chosen);
            settings::remember_super_resolution(chosen);
        }
        // A launch that fixes the theme keeps it for the test
        if let Some(chosen) = choices.theme.filter(|chosen| *chosen != theme && !settings::theme_fixed()) {
            log::info!("the Mac sets the theme to {}", chosen.key());
            self.console.lock().unwrap().set_theme(chosen);
            settings::remember_theme(chosen);
        }
        // A launch that fixes the interface keeps it for the test
        let _ = interface;
        if let Some(chosen) = choices.interface.filter(|_| !settings::interface_fixed()) {
            if self.console.lock().unwrap().should_apply_interface(chosen, Instant::now()) {
                log::info!("the Mac sets the interface to {}", chosen.key());
                self.choose_interface(chosen);
            }
        }
        if let Some(chosen) = choices.room.filter(|chosen| *chosen != room) {
            self.choose_room(chosen);
        }
        if let Some(chosen) = choices.volume.filter(|chosen| *chosen != volume) {
            log::info!("the Mac sets the volume to {}", chosen.label());
            self.choose_volume(chosen);
        }
    }

    pub fn console_chrome(&self) -> crate::console::Chrome {
        self.console.lock().unwrap().chrome()
    }

    pub fn console(&self) -> ConsoleView {
        self.console.lock().unwrap().view()
    }

    /// Active capture framing derived from the host menu's `capture_source`, game state, and
    /// negotiated stream eye size.
    pub fn capture_framing(&self) -> crate::capture_frame::CaptureFraming {
        let (source, game_running) = self.console.lock().unwrap().capture_source_and_game();
        let eye = self.snapshot.lock().unwrap().stream.as_ref().map(|s| s.eye);
        crate::capture_frame::CaptureFraming::from_host(source.as_deref(), game_running, eye)
    }

    /// One frame of the headset's input for the buttons of the controllers (see `controls.rs`).
    /// Returns the headset actions that fired in this frame. The console opens or closes here. The
    /// UI takes the other actions with `take_fires`.
    pub fn controls_frame(&self, input: &Input, now: Nanos) -> Vec<Fire> {
        // The host's word that a game runs can be late or missing, so a streaming link is enough to
        // ask for the hold
        let streams = self.snapshot.lock().unwrap().state == LinkState::Streaming;
        let fires = {
            let mut console = self.console.lock().unwrap();
            let controls = console.controls();
            let fires = self.runner.lock().unwrap().update(&controls, input, now, streams);
            for fire in &fires {
                if fire.action == ControlAction::Console {
                    console.toggle_open();
                }
            }
            fires
        };
        let mut queue = self.fires.lock().unwrap();
        queue.extend(fires.iter().filter(|fire| fire.action != ControlAction::Console));
        // The UI polls a few times a second. A queue that nobody drains must not grow.
        let extra = queue.len().saturating_sub(16);
        queue.drain(..extra);
        fires
    }

    /// The Mac's state of its recording of what the headset shows (`HostMsg::Recording`).
    pub(crate) fn set_recording(&self, id: u64, state: Recording) {
        if self.current.load(Ordering::Acquire) != id {
            return;
        }
        log::info!("the Mac's recording: runs {}, blocked {:?}, note {:?}", state.running, state.blocked, state.note);
        let mut slot = self.recording.lock().unwrap();
        slot.link = id;
        slot.state = state;
        slot.changes += 1;
    }

    /// The Mac's state of its headset screenshoter (`HostMsg::Screenshot`).
    pub(crate) fn set_screenshot(&self, id: u64, state: Screenshot) {
        if self.current.load(Ordering::Acquire) != id {
            return;
        }
        log::info!("the Mac's screenshoter: capturing {}, blocked {:?}, note {:?}", state.capturing, state.blocked, state.note);
        let mut slot = self.screenshot.lock().unwrap();
        slot.link = id;
        slot.state = state;
        slot.changes += 1;
    }

    /// What the game shows between its scenes (`HostMsg::GameScreen`).
    pub(crate) fn set_game_screen(&self, id: u64, screen: Option<GameScreen>) {
        if self.current.load(Ordering::Acquire) != id {
            return;
        }
        match &screen {
            Some(shown) => log::info!("the game's screen: {:?}, {} lines, message {:?}, facing {:?}", shown.loading, shown.lines.len(), shown.message, shown.facing_deg),
            None => log::info!("the game's screen hides"),
        }
        let mut slot = self.game_screen.lock().unwrap();
        slot.link = id;
        slot.screen = screen;
        slot.changes += 1;
    }

    /// A count that changes with the game's screen and with the link, so a look that finds it
    /// unchanged copies nothing.
    pub fn game_screen_changes(&self) -> (u64, u64) {
        (self.game_screen.lock().unwrap().changes, self.current.load(Ordering::Acquire))
    }

    /// The game's screen, while the link that sent it runs. A link that ends takes its screen along.
    pub fn game_screen(&self) -> Option<GameScreen> {
        let current = self.current.load(Ordering::Acquire);
        let slot = self.game_screen.lock().unwrap();
        (current != 0 && slot.link == current).then(|| slot.screen.clone()).flatten()
    }

    /// A count that changes with the recording's state and with the link, so a look that finds it
    /// unchanged copies nothing.
    pub fn recording_changes(&self) -> (u64, u64) {
        (self.recording.lock().unwrap().changes, self.current.load(Ordering::Acquire))
    }

    /// The Mac's state of its recording, while the link that sent it runs.
    pub fn recording(&self) -> Option<Recording> {
        let current = self.current.load(Ordering::Acquire);
        let slot = self.recording.lock().unwrap();
        (current != 0 && slot.link == current).then(|| slot.state.clone())
    }

    /// Whether the Mac's last state said that a recording ran when the link that sent it ended. The
    /// headset's own recorder records on without the Mac, and the Mac saves the recording once a link
    /// is back.
    pub fn recording_lost(&self) -> bool {
        let current = self.current.load(Ordering::Acquire);
        let slot = self.recording.lock().unwrap();
        slot.state.running && slot.link != 0 && slot.link != current
    }

    /// Asks the Mac to start a recording of what the headset shows, or to stop the one that runs.
    pub fn toggle_recording(&self) {
        self.send_request(&cranvr_common::menu::Request::Run { id: "recording.toggle".into(), subject: None });
    }

    /// Asks the Mac to start recording a cropped rectangle (`[u0, v0, u1, v1]`) of display `stream`.
    pub fn start_crop_recording(&self, stream: u8, bounds_uv: [f32; 4]) {
        let subject = format!("{stream},{:.5},{:.5},{:.5},{:.5}", bounds_uv[0], bounds_uv[1], bounds_uv[2], bounds_uv[3]);
        self.send_request(&cranvr_common::menu::Request::Run { id: "recording.crop".into(), subject: Some(subject) });
    }

    /// A count that changes with the screenshoter's state and with the link.
    pub fn screenshot_changes(&self) -> (u64, u64) {
        (self.screenshot.lock().unwrap().changes, self.current.load(Ordering::Acquire))
    }

    /// The Mac's state of its headset screenshoter, while the link that sent it runs.
    pub fn screenshot(&self) -> Option<Screenshot> {
        let current = self.current.load(Ordering::Acquire);
        let slot = self.screenshot.lock().unwrap();
        (current != 0 && slot.link == current).then(|| slot.state.clone())
    }

    /// Asks the Mac to take a screenshot of what the headset shows.
    pub fn take_screenshot(&self) {
        self.send_request(&cranvr_common::menu::Request::Run { id: "screenshot.take".into(), subject: None });
    }

    /// The Mac asks to open the hand menu (`HostMsg::OpenMenu`). The UI opens it with its next look.
    pub fn ask_for_menu(&self) {
        log::info!("the Mac asks to open the hand menu");
        self.menu_asked.store(true, Ordering::Relaxed);
    }

    /// A press of the Mac on the headset's own page (`HostMsg::HeadsetRequest`). The UI does it with
    /// its next look.
    pub fn ask_headset(&self, text: &str) {
        match serde_json::from_str(text).ok().as_ref().and_then(cranvr_common::menu::Request::from_json) {
            Some(request) => {
                log::info!("the Mac asks the headset for {text}");
                let mut queue = self.headset_requests.lock().unwrap();
                queue.push(request);
                // A queue that nobody drains must not grow
                let extra = queue.len().saturating_sub(16);
                queue.drain(..extra);
            }
            None => log::warn!("the Mac sent a request for the headset that it cannot read: {text}"),
        }
    }

    /// The Mac's presses on the headset's page since the last call
    pub fn take_headset_requests(&self) -> Vec<cranvr_common::menu::Request> {
        std::mem::take(&mut *self.headset_requests.lock().unwrap())
    }

    /// Whether the headset's page should be made and sent now: the link streams, and what the page
    /// shows `changed` now or since the last page went, or this link got no page yet. Otherwise the
    /// page costs nothing.
    pub fn headset_page_due(&self, changed: bool) -> bool {
        if changed {
            self.headset_page_changed.store(true, Ordering::Relaxed);
        }
        let id = self.current.load(Ordering::Acquire);
        let streaming = self.snapshot.lock().unwrap().state == LinkState::Streaming;
        let sent = self.headset_page_sent.lock().unwrap().as_ref().map(|(sent, _)| *sent);
        headset_page_due(id, streaming, self.headset_page_changed.load(Ordering::Relaxed), sent)
    }

    /// Sends the headset's own page to the Mac when it differs from the one that the link took last,
    /// or when the link is new.
    pub fn send_headset_page(&self, page: &cranvr_common::menu::Page) {
        let id = self.current.load(Ordering::Acquire);
        if id == 0 || self.snapshot.lock().unwrap().state != LinkState::Streaming {
            return;
        }
        let Ok(text) = serde_json::to_string(page) else { return };
        let mut sent = self.headset_page_sent.lock().unwrap();
        if sent.as_ref().is_some_and(|(last_id, last)| *last_id == id && *last == text) {
            // What the page reads changed, and the page did not: the Mac has it
            self.headset_page_changed.store(false, Ordering::Relaxed);
            return;
        }
        let taken = self.connection.lock().unwrap().as_ref().is_some_and(|connection| connection.send_headset_page(text.clone()));
        if taken {
            log::info!("the headset's page goes to the Mac: {} items, {} bytes", page.items.len(), text.len());
            *sent = Some((id, text));
            self.headset_page_changed.store(false, Ordering::Relaxed);
        }
    }

    /// Records whether the Mac's window shows the Headset card and wants the headset's counters on
    /// the current link. While off, the client makes and sends no counters page.
    pub fn set_counters_wanted(&self, on: bool) {
        let id = self.current.load(Ordering::Acquire);
        let next = if on { id } else { 0 };
        let prev = self.counters_for.swap(next, Ordering::Release);
        self.counters_immediate.store(on, Ordering::Release);
        if on {
            *self.counters_sent.lock().unwrap() = None;
            if prev != next && next != 0 {
                log::info!("the Mac asks for the headset's counters");
            }
        } else if prev != 0 {
            *self.counters_sent.lock().unwrap() = None;
            log::info!("the Mac hides the headset's counters");
        }
    }

    /// Returns true once after the Mac asks for counters so `stats_loop` replies without waiting.
    pub fn take_counters_immediate(&self) -> bool {
        self.counters_immediate.swap(false, Ordering::AcqRel)
    }

    /// Whether the headset's counters page should be made and sent now. Checks atomics first so a
    /// hidden Mac window costs nothing (no snapshot lock, no formatting, no send).
    pub fn counters_due(&self) -> bool {
        let id = self.current.load(Ordering::Acquire);
        let wanted = self.counters_for.load(Ordering::Acquire);
        if id == 0 || wanted != id {
            return false;
        }
        counters_due(id, self.snapshot.lock().unwrap().state == LinkState::Streaming, wanted)
    }

    /// Sends the headset's counters page to the Mac when requested on the current link and its text
    /// changed since the last send.
    pub fn send_headset_counters(&self, page: &cranvr_common::menu::Page) {
        if !self.counters_due() {
            return;
        }
        let id = self.current.load(Ordering::Acquire);
        let Ok(text) = serde_json::to_string(page) else { return };
        let mut sent = self.counters_sent.lock().unwrap();
        if sent.as_ref().is_some_and(|(last_id, last)| *last_id == id && *last == text) {
            return;
        }
        let first = sent.as_ref().is_none_or(|(last_id, _)| *last_id != id);
        let taken = self.connection.lock().unwrap().as_ref().is_some_and(|connection| connection.send_headset_page(text.clone()));
        if taken {
            if first {
                log::info!("the headset's counters go to the Mac: {} items, {} bytes", page.items.len(), text.len());
            } else {
                log::debug!("the headset's counters updated for the Mac: {} bytes", text.len());
            }
            *sent = Some((id, text));
        }
    }

    /// Sends Unicode text to type into the focused Mac window while streaming.
    pub fn send_key_text(&self, text: String) {
        if text.is_empty() || self.snapshot.lock().unwrap().state != LinkState::Streaming {
            return;
        }
        if let Some(connection) = self.connection.lock().unwrap().as_ref() {
            connection.send_key_text(text);
        }
    }

    /// Sends a key press with modifiers to the focused Mac window while streaming.
    pub fn send_key(&self, code: cranvr_proto::message::KeyCode, modifiers: cranvr_proto::message::KeyModifiers) {
        if self.snapshot.lock().unwrap().state != LinkState::Streaming {
            return;
        }
        if let Some(connection) = self.connection.lock().unwrap().as_ref() {
            connection.send_key(code, modifiers);
        }
    }

    /// Whether the Mac asked to open the hand menu since the last call
    pub fn take_menu_request(&self) -> bool {
        self.menu_asked.swap(false, Ordering::Relaxed)
    }

    /// The headset actions that fired and that the UI has not taken yet
    pub fn take_fires(&self) -> Vec<Fire> {
        std::mem::take(&mut *self.fires.lock().unwrap())
    }

    /// What the buttons of the controllers do now
    pub fn controls(&self) -> Controls {
        self.console.lock().unwrap().controls()
    }

    /// The user picked the next or the previous action for one button in the console. The Mac keeps
    /// the mapping, so the change goes to it. Without a link nothing changes.
    pub fn step_control(&self, hand: Hand, control: Control, step: i32) {
        let sent = self.console.lock().unwrap().step_control(hand, control, step, Instant::now());
        self.send_controls(sent);
    }

    /// The user picked when the controllers' models show in a game. The Mac keeps the choice with the
    /// mapping, so the change goes to it. Without a link nothing changes.
    pub fn choose_models(&self, choice: ModelsInGame) {
        let sent = self.console.lock().unwrap().pick_models(choice, Instant::now());
        self.send_controls(sent);
    }

    /// The user picked the hand that carries the hand menu. The Mac keeps the choice with the
    /// mapping, so the change goes to it. Without a link nothing changes.
    pub fn choose_menu_hand(&self, choice: MenuHand) {
        let sent = self.console.lock().unwrap().pick_menu_hand(choice, Instant::now());
        self.send_controls(sent);
    }

    /// The user asked for the standard mapping.
    pub fn reset_controls(&self) {
        let sent = self.console.lock().unwrap().reset_controls(Instant::now());
        self.send_controls(sent);
    }

    /// Assigns Open the menu to the left menu button and B while keeping every other binding.
    pub fn restore_menu_buttons(&self) {
        let sent = self.console.lock().unwrap().restore_menu_buttons(Instant::now());
        self.send_controls(sent);
    }

    fn send_controls(&self, controls: Option<Controls>) {
        let Some(controls) = controls else { return };
        settings::remember_controls(&controls);
        let request = cranvr_common::menu::Request::set("controls", controls.to_json());
        self.send_request(&request);
    }

    pub fn close_console(&self) {
        self.console.lock().unwrap().close();
    }

    /// Opens the console, as the hand menu asks. A game's start closes it again.
    pub fn open_console(&self) {
        self.console.lock().unwrap().open();
    }

    /// Opens the console on its page of the controls, or turns an open console to it.
    pub fn open_controls(&self) {
        log::info!("the hand menu asks for the page of the controls");
        crate::console::request_controls_page();
        self.console.lock().unwrap().open();
    }

    /// Opens the console on a page of the host, or turns an open console to it.
    pub fn open_page(&self, id: String) {
        crate::console::request_page(crate::console::Shown::Host(id));
        self.console.lock().unwrap().open();
    }

    /// The pages of the host's menu that the menus list: their ids and the words of their buttons.
    /// Empty without a menu.
    pub fn listed_pages(&self) -> Vec<(String, String)> {
        self.console.lock().unwrap().listed_pages()
    }

    /// True when the connected Mac reports that Desktop view is off.
    pub fn desktop_off(&self) -> bool {
        self.console.lock().unwrap().desktop_off()
    }

    /// Returns true once after the headset asked the Mac to turn on Desktop view.
    pub fn take_show_desktop(&self) -> bool {
        self.show_desktop_pending.swap(false, Ordering::AcqRel)
    }

    /// Opens the console and keeps it open when the link ends (see `settings::console_on_launch`).
    pub fn pin_console(&self) {
        self.console.lock().unwrap().pin();
    }

    /// Keeps the console closed when the first menu comes (see `settings::console_on_launch`).
    pub fn hold_console_closed(&self) {
        self.console.lock().unwrap().hold_closed();
    }

    /// What decides the room behind the panels: the user's choice and whether a game runs.
    pub fn backdrop(&self) -> Backdrop {
        self.console.lock().unwrap().backdrop(displays().game_runs())
    }

    /// Takes the saved choices of the console's Room and Volume settings and applies them. The
    /// headset's app calls it when it composes, before a link can start. Only the first call in
    /// the process loads.
    pub fn load_settings(&self) {
        if self.settings_loaded.swap(true, Ordering::AcqRel) {
            return;
        }
        let (room, volume, super_resolution) = (settings::room(), settings::volume(), settings::super_resolution());
        self.super_resolution.store(super_resolution as u8, Ordering::Relaxed);
        self.direct_surface_enabled.store(settings::direct_surface(), Ordering::Relaxed);
        {
            let mut console = self.console.lock().unwrap();
            console.set_room(room);
            console.set_volume(volume);
            console.set_interface(settings::interface());
            console.set_theme(settings::theme());
            console.set_super_resolution(super_resolution);
            if let Some(controls) = settings::controls() {
                console.set_controls(controls);
            }
        }
        audio::set_gain(volume.gain());
    }

    /// What shows behind the panels while no game runs, as the Mac keeps it.
    pub fn choose_room(&self, room: Room) {
        log::info!("the Mac sets the room to {}", room.key());
        self.console.lock().unwrap().set_room(room);
        settings::remember_room(room);
    }

    /// How the headset draws its menus, as the Mac keeps it.
    pub fn choose_interface(&self, interface: Interface) {
        self.console.lock().unwrap().set_interface(interface);
        settings::remember_interface(interface);
    }

    /// The user picks the interface in the headset: it applies at once, and the Mac keeps it.
    pub fn pick_interface(&self, interface: Interface) {
        log::info!("the user picks the {} interface", interface.key());
        self.console.lock().unwrap().pick_interface(interface, Instant::now());
        settings::remember_interface(interface);
        self.send_request(&cranvr_common::menu::Request::set("headset_interface", interface.key()));
    }

    /// How loud the sound plays, as the Mac keeps it.
    pub fn choose_volume(&self, volume: Volume) {
        self.console.lock().unwrap().set_volume(volume);
        audio::set_gain(volume.gain());
        settings::remember_volume(volume);
    }

    /// Sends a press of a console button to the host: a change of a setting or an action.
    pub fn send_request(&self, request: &cranvr_common::menu::Request) {
        if enables_desktop(request) {
            self.show_desktop_pending.store(true, Ordering::Release);
        } else if disables_desktop(request) {
            self.show_desktop_pending.store(false, Ordering::Release);
        }
        let text = request.to_json().to_string();
        log::info!("the console asks for {text}");
        if let Some(connection) = self.connection.lock().unwrap().as_ref() {
            connection.send_console(text);
        }
    }

    /// The frames that the headset took since the last call
    pub(crate) fn take_shown(&self) -> Vec<Shown> {
        self.table.lock().unwrap().shown.drain(..).collect()
    }
}

/// True when this console request turns on Mac desktop streaming in VR.
fn enables_desktop(request: &cranvr_common::menu::Request) -> bool {
    match request {
        cranvr_common::menu::Request::Set { id, subject: None, value } => {
            (id == "desktop" && value == cranvr_common::menu::ON)
                || id == "virtual_display"
                || (id == "vr_main_display" && value == cranvr_common::menu::ON)
        }
        _ => false,
    }
}

/// True when this console request turns off Mac desktop streaming in VR.
fn disables_desktop(request: &cranvr_common::menu::Request) -> bool {
    matches!(request, cranvr_common::menu::Request::Set { id, subject: None, value } if id == "desktop" && value == cranvr_common::menu::OFF)
}

/// The timing of a frame that the frame loop took at `intake`, in the headset frame whose display
/// time is `display.time`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IntakeTiming {
    display_time: Nanos,
    picked: Nanos,
    late: bool,
}

fn intake_timing(display: Display, intake: Nanos, target: Nanos, direct: bool) -> IntakeTiming {
    // The headset frame reaches the display this long after the take
    let lead = display.time.saturating_sub(intake);
    let period = display.period.max(1);
    let (display_time, late) = if target == 0 {
        (display.time, false)
    } else {
        // The display time closest to the target, on the grid of the headset's display times
        let steps = ((target as f64 - display.time as f64) / period as f64).round();
        let point = (display.time as f64 + steps * period as f64).max(0.0) as Nanos;
        // Direct surface swapchains have no client frame queue and present at `display.time`.
        let shown = if direct { display.time } else { point.max(display.time) };
        (shown, point < display.time)
    };
    IntakeTiming { display_time, picked: display_time.saturating_sub(lead), late }
}

/// A view that the headset refuses, because its picture has no area
const NO_VIEW: StreamedView = StreamedView {
    pose: XrPose::IDENTITY,
    fov: FieldOfView { angle_left: 0.0, angle_right: 0.0, angle_up: 0.0, angle_down: 0.0 },
    rect: CropRect { x: 0, y: 0, width: 0, height: 0 },
    foveation: None,
    super_resolution: None,
};

/// How the host's pictures lie in the decoded frame: the size of one eye's full view and, when the
/// host foveates, the layout that its encoder derived from the parameters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamLayout {
    /// One eye's full view in pixels
    pub eye: [u32; 2],
    pub foveation: Option<Foveation>,
}

impl StreamLayout {
    /// The layout of a stream with an eye of `eye` pixels and the foveation that the host chose.
    /// The host and the client derive the aligned sizes from the same parameters.
    pub fn new(eye: [u32; 2], foveation: Option<FoveationParams>) -> Self {
        Self { eye, foveation: foveation.map(|params| Foveation::new(eye, &FoveationConfig::from(params))) }
    }

    /// The size of one eye's picture in the frame: the encoded eye with its padding, or the eye
    pub fn eye_picture(&self) -> [u32; 2] {
        self.foveation.map_or(self.eye, |f| f.optimized)
    }

    /// The size of the decoded frame: both eyes side by side
    pub fn frame(&self) -> [u32; 2] {
        let [w, h] = self.eye_picture();
        [w * 2, h]
    }
}

/// The views of a frame from the render poses that the host sent with it. The two eyes lie side by
/// side in the picture. A foveated picture has the host's compressed layout. The right eye is
/// mirrored, as the foveated layout stores it. `fov` is the field of view of the full view that the host rendered.
/// The poses are in the headset's room. The target display time comes later (see `views_of`).
/// The views of a frame from the render poses that the host sent with it. With 1 slice the two eyes
/// lie side by side in one frame; with 2 slices each eye fills its own decoder frame starting at
/// `x = 0`. A foveated picture has the host's compressed layout with the right eye mirrored.
pub fn streamed_views_for_slices(eye_poses: &[Pose; 2], fov: &[Fov; 2], layout: &StreamLayout, slices: u8) -> StreamedViews {
    let [width, height] = layout.eye_picture();
    let stereo = slices >= 2;
    let view = |i: usize| StreamedView {
        pose: XrPose { position: eye_poses[i].position, orientation: eye_poses[i].orientation },
        fov: FieldOfView { angle_left: fov[i].left, angle_right: fov[i].right, angle_up: fov[i].up, angle_down: fov[i].down },
        rect: CropRect { x: if stereo { 0 } else { width * i as u32 }, y: 0, width, height },
        foveation: layout.foveation.map(|f| FoveatedEncoding {
            full_size: (layout.eye[0], layout.eye[1]),
            center_size: f.center_size,
            center_shift: f.center_shift,
            edge_ratio: f.edge_ratio,
            eye_size_ratio: f.eye_size_ratio,
            mirrored: i == 1,
        }),
        super_resolution: None,
    };
    StreamedViews { left: view(0), right: view(1), target_display_time: None, space_warp: None, sharpening: Sharpening::None }
}

/// Maps `SuperResolutionLevel` to OpenXR compositor sharpening (`XR_FB_composition_layer_settings`)
/// for zero-copy direct surface streams (`Low` = normal CAS, `Medium`/`High` = quality super resolution).
pub fn compositor_sharpening(level: SuperResolutionLevel) -> Sharpening {
    match level {
        SuperResolutionLevel::Off => Sharpening::None,
        SuperResolutionLevel::Low => Sharpening::Normal,
        SuperResolutionLevel::Medium | SuperResolutionLevel::High => Sharpening::Quality,
    }
}

/// Applies the live on-headset sharpening and super-resolution setting to a streamed frame.
/// When the OpenXR runtime supports `XR_FB_composition_layer_settings`, requests hardware
/// post-warp compositor sharpening (`Normal` / `Quality`) so lens distortion does not soften
/// foveated or EAC streams. Runs the GLES SGSR pass whenever upscaling is needed, when hardware
/// layer sharpening is unavailable, or at `High` as mild clamped pre-warp contrast restoration.
pub fn apply_super_resolution(views: &mut StreamedViews, native_eye: Option<[u32; 2]>, level: SuperResolutionLevel, layer_settings: bool) {
    views.sharpening = if layer_settings { compositor_sharpening(level) } else { Sharpening::None };
    let Some(sharpness) = level.sharpness() else {
        views.left.super_resolution = None;
        views.right.super_resolution = None;
        return;
    };
    for view in [&mut views.left, &mut views.right] {
        let base = view.foveation.map_or((view.rect.width, view.rect.height), |f| f.full_size);
        let output_size = match native_eye {
            Some([nw, nh]) if nw > 0 && nh > 0 => (nw.max(base.0), nh.max(base.1)),
            _ => base,
        };
        let upscaling = output_size.0 > base.0 || output_size.1 > base.1;
        let gles_sharpness = if !layer_settings || upscaling {
            Some(sharpness)
        } else if level == SuperResolutionLevel::High {
            Some(0.65)
        } else {
            None
        };
        view.super_resolution = gles_sharpness
            .filter(|_| output_size.0 > 0 && output_size.1 > 0)
            .map(|s| SuperResolution::new(output_size).with_sharpness(s));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fov() -> [Fov; 2] {
        let fov = Fov { left: -0.8, right: 0.7, up: 0.75, down: -0.9 };
        [fov, fov]
    }

    fn poses() -> [Pose; 2] {
        [Pose { position: [-0.03, 1.0, 0.0], ..Pose::IDENTITY }, Pose { position: [0.03, 1.0, 0.0], ..Pose::IDENTITY }]
    }

    #[test]
    fn the_two_eyes_lie_side_by_side_in_the_picture() {
        let layout = StreamLayout::new([1248, 1306], None);
        let views = streamed_views_for_slices(&poses(), &fov(), &layout, 1);
        assert_eq!(views.left.rect, CropRect { x: 0, y: 0, width: 1248, height: 1306 });
        assert_eq!(views.right.rect, CropRect { x: 1248, y: 0, width: 1248, height: 1306 });
        let sliced = streamed_views_for_slices(&poses(), &fov(), &layout, 2);
        assert_eq!(sliced.left.rect, CropRect { x: 0, y: 0, width: 1248, height: 1306 });
        assert_eq!(sliced.right.rect, CropRect { x: 0, y: 0, width: 1248, height: 1306 });
        assert_eq!(views.right.pose.position, [0.03, 1.0, 0.0]);
        assert_eq!((views.left.fov.angle_left, views.left.fov.angle_down), (-0.8, -0.9));
        assert!(views.left.foveation.is_none() && views.target_display_time.is_none());
        assert_eq!(layout.frame(), [2496, 1306]);
    }

    #[test]
    fn a_foveated_eye_has_the_layout_that_the_hosts_encoder_aligned() {
        // The aligned values of an eye of 640 by 720 pixels: Cranpose's demo clip holds them
        let params = FoveationParams { center_size: [0.45, 0.4], center_shift: [0.4, 0.1], edge_ratio: [4.0, 5.0] };
        let layout = StreamLayout::new([640, 720], Some(params));
        assert_eq!(layout.eye_picture(), [384, 384]);
        let views = streamed_views_for_slices(&poses(), &fov(), &layout, 1);
        let left = views.left.foveation.unwrap();
        assert_eq!(left.full_size, (640, 720));
        assert!((left.center_size[0] - 0.45).abs() < 1e-3 && (left.center_size[1] - 0.3889).abs() < 1e-3);
        assert!((left.center_shift[0] - 0.4091).abs() < 1e-3 && (left.center_shift[1] - 0.1136).abs() < 1e-3);
        assert!((left.eye_size_ratio[0] - 0.9792).abs() < 1e-3 && (left.eye_size_ratio[1] - 0.9583).abs() < 1e-3);
        assert_eq!(left.edge_ratio, [4.0, 5.0]);
        assert!(!left.mirrored && views.right.foveation.unwrap().mirrored);
        // Each eye's rectangle is the padded encoded eye. The right eye is the right half
        assert_eq!(views.left.rect, CropRect { x: 0, y: 0, width: 384, height: 384 });
        assert_eq!(views.right.rect, CropRect { x: 384, y: 0, width: 384, height: 384 });
        assert_eq!(layout.frame(), [768, 384]);
    }

    #[test]
    fn a_quest_3_eye_foveates_to_about_a_third_of_the_pixels() {
        let params = FoveationParams { center_size: [0.45, 0.4], center_shift: [0.4, 0.1], edge_ratio: [4.0, 5.0] };
        let layout = StreamLayout::new([1680, 1760], Some(params));
        let [w, h] = layout.eye_picture();
        assert_eq!((w % 32, h % 32), (0, 0));
        let share = f64::from(w * h) / f64::from(1680 * 1760);
        assert!((0.28..0.36).contains(&share), "{share}");
    }

    #[test]
    fn a_link_that_streamed_connects_again_after_a_pause_and_one_that_never_did_does_not() {
        let start = Instant::now();
        let failed = LinkState::Failed("the link ended".into());
        let mut wanted = Wanted { host: "mac".into(), fingerprint: None, media: MediaChoice::Auto, streamed: false, failed_at: None, paused_while_hidden: false };
        // Never streamed: the failure stays, as the panel shows why
        assert!(!wanted.due(&LinkState::Connecting, Focus::Focused, start));
        assert!(!wanted.due(&failed, Focus::Focused, start) && !wanted.due(&failed, Focus::Focused, start + Duration::from_secs(60)));
        // Streaming, then the host restarts: wait for the pause, then connect again
        assert!(!wanted.due(&LinkState::Streaming, Focus::Focused, start));
        assert!(!wanted.due(&failed, Focus::Focused, start + Duration::from_secs(1)));
        assert!(!wanted.due(&failed, Focus::Focused, start + Duration::from_secs(2) + Duration::from_millis(900)));
        assert!(wanted.due(&failed, Focus::Focused, start + Duration::from_secs(3) + Duration::from_millis(100)));
        // The attempt fails again (the host is still down): the next try follows after a new pause.
        // The caller starts it with `streamed` kept, so the failed state does not end the retries.
        assert!(wanted.streamed);
    }

    #[test]
    fn a_link_that_drops_while_hidden_waits_and_reconnects_immediately_on_return() {
        let start = Instant::now();
        let failed = LinkState::Failed("the link ended".into());
        let mut wanted = Wanted { host: "mac".into(), fingerprint: None, media: MediaChoice::Auto, streamed: false, failed_at: None, paused_while_hidden: false };
        assert!(!wanted.due(&LinkState::Streaming, Focus::Focused, start));
        // While hidden (headset asleep or another app open), do not retry in the background
        assert!(!wanted.due(&failed, Focus::Hidden, start + Duration::from_secs(1)));
        assert!(!wanted.due(&failed, Focus::Hidden, start + Duration::from_secs(30)));
        // As soon as focus returns, reconnect without waiting RECONNECT_AFTER
        assert!(wanted.due(&failed, Focus::Focused, start + Duration::from_secs(30)));
    }

    // A cable that fell back to Wi-Fi meets the Mac's card for a new headset. A no from the Mac's
    // user ends the tries: the panel keeps the answer until the user presses the Mac again.
    #[test]
    fn a_refusal_ends_the_tries_of_a_link_that_streamed() {
        let start = Instant::now();
        let failed = LinkState::Failed("The Mac denied this headset. Press the Mac to ask again.".into());
        let mut wanted = Wanted { host: "mac".into(), fingerprint: None, media: MediaChoice::Auto, streamed: false, failed_at: None, paused_while_hidden: false };
        assert!(!wanted.due(&LinkState::Streaming, Focus::Focused, start));
        wanted.give_up();
        assert!(!wanted.due(&failed, Focus::Focused, start) && !wanted.due(&failed, Focus::Focused, start + Duration::from_secs(60)));
        // A new press starts a new connection, whose streaming makes retries count again
        assert!(!wanted.due(&LinkState::Streaming, Focus::Focused, start));
        assert!(!wanted.due(&failed, Focus::Focused, start));
        assert!(wanted.due(&failed, Focus::Focused, start + Duration::from_secs(3)));
    }

    #[test]
    fn a_link_that_waits_for_the_mac_is_neither_streaming_nor_due_for_a_new_try() {
        let start = Instant::now();
        let mut wanted = Wanted { host: "mac".into(), fingerprint: None, media: MediaChoice::Auto, streamed: false, failed_at: None, paused_while_hidden: false };
        let waiting = LinkState::Waiting { code: "123 456".into(), host: "Mac".into() };
        assert!(!wanted.due(&waiting, Focus::Focused, start) && !wanted.due(&waiting, Focus::Focused, start + Duration::from_secs(60)));
        assert!(!wanted.streamed);
    }

    fn display(time: Nanos) -> Display {
        Display { time, period: 8_333_333, offset: 0 }
    }

    #[test]
    fn a_frame_taken_for_its_own_point_has_the_lead_of_the_headset_frame() {
        // The headset frame reaches the display 16 ms after the take. The frame's target is that display time.
        let d = display(1_000_000_000);
        let t = intake_timing(d, 984_000_000, 1_000_000_000, false);
        assert_eq!(t, IntakeTiming { display_time: 1_000_000_000, picked: 984_000_000, late: false });
        // A target with a little jitter still means this point
        assert_eq!(intake_timing(d, 984_000_000, 1_001_500_000, false).display_time, 1_000_000_000);
        // A frame with no target shows at the headset frame's display time
        assert_eq!(intake_timing(d, 984_000_000, 0, false), IntakeTiming { display_time: 1_000_000_000, picked: 984_000_000, late: false });
    }

    #[test]
    fn an_early_frame_waits_for_its_point_and_a_late_frame_shows_at_once() {
        let d = display(1_000_000_000);
        // Two points early: buffered mode waits for the later grid point
        let early = intake_timing(d, 984_000_000, 1_016_666_666, false);
        assert_eq!((early.display_time, early.picked, early.late), (1_016_666_666, 1_000_666_666, false));
        // Direct surface mode has no client frame queue and presents immediately at `display.time`
        let direct_early = intake_timing(d, 984_000_000, 1_016_666_666, true);
        assert_eq!((direct_early.display_time, direct_early.picked, direct_early.late), (1_000_000_000, 984_000_000, false));
        // One point late: both modes show immediately and flag `late`
        let late = intake_timing(d, 984_000_000, 991_666_667, false);
        assert_eq!((late.display_time, late.picked, late.late), (1_000_000_000, 984_000_000, true));
        let direct_late = intake_timing(d, 984_000_000, 991_666_667, true);
        assert_eq!((direct_late.display_time, direct_late.picked, direct_late.late), (1_000_000_000, 984_000_000, true));
    }

    #[test]
    fn the_headsets_page_is_made_for_a_new_link_and_after_a_change_only() {
        // No link, or a link that does not stream yet: nothing
        assert!(!headset_page_due(0, true, true, None));
        assert!(!headset_page_due(3, false, true, None));
        // A new link gets the page once
        assert!(headset_page_due(3, true, false, None));
        assert!(headset_page_due(3, true, false, Some(2)));
        // A link that has the page gets it again only after a change
        assert!(!headset_page_due(3, true, false, Some(3)));
        assert!(headset_page_due(3, true, true, Some(3)));
    }

    #[test]
    fn super_resolution_targets_native_eye_and_clears_when_off() {
        let layout = StreamLayout::new([1344, 1408], None);
        let mut views = streamed_views_for_slices(&poses(), &fov(), &layout, 2);

        apply_super_resolution(&mut views, Some([2064, 2208]), SuperResolutionLevel::Medium, false);
        assert_eq!(views.sharpening, Sharpening::None);
        assert_eq!(views.left.super_resolution, Some(SuperResolution::new((2064, 2208)).with_sharpness(0.75)));
        assert_eq!(views.right.super_resolution, Some(SuperResolution::new((2064, 2208)).with_sharpness(0.75)));

        apply_super_resolution(&mut views, Some([2064, 2208]), SuperResolutionLevel::High, true);
        assert_eq!(views.sharpening, Sharpening::Quality);
        assert_eq!(views.left.super_resolution, Some(SuperResolution::new((2064, 2208)).with_sharpness(1.0)));

        // At 1:1 native or panel resolution with layer_settings, Low and Medium rely on hardware
        // post-warp sharpening without extra GLES taps; High combines mild pre-warp and Quality.
        let panel_layout = StreamLayout::new([2064, 2162], Some(cranvr_common::foveation::FoveationConfig::default().into()));
        let mut panel_views = streamed_views_for_slices(&poses(), &fov(), &panel_layout, 2);
        apply_super_resolution(&mut panel_views, Some([1680, 1760]), SuperResolutionLevel::Medium, true);
        assert_eq!(panel_views.sharpening, Sharpening::Quality);
        assert!(panel_views.left.super_resolution.is_none());
        apply_super_resolution(&mut panel_views, Some([1680, 1760]), SuperResolutionLevel::High, true);
        assert_eq!(panel_views.sharpening, Sharpening::Quality);
        assert_eq!(panel_views.left.super_resolution, Some(SuperResolution::new((2064, 2162)).with_sharpness(0.65)));

        apply_super_resolution(&mut views, Some([2064, 2208]), SuperResolutionLevel::Off, true);
        assert_eq!(views.sharpening, Sharpening::None);
        assert!(views.left.super_resolution.is_none());
        assert!(views.right.super_resolution.is_none());
    }

    #[test]
    fn headset_defaults_keep_super_resolution_and_direct_surface_off() {
        assert_eq!(SuperResolutionLevel::default(), SuperResolutionLevel::Off);
        assert!(!settings::direct_surface());
    }

    #[test]
    fn compositor_sharpening_maps_levels_and_keeps_direct_surface_when_supported() {
        assert_eq!(compositor_sharpening(SuperResolutionLevel::Off), Sharpening::None);
        assert_eq!(compositor_sharpening(SuperResolutionLevel::Low), Sharpening::Normal);
        assert_eq!(compositor_sharpening(SuperResolutionLevel::Medium), Sharpening::Quality);
        assert_eq!(compositor_sharpening(SuperResolutionLevel::High), Sharpening::Quality);

        let hub = Hub::new();
        hub.direct_surface_enabled.store(true, Ordering::Relaxed);
        hub.super_resolution.store(SuperResolutionLevel::High as u8, Ordering::Relaxed);
        hub.attach(Some(HeadsetProperties { layer_settings: false, ..Default::default() }), None);
        assert!(!hub.wants_direct_surface(false));
        assert!(!hub.wants_direct_surface_flip());

        hub.attach(Some(HeadsetProperties { layer_settings: true, ..Default::default() }), None);
        assert!(hub.wants_direct_surface(false));
        assert!(hub.wants_direct_surface_flip());
        assert!(!hub.wants_direct_surface(true));
    }
}
