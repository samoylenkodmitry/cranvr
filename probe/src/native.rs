//! The probe as a client of cranvr's protocol. It behaves like a
//! headset app:
//! - connects to the host, agrees on a stream and sends synthetic tracking once per refresh;
//! - receives the media, restores lost packets with the parity and decodes with VideoToolbox;
//! - reports to the host what a real headset reports: the decode end and the display time of each
//!   frame. It also reports the loss that it saw;
//! - checks the eye badges that the host draws, as by the eye badges of the host's scene.
//!
//! The display is simulated. It refreshes on a fixed grid of the stream's rate. A decoded frame
//! gets the first refresh after its decode. The display times in the report lie on that grid. The
//! host's display clock follows it as it would follow a real compositor's.
//!
//! `--drop-percent` drops that share of the media packets before the receiver sees them, so a
//! run on loopback can show the parity at work.

use crate::{
    badge_points, compositor,
    displays::{DisplayPlan, DisplaySet},
    hands,
    native_desktop::DesktopProbe,
    tracked,
};
use cranvr_common::foveation::{Foveation, FoveationConfig};
use cranvr_proto::{
    clock::{now_ns as process_now_ns, ClockSync},
    link::{ClientLink, ClientSide, Incoming},
    media::{FrameReceiver, Received},
    message::{
        buttons, display_index, window_index, ClientCaps, ClientDatagram, ClientMsg, FrameTiming, Focus, HandInput, HostDatagram, HostMsg, Input,
        InputHold, KeyCode, KeyModifiers, LiftedWindow, LossReport, Ping, Pong, Tracking, Views, WindowRequest, DESKTOP_STREAM,
    },
    tracking::{BodySet, Features},
    wire::{Codec, Fov, Motion, Pose},
    Error,
};
use cranvr_vt::{DecodedFrame, Decoder};
use std::{
    collections::VecDeque,
    f32::consts::FRAC_PI_4,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

/// One timed keyboard message sent by `--keyboard-script` or `--keyboard-step`.
#[derive(Clone, Debug)]
pub enum KeyboardAction {
    Text(String),
    Key { code: KeyCode, modifiers: KeyModifiers },
}

pub struct Options {
    pub seconds: f32,
    /// Expect the fake game's badges (left blue, right red)
    pub game: bool,
    /// Count every frame of the right size
    pub any_picture: bool,
    pub connect: SocketAddr,
    /// Ask for the media over TCP, as a USB link needs it
    pub tcp: bool,
    pub drop_percent: f32,
    /// Ask for the desktop stream, play a pointer script and count the sound
    pub desktop: bool,
    /// How many displays the probe shows: the first one and the ones that it asks the host to add.
    /// It removes the last one near the end of the run. 0 and 1 mean the first display only.
    pub displays: u8,
    /// Against a game that runs: wish no display for the first seconds, show the displays for a
    /// while, then hide them (see `displays.rs`)
    pub displays_in_game: bool,
    /// The most pictures a second of each display's wish, in place of the client's rule
    pub display_fps: Option<u8>,
    pub display_width: Option<u32>,
    /// Where the first display's pictures go (`--save-display`)
    pub save_display: Option<std::path::PathBuf>,
    /// Optional Annex-B HEVC dump of stream 0 parameter sets and received access units (`--save-hevc`)
    pub save_hevc: Option<std::path::PathBuf>,
    /// Offer a microphone: while the host asks, the probe sends a click every 500 ms
    pub microphone: bool,
    /// The right hand points at a panel in every other window of its script: its input is the
    /// panel's press, which the host must hold back from the game. The fake game checks that none
    /// of it arrives (`--expect-held`).
    pub hold_script: bool,
    /// Both hands point at a panel all the time: the host must make the game's controllers of the
    /// tracked hands with rest values (`--expect-hand-held` of the fake game)
    pub hold_hands: bool,
    /// Offer hands, body, face and eyes and send them when the host asks (see `tracked.rs`)
    pub tracking: bool,
    /// With `tracking`: no controller is tracked
    pub no_controllers: bool,
    /// The head stands still, as it does with `tracking`, so that a game's room is the probe's room
    /// and its controller poses can be compared with the script's numbers
    pub still_head: bool,
    /// The view of a Quest 3's eyes: 54 degrees out, 40 in, 44 up and 55 down (default: 45 degrees each way). A
    /// runtime that swaps the up and down angles then leaves the lower part of each eye black.
    pub quest_view: bool,
    /// Both hands play their script this many meters higher. The hands of the script lie below the view of a
    /// headset with a 45 degree field, so a game's picture does not show them; raised by 0.4 m they lie in front
    /// of the chest and a test run can see their models in the host's copy of the eyes.
    pub hands_lift: f32,
    /// With `tracking`: where the face comes from
    pub face_source: tracked::FaceSource,
    /// Loses the input focus at this many seconds for this many seconds, as under the system's
    /// menu: the probe tells the host, sends no tracking and no input, and counts the frames that
    /// still arrive
    pub pause: Option<(f32, f32)>,
    /// Pulls the left trigger once: when it starts and how long it stays, in seconds. The script of
    /// the cycle (the left grip, the right trigger, A and the right stick) is off then, so the pulls
    /// are the only presses.
    pub left_trigger: Option<(f32, f32)>,
    /// The left controller's menu button goes down at this many seconds for 0.3 s, once
    pub menu: Option<f32>,
    /// Pulls the right trigger once, in the same way
    pub right_trigger: Option<(f32, f32)>,
    /// Once a second the left grip squeezes and lets go between two inputs, as in headset frames
    /// that the client's sender took too late: the input shows the grip at rest, and its counts show
    /// the press and the release. The script of the cycle is off then.
    pub taps: bool,
    /// Sends one request of the console at this many seconds, as a press on a button of the headset's console
    /// does: a JSON object such as `{"action": "set", "id": "fps", "value": "90"}`
    pub console: Option<(f32, String)>,
    /// Timed keyboard actions sent over the reliable control channel.
    pub keyboard: Vec<(f32, KeyboardAction)>,
    /// Fixed Ed25519 seed for the probe's client identity, for pairing tests.
    pub identity: Option<[u8; cranvr_proto::identity::KEY_LEN]>,
    /// When this file appears the probe ends cleanly before `seconds` runs out.
    pub stop_file: Option<std::path::PathBuf>,
    /// Timed `WindowRequest::Probe` calls on display 1 (`--probe-window AT:U,V`).
    pub probe_windows: Vec<(f32, [f32; 2])>,
    /// Timed `WindowRequest::Lift` call on display 1 (`--lift-window AT:U,V`).
    pub lift_window: Option<(f32, [f32; 2])>,
    /// Timed `WindowRequest::Focus` call for the first lifted window (`--focus-window AT`).
    pub focus_window: Option<f32>,
    /// Time in seconds to hide display 1 and wish the first lifted window's standalone crop stream.
    pub hide_display: Option<f32>,
    /// Time in seconds to hide the lifted window's standalone crop stream.
    pub hide_window: Option<f32>,
}

/// The probe's clock runs this far ahead of the process clock, as a headset's clock has its own
/// zero. The host and the probe are both fresh processes on one Mac. Without the skew their clocks
/// would start within a millisecond of each other. The clock sync would have nothing to find.
const CLOCK_SKEW_NS: u64 = 123_456_789_012;

/// The probe's monotonic clock in nanoseconds.
pub(crate) fn now_ns() -> u64 {
    process_now_ns() + CLOCK_SKEW_NS
}

/// Where the probe's eyes sit to the left and to the right of its head, in meters.
const EYE_X: f32 = 0.032;

/// How often the client reports its loss. A unit may wait this long for its packets.
const REPORT_EVERY: Duration = Duration::from_millis(100);
const UNIT_TIMEOUT: Duration = Duration::from_millis(100);
const PING_EVERY: Duration = Duration::from_millis(200);
/// The least time between two key frame requests
const KEY_REQUEST_GAP: Duration = Duration::from_millis(250);

/// xorshift64*, for the packet drops: the same drops on every run.
struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        ((self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as f32) / (1u64 << 24) as f32
    }
}

#[derive(Default)]
struct Counters {
    packets: AtomicU64,
    dropped: AtomicU64,
    malformed: AtomicU64,
    key_requests: AtomicU64,
    haptics: AtomicU64,
    /// Pulses with no amplitude, and the strongest amplitude (as f32 bits) among the others: what a game's
    /// pulses were worth
    haptics_zero: AtomicU64,
    haptics_max_bits: AtomicU32,
    audio_packets: AtomicU64,
    audio_frames: AtomicU64,
    audio_peak: AtomicU32,
}

/// What the decode thread measured, in ms per frame.
#[derive(Default)]
struct Latencies {
    /// Tracking sample to display
    pose_to_display: Vec<f64>,
    /// Tracking sample to the end of the decode
    pose_to_decode: Vec<f64>,
    /// Tracking sample to the start of the host's send
    pose_to_send: Vec<f64>,
    /// The host's send to the last packet's arrival
    network: Vec<f64>,
    /// The last packet's arrival to the end of the decode
    decode: Vec<f64>,
    /// The display time at which the model of the headset shows a frame, minus the host's target
    target_gap: Vec<f64>,
}

struct Shared {
    link: ClientLink,
    /// The host asks for the microphone
    recording: AtomicBool,
    receiver: Mutex<FrameReceiver>,
    clock: Mutex<ClockSync>,
    /// The head poses that the probe sent, by sample time. The decoder checks the eye poses that
    /// come back in the frame metadata against them.
    sent_poses: Mutex<VecDeque<(u64, Pose)>>,
    /// The time at which the probe's head had no turn. The head's pose is a function of time
    /// since then: it turns at a constant rate about the vertical axis.
    pose_origin: u64,
    /// Frames wait for a key frame at the start and after a lost unit
    waiting_key: AtomicBool,
    last_key_request: Mutex<Instant>,
    /// The decoder config and how many times it came
    config: Mutex<(u64, Vec<u8>)>,
    counters: Counters,
    totals: Mutex<LossReport>,
    drop_percent: f32,
    rng: Mutex<Rng>,
    stop: AtomicBool,
    /// The desktop stream and the sound, with `--desktop`
    desktop: Option<Arc<DesktopProbe>>,
    /// Optional Annex-B HEVC output path for stream 0
    save_hevc: Option<std::path::PathBuf>,
    /// The displays after the first (see `displays.rs`)
    displays: Arc<DisplaySet>,
    hold_script: bool,
    hold_hands: bool,
    /// Whether the host has said that a game runs
    game_runs: AtomicBool,
    /// The tracking that the host asked for last, as bits of `Features`, and what the probe sent
    wish: AtomicU8,
    tracking: bool,
    still_head: bool,
    hands_lift: f32,
    no_controllers: bool,
    face_source: tracked::FaceSource,
    sent_tracking: [AtomicU64; 4],
    pause: Option<(f32, f32)>,
    left_trigger: Option<(f32, f32)>,
    menu: Option<f32>,
    right_trigger: Option<(f32, f32)>,
    taps: bool,
    console: Option<(f32, String)>,
    keyboard: Vec<(f32, KeyboardAction)>,
    probe_windows: Vec<(f32, [f32; 2])>,
    lift_window: Option<(f32, [f32; 2])>,
    focus_window: Option<f32>,
    hide_display: Option<f32>,
    hide_window: Option<f32>,
    lifted_windows: Mutex<Vec<LiftedWindow>>,
    window_probes: Mutex<Vec<Arc<DesktopProbe>>>,
    /// Frames of the eye stream that arrived, for the pause test
    units_seen: AtomicU64,
    /// What the pause test measured: frames that arrived in the first 0.3 s of the pause, frames
    /// after that until the focus returned, and frames in the 1.5 s after the return
    pause_result: Mutex<Option<PauseResult>>,
}

/// What the pause test counted.
#[derive(Clone, Copy, Debug, Default)]
struct PauseResult {
    /// Frames in the 0.3 s after the pause began: the ones that were on their way
    settling: u64,
    /// Frames from then to the end of the pause
    paused: u64,
    /// Frames in the 1.5 s after the focus returned
    resumed: u64,
    /// Frames in the 1.5 s before the pause began
    before: u64,
}

impl Shared {
    fn window_probe(&self, stream: u8) -> Option<Arc<DesktopProbe>> {
        self.window_probes.lock().unwrap().iter().find(|p| p.stream == stream).cloned()
    }

    fn ensure_window_probe(&self, stream: u8) -> Arc<DesktopProbe> {
        let mut probes = self.window_probes.lock().unwrap();
        if let Some(existing) = probes.iter().find(|p| p.stream == stream) {
            return Arc::clone(existing);
        }
        let probe = DesktopProbe::new(stream, None);
        probes.push(Arc::clone(&probe));
        probe
    }

    fn request_key_frame(&self, frame: u32) {
        let mut last = self.last_key_request.lock().unwrap();
        if last.elapsed() < KEY_REQUEST_GAP {
            return;
        }
        *last = Instant::now();
        self.counters.key_requests.fetch_add(1, Ordering::Relaxed);
        self.link.duplex.send_control(&ClientMsg::RequestKeyFrame { stream: 0, frame }).ok();
    }
}

/// The height of the probe's floor in its room, in meters
const PROBE_FLOOR: f32 = -0.3;

fn caps(tcp: bool, quest_view: bool, microphone: bool) -> ClientCaps {
    let fov = if quest_view {
        let degrees = |d: f32| d.to_radians();
        let left = Fov { left: degrees(-54.0), right: degrees(40.0), up: degrees(44.0), down: degrees(-55.0) };
        [left, Fov { left: -left.right, right: -left.left, ..left }]
    } else {
        let fov = Fov { left: -FRAC_PI_4, right: FRAC_PI_4, up: FRAC_PI_4, down: -FRAC_PI_4 };
        [fov, fov]
    };
    let eye = |x: f32| Pose { position: [x, 0.0, 0.0], ..Pose::IDENTITY };
    ClientCaps {
        name: "cranvr-probe".into(),
        eye_size: [2064, 2208], // Quest 3
        views: Views { fov, eye_pose: [eye(-EYE_X), eye(EYE_X)] },
        // A Quest 3's rates. The higher ones measure how much room the stream leaves
        refresh_rates: vec![72.0, 80.0, 90.0, 120.0, 144.0, 165.0, 180.0, 240.0],
        codecs: vec![Codec::Hevc],
        decoders: 1,
        foveation: true,
        tcp_only: tcp,
        // The probe's TCP media stands for `adb reverse` over the cable
        cable: tcp,
        microphone,
        screen_capture: false,
        media_sync: false,
        flip_eye_y: false,
        link_kbps: None,
    }
}

struct ApprovalObserver {
    deadline: Option<Instant>,
    wait_for: Duration,
}

impl cranvr_proto::link::ConnectObserver for ApprovalObserver {
    fn waiting(&mut self, code: u32, host_name: &str) {
        println!("probe: waiting for approval on {host_name} with code {}", cranvr_proto::identity::format_code(code));
        self.deadline = Some(Instant::now() + self.wait_for);
    }

    fn cancelled(&self) -> bool {
        self.deadline.is_some_and(|deadline| Instant::now() >= deadline)
    }
}

/// Runs the probe and returns its exit code: 0 when at least half of the expected frames arrived
/// and decoded with the right badges.
pub fn run(o: Options) -> i32 {
    println!("probe: waiting for the host at {} (run cranvr-host)", o.connect);
    let started = Instant::now();
    // A fixed seed lets a pairing test reconnect with the same key; otherwise each run makes a fresh one.
    let identity = match o.identity {
        Some(seed) => cranvr_proto::identity::Identity::from_seed(seed),
        None => cranvr_proto::identity::Identity::generate().expect("random numbers for the probe's key"),
    };
    if o.identity.is_some() {
        println!("probe: identity {}", cranvr_proto::identity::to_hex(&identity.public_key()));
    }
    let wait_for = Duration::from_secs_f32(o.seconds.max(0.5));
    let link = loop {
        let mut observer = ApprovalObserver { deadline: None, wait_for };
        match ClientLink::connect_with(o.connect, &caps(o.tcp, o.quest_view, o.microphone), &identity, None, Duration::from_secs(5), &mut observer) {
            Ok(link) => break link,
            // If the host asked for approval and the wait ended, stop right away instead of retrying.
            Err(Error::Closed) if observer.deadline.is_some() => {
                eprintln!("probe: approval timed out after {:.1} s", wait_for.as_secs_f32());
                return 2;
            }
            // The host is not up yet, or not ready
            Err(Error::Io(_) | Error::Timeout | Error::Closed) if started.elapsed() < Duration::from_secs(60) => {
                thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                eprintln!("probe: cannot connect: {e}");
                return 1;
            }
        }
    };
    let stream = link.welcome.stream.clone();
    let foveation = stream.foveation.map(|f| Foveation::new(stream.eye_size, &FoveationConfig::from(f)));
    let expected_size = foveation.map_or((stream.eye_size[0] as usize * 2, stream.eye_size[1] as usize), |f| {
        (f.optimized[0] as usize * 2, f.optimized[1] as usize)
    });
    let fps = stream.refresh_hz;
    println!(
        "probe: streaming started: {}x{} per eye at {fps} Hz, foveated: {}, expecting {}x{} frames, {} media, parity packets from the host",
        stream.eye_size[0],
        stream.eye_size[1],
        foveation.is_some(),
        expected_size.0,
        expected_size.1,
        if link.duplex.has_udp() { "UDP" } else { "TCP" },
    );
    let shared = Arc::new(Shared {
        link,
        recording: AtomicBool::new(false),
        receiver: Mutex::new(FrameReceiver::new()),
        clock: Mutex::new(ClockSync::new()),
        sent_poses: Mutex::new(VecDeque::new()),
        pose_origin: now_ns(),
        waiting_key: AtomicBool::new(true),
        last_key_request: Mutex::new(Instant::now() - KEY_REQUEST_GAP),
        config: Mutex::new((0, Vec::new())),
        counters: Counters::default(),
        totals: Mutex::new(LossReport::default()),
        drop_percent: o.drop_percent,
        rng: Mutex::new(Rng(0x9E37_79B9_7F4A_7C15)),
        stop: AtomicBool::new(false),
        desktop: (o.desktop || o.displays > 1 || o.displays_in_game || o.lift_window.is_some() || !o.probe_windows.is_empty())
            .then(|| DesktopProbe::new(DESKTOP_STREAM, o.save_display.clone())),
        save_hevc: o.save_hevc.clone(),
        displays: DisplaySet::new(DisplayPlan { wanted: o.displays.max(1), in_game: o.displays_in_game, max_fps: o.display_fps, max_width: o.display_width }),
        hold_script: o.hold_script,
        hold_hands: o.hold_hands,
        game_runs: AtomicBool::new(false),
        wish: AtomicU8::new(0),
        tracking: o.tracking,
        still_head: o.tracking || o.still_head,
        hands_lift: o.hands_lift,
        no_controllers: o.no_controllers,
        face_source: o.face_source,
        sent_tracking: Default::default(),
        pause: o.pause,
        left_trigger: o.left_trigger,
        menu: o.menu,
        right_trigger: o.right_trigger,
        taps: o.taps,
        console: o.console.clone(),
        keyboard: o.keyboard.clone(),
        probe_windows: o.probe_windows.clone(),
        lift_window: o.lift_window,
        focus_window: o.focus_window,
        hide_display: o.hide_display,
        hide_window: o.hide_window,
        lifted_windows: Mutex::new(Vec::new()),
        window_probes: Mutex::new(Vec::new()),
        units_seen: AtomicU64::new(0),
        pause_result: Mutex::new(None),
    });
    if o.tracking {
        // The probe offers every feature that the protocol has, and names the face's source. Its head
        // stands still for the script of tracked.rs.
        shared.link.duplex.send_control(&ClientMsg::TrackingOffer(o.face_source.offer())).ok();
    }

    // The headset's floor lies below the room's origin. The host moves its scene up by that much
    // and moves the render poses back, so the eye poses in the metadata stay what the probe sent.
    shared.link.duplex.send_control(&ClientMsg::Floor(PROBE_FLOOR)).ok();

    if let Some(desktop) = &shared.desktop {
        // A script in a game wishes the displays itself, later
        if !o.displays_in_game {
            let (width, fps) = shared.displays.wish_size();
            desktop.wish(&shared.link, true, (width, fps));
            println!("probe: asked the host for the desktop at up to {width} pixels and {fps} pictures a second");
        }
        if o.desktop || o.displays > 1 || o.displays_in_game {
            let (send, stop) = (Arc::clone(&shared), Arc::clone(&shared));
            DesktopProbe::pointer_script(
                DESKTOP_STREAM,
                move |datagram| drop(send.link.duplex.send_datagram(&datagram)),
                move || stop.stop.load(Ordering::Relaxed),
            );
        }
    }
    if o.displays_in_game {
        play_in_game(&shared, Duration::from_secs(5), Duration::from_secs(5));
    }
    if o.displays > 1 && !o.displays_in_game {
        // The last display that the probe added goes again three seconds before the end
        let (shared, at) = (Arc::clone(&shared), (o.seconds - 3.0).max(1.0));
        thread::Builder::new()
            .name("display-removal".into())
            .spawn(move || {
                thread::sleep(Duration::from_secs_f32(at));
                shared.displays.remove_last(&shared.link);
            })
            .ok();
    }
    let (units, unit_receiver) = mpsc::channel::<Received>();
    // The simulated display's refresh times: this origin plus whole periods
    let vsync_origin = now_ns();
    let period = (1e9 / fps as f64) as u64;

    // The read loops
    if shared.link.duplex.has_udp() {
        let (shared, units) = (Arc::clone(&shared), units.clone());
        thread::Builder::new().name("udp-read".into()).spawn(move || read_loop(&shared, &units, true)).unwrap();
    }
    {
        let (shared, units) = (Arc::clone(&shared), units.clone());
        thread::Builder::new()
            .name("tcp-read".into())
            .spawn(move || {
                read_loop(&shared, &units, false);
                shared.stop.store(true, Ordering::Relaxed);
            })
            .unwrap();
    }
    // The headset's clock: tracking, input, pings and the loss reports
    {
        let shared = Arc::clone(&shared);
        thread::Builder::new().name("tracking".into()).spawn(move || tracking_loop(&shared, period, vsync_origin)).unwrap();
    }
    if o.microphone {
        let shared = Arc::clone(&shared);
        thread::Builder::new().name("microphone".into()).spawn(move || microphone_loop(&shared)).unwrap();
    }
    // The decoder
    let results = Arc::new(Mutex::new(DecodeResults::default()));
    {
        let (shared, results) = (Arc::clone(&shared), Arc::clone(&results));
        let points = badge_points(foveation.as_ref());
        let check = BadgeCheck { game: o.game, any_picture: o.any_picture, expected_size };
        thread::Builder::new()
            .name("decode".into())
            .spawn(move || decode_loop(&shared, &unit_receiver, points, check, (vsync_origin, period), &results))
            .unwrap();
    }

    // Progress lines and the end
    let begin = Instant::now();
    let mut last_report = Duration::ZERO;
    while begin.elapsed().as_secs_f32() < o.seconds
        && !shared.stop.load(Ordering::Relaxed)
        && !o.stop_file.as_ref().is_some_and(|p| p.exists())
    {
        thread::sleep(Duration::from_millis(50));
        if begin.elapsed().saturating_sub(last_report) >= Duration::from_secs(2) {
            last_report = begin.elapsed();
            let r = results.lock().unwrap();
            println!(
                "probe: {:.1}s: {} frames received, {} decoded ({} good), {:.1} fps",
                last_report.as_secs_f32(),
                r.received,
                r.decoded,
                r.good,
                r.decoded as f32 / last_report.as_secs_f32()
            );
        }
    }
    let elapsed = begin.elapsed().as_secs_f32().min(o.seconds).max(0.1);
    shared.stop.store(true, Ordering::Relaxed);
    shared.link.duplex.send_control(&ClientMsg::Bye).ok();
    thread::sleep(Duration::from_millis(100));
    shared.link.duplex.close();

    let r = results.lock().unwrap();
    let expected = (elapsed * fps) as u64;
    println!(
        "probe: done: {} received, {} decoded ({} good, {} wrong) at {}x{}, expected about {expected}; {} haptic pulses ({} of them with no amplitude, the strongest {:.2})",
        r.received,
        r.decoded,
        r.good,
        r.bad,
        r.size.0,
        r.size.1,
        shared.counters.haptics.load(Ordering::Relaxed),
        shared.counters.haptics_zero.load(Ordering::Relaxed),
        f32::from_bits(shared.counters.haptics_max_bits.load(Ordering::Relaxed))
    );
    let audio_pkts = shared.counters.audio_packets.load(Ordering::Relaxed);
    if audio_pkts > 0 {
        println!(
            "probe: audio: {} datagrams, {} stereo frames, peak sample {}",
            audio_pkts,
            shared.counters.audio_frames.load(Ordering::Relaxed),
            shared.counters.audio_peak.load(Ordering::Relaxed)
        );
    }
    print_summary(&shared, &r, elapsed, expected);
    // The frames of the host's own scene, in runs: a game's stall must not show one (see `--game-stall` of scripts/e2e.sh)
    if !r.bad_at.is_empty() {
        let mut runs: Vec<(u128, u128, u32)> = Vec::new();
        for &at in &r.bad_at {
            match runs.last_mut() {
                Some(run) if at - run.1 < 250 => {
                    run.1 = at;
                    run.2 += 1;
                }
                _ => runs.push((at, at, 1)),
            }
        }
        let text: Vec<String> = runs.iter().map(|(from, to, n)| format!("{from}..{to} ms ({n})")).collect();
        println!("probe: frames with the wrong badges, at unix ms: {}", text.join(", "));
    }
    if o.tracking {
        let sent = |i: usize| shared.sent_tracking[i].load(Ordering::Relaxed);
        println!(
            "probe: tracking sent: {} hand, {} body, {} face ({} source) and {} eye datagrams",
            sent(0),
            sent(1),
            sent(2),
            shared.face_source.word(),
            sent(3)
        );
    }
    let desktop_ok = shared.desktop.as_ref().is_none_or(|d| d.summary() || o.displays_in_game) && shared.displays.summary();
    let window_probes: Vec<Arc<DesktopProbe>> = shared.window_probes.lock().unwrap().clone();
    let mut windows_ok = true;
    let mut window_decoded_any = false;
    for probe in &window_probes {
        let (_, pics) = probe.counts();
        if pics > 0 || o.hide_display.is_some() {
            let ok = probe.summary() && probe.wrong_size() == 0;
            window_decoded_any |= pics > 0;
            windows_ok &= ok;
        }
    }
    if o.hide_display.is_some() && !window_decoded_any {
        println!("probe: window crop FAIL: expected decoded crop frames after --hide-display");
        windows_ok = false;
    }
    let pause_ok = match (shared.pause, *shared.pause_result.lock().unwrap()) {
        (None, _) => true,
        (Some(_), None) => {
            println!("probe: pause test FAIL: the run ended before the focus came back and 1.5 s passed");
            false
        }
        (Some((at, length)), Some(p)) => {
            // The frames that were on their way arrive in the first 0.3 s. After that none may come.
            let ok = p.before > 10 && p.paused == 0 && p.resumed > 10;
            println!(
                "probe: pause test {}: the focus left at {at} s for {length} s. Frames in the 1.5 s before: {}. In the first 0.3 s of the pause: {}. In the rest of the pause: {}. In the 1.5 s after the return: {}",
                if ok { "PASS" } else { "FAIL" },
                p.before,
                p.settling,
                p.paused,
                p.resumed
            );
            ok
        }
    };
    i32::from(r.good * 2 < expected && shared.pause.is_none() || !desktop_ok || !windows_ok || !pause_ok)
}

#[derive(Default)]
struct DecodeResults {
    /// Frames that reached the decoder
    received: u64,
    decoded: u64,
    good: u64,
    bad: u64,
    /// The wall-clock time in milliseconds of each frame with the wrong badges, up to a cap
    bad_at: Vec<u128>,
    size: (usize, usize),
    /// What the model of the headset's queue did with the frames (see `compositor.rs`)
    queue: compositor::Counts,
    /// Complete units discarded before decoding, with one reason per unit.
    no_decoder: u64,
    waiting_for_key: u64,
    invalid_slices: u64,
    /// Frames whose eye poses equal the head pose that the probe sent plus the eye offset, frames
    /// whose poses differ, and frames whose sample the probe no longer knew
    poses_ok: u64,
    poses_bad: u64,
    poses_unknown: u64,
    /// Of the frames with right eye poses, those whose poses are the ones valid at the target
    /// display time: the host moved the sample's pose forward
    poses_at_target: u64,
    /// Frames whose slice rectangle covers the whole decoded image
    slices_ok: u64,
    /// Frames that came before the host's clock estimate was ready, so they have no target
    no_target: u64,
    latencies: Latencies,
}

struct BadgeCheck {
    game: bool,
    any_picture: bool,
    expected_size: (usize, usize),
}

/// Reads the host's packets until the connection ends. UDP and TCP each have a loop.
fn read_loop(shared: &Arc<Shared>, units: &mpsc::Sender<Received>, udp: bool) {
    let handler = |incoming: Incoming<'_, ClientSide>| match incoming {
        Incoming::Media(packet) => on_media(shared, packet, units),
        Incoming::Datagram(HostDatagram::Ping(p)) => {
            let now = now_ns();
            let pong = Pong { id: p.id, ping_sent: p.sent, received: now, sent: now_ns() };
            shared.link.duplex.send_datagram(&ClientDatagram::Pong(pong)).ok();
        }
        Incoming::Datagram(HostDatagram::Pong(p)) => {
            shared.clock.lock().unwrap().add(p.ping_sent, p.received, p.sent, now_ns());
        }
        Incoming::Datagram(HostDatagram::Haptics(pulse)) => {
            if shared.counters.haptics.fetch_add(1, Ordering::Relaxed) == 0 {
                println!("probe: first haptic pulse");
            }
            if pulse.amplitude <= 0.0 {
                shared.counters.haptics_zero.fetch_add(1, Ordering::Relaxed);
            } else {
                // Amplitudes above zero order like their bits
                shared.counters.haptics_max_bits.fetch_max(pulse.amplitude.to_bits(), Ordering::Relaxed);
            }
        }
        Incoming::Datagram(HostDatagram::Audio(audio)) => {
            shared.counters.audio_packets.fetch_add(1, Ordering::Relaxed);
            shared.counters.audio_frames.fetch_add((audio.pcm.len() / 4) as u64, Ordering::Relaxed);
            let peak = audio
                .pcm
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| i16::from_le_bytes(b).unsigned_abs() as u32)
                .max()
                .unwrap_or(0);
            shared.counters.audio_peak.fetch_max(peak, Ordering::Relaxed);
            if let Some(desktop) = &shared.desktop {
                desktop.on_audio(&audio, &shared.clock);
            }
        }
        Incoming::Datagram(HostDatagram::DisplayCursor { stream, cursor }) => match display_index(stream) {
            Some(0) => {
                if let Some(desktop) = &shared.desktop {
                    desktop.on_cursor(cursor);
                }
            }
            Some(_) => {
                if let Some(display) = shared.displays.extra(stream) {
                    display.on_cursor(cursor);
                }
            }
            None => {}
        },
        Incoming::Control(HostMsg::DecoderConfig { stream, config, codec }) => match display_index(stream) {
            Some(0) => {
                if let Some(desktop) = &shared.desktop {
                    desktop.on_message(&HostMsg::DecoderConfig { stream, config, codec });
                }
            }
            Some(_) => {
                if let Some(display) = shared.displays.extra(stream) {
                    display.on_message(&HostMsg::DecoderConfig { stream, config, codec });
                }
            }
            None if window_index(stream).is_some() => {
                shared.ensure_window_probe(stream).on_message(&HostMsg::DecoderConfig { stream, config, codec });
            }
            None => {
                let mut c = shared.config.lock().unwrap();
                *c = (c.0 + 1, config);
            }
        },
        Incoming::Control(HostMsg::Displays(list)) => on_display_list(shared, list),
        Incoming::Control(message @ HostMsg::DisplayStream { stream, .. }) => {
            if let Some(display) = shared.displays.extra(stream) {
                display.on_message(&message);
            } else if window_index(stream).is_some() {
                shared.ensure_window_probe(stream).on_message(&message);
            } else if stream == DESKTOP_STREAM {
                if let Some(desktop) = &shared.desktop {
                    desktop.on_message(&message);
                }
            }
        }
        Incoming::Control(HostMsg::WindowTarget(target)) => match target {
            Some(t) => println!(
                "probe: window target: id={} title={:?} size={}x{} at=({:.3},{:.3}) stream={}",
                t.window_id, t.title, t.size_px[0], t.size_px[1], t.at[0], t.at[1], t.stream
            ),
            None => println!("probe: window target: None"),
        },
        Incoming::Control(HostMsg::Windows(list)) => {
            let desc: Vec<String> = list
                .iter()
                .map(|w| {
                    shared.ensure_window_probe(w.crop_stream);
                    format!(
                        "id={} title={:?} crop_stream={} uv=[{:.3},{:.3},{:.3},{:.3}] px={}x{} pts={}x{}",
                        w.window_id, w.title, w.crop_stream, w.bounds_uv[0], w.bounds_uv[1], w.bounds_uv[2], w.bounds_uv[3], w.size_px[0], w.size_px[1], w.points[0], w.points[1]
                    )
                })
                .collect();
            println!("probe: lifted windows ({}): {}", list.len(), if desc.is_empty() { "none".into() } else { desc.join("; ") });
            *shared.lifted_windows.lock().unwrap() = list;
        }
        Incoming::Control(HostMsg::GameRuns(runs)) => {
            if shared.game_runs.swap(runs, Ordering::Relaxed) != runs {
                println!("probe: the host says that a game {}", if runs { "runs" } else { "does not run" });
            }
        }
        // One line per screen with its JSON, so a test reads the messages of a game in their order
        Incoming::Control(HostMsg::GameScreen(screen)) => {
            println!("probe: game screen {}", serde_json::to_string(&screen).unwrap_or_default());
        }
        Incoming::Control(HostMsg::Bye) => shared.stop.store(true, Ordering::Relaxed),
        Incoming::Control(HostMsg::OpenMenu) => println!("probe: the host asks to open the hand menu"),
        Incoming::Control(HostMsg::HeadsetRequest(req)) => println!("probe: headset request {req}"),
        Incoming::Control(HostMsg::Microphone(record)) => {
            if shared.recording.swap(record, Ordering::Relaxed) != record {
                println!("probe: the host asks {} the microphone", if record { "for" } else { "no more for" });
            }
        }
        Incoming::Control(HostMsg::TrackingWish(wish)) => {
            shared.wish.store(wish.0, Ordering::Relaxed);
            // The wall clock lets a test compare this line with the game's
            let unix_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
            println!(
                "probe: the host asks for {} at unix {unix_ms} ms",
                if wish.is_empty() { "no tracking".to_string() } else { wish.names().join(", ") }
            );
        }
        Incoming::Control(message) => {
            if let Some(desktop) = &shared.desktop {
                desktop.on_message(&message);
            }
        }
    };
    let reason = if udp { shared.link.duplex.read_udp(handler) } else { shared.link.duplex.read_tcp(handler) };
    if !shared.stop.load(Ordering::Relaxed) {
        println!("probe: the link ended: {reason}");
    }
}

/// The host's list of displays came: the probe's set reacts (see `displays.rs`).
fn on_display_list(shared: &Arc<Shared>, list: cranvr_proto::message::DisplayList) {
    let script = |stream: u8| {
        let (send, stop) = (Arc::clone(shared), Arc::clone(shared));
        DesktopProbe::pointer_script(stream, move |datagram| drop(send.link.duplex.send_datagram(&datagram)), move || stop.stop.load(Ordering::Relaxed));
    };
    shared.displays.on_list(list, &shared.link, &script);
}

/// The script of `--displays-in-game`: for `show_after` the probe wishes no display, then it shows
/// its displays for `shown_for`, then it hides them. The counts of units that arrive in each part
/// go to the output, for the e2e's verdict.
fn play_in_game(shared: &Arc<Shared>, show_after: Duration, shown_for: Duration) {
    let shared = Arc::clone(shared);
    thread::Builder::new()
        .name("displays-in-game".into())
        .spawn(move || {
            let sleep = |d: Duration| {
                let until = Instant::now() + d;
                while Instant::now() < until && !shared.stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(50));
                }
            };
            let first = shared.desktop.as_ref();
            sleep(show_after);
            let before = shared.displays.counts(first);
            println!("probe: in-game displays: nothing wished for {:.0} s: {} units arrived, {} pictures decoded", show_after.as_secs_f32(), before.0, before.1);
            shared.displays.set_wished(&shared.link, first, true);
            sleep(shown_for);
            let shown = shared.displays.counts(first);
            println!(
                "probe: in-game displays: shown for {:.0} s: {} units arrived, {} pictures decoded",
                shown_for.as_secs_f32(),
                shown.0 - before.0,
                shown.1 - before.1,
            );
            shared.displays.set_wished(&shared.link, first, false);
            // Units that were on their way when the wish ended may still arrive
            sleep(Duration::from_millis(1500));
            let settled = shared.displays.counts(first);
            sleep(Duration::from_secs(4));
            let after = shared.displays.counts(first);
            println!(
                "probe: in-game displays: after the wish ended: {} units arrived in the first 1.5 s, {} in the next 4 s",
                settled.0 - shown.0,
                after.0 - settled.0
            );
        })
        .ok();
}

fn on_media(shared: &Shared, packet: &[u8], units: &mpsc::Sender<Received>) {
    shared.counters.packets.fetch_add(1, Ordering::Relaxed);
    if shared.drop_percent > 0.0 && shared.rng.lock().unwrap().unit() * 100.0 < shared.drop_percent {
        shared.counters.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let mut receiver = shared.receiver.lock().unwrap();
    match receiver.push(packet, now_ns()) {
        Ok(Some(unit)) => {
            drop(receiver);
            units.send(unit).ok();
        }
        Ok(None) => {
            let lost = receiver.take_lost();
            drop(receiver);
            on_lost(shared, &lost);
        }
        Err(_) => {
            shared.counters.malformed.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Asks for a key frame of the stream that lost a unit.
fn on_lost(shared: &Shared, lost: &[cranvr_proto::media::LostUnit]) {
    if let Some(first) = lost.iter().find(|l| l.stream == 0) {
        shared.waiting_key.store(true, Ordering::Relaxed);
        shared.request_key_frame(first.frame);
    }
    for unit in lost.iter().filter(|l| l.stream != 0) {
        match display_index(unit.stream) {
            Some(0) => {
                if let Some(desktop) = &shared.desktop {
                    desktop.on_lost(&shared.link, unit.frame);
                }
            }
            Some(_) => {
                if let Some(display) = shared.displays.extra(unit.stream) {
                    display.on_lost(&shared.link, unit.frame);
                }
            }
            None if window_index(unit.stream).is_some() => {
                if let Some(win) = shared.window_probe(unit.stream) {
                    win.on_lost(&shared.link, unit.frame);
                }
            }
            None => {}
        }
    }
}

/// Sends the synthetic tracking at the refresh rate, then the slower reports.
fn tracking_loop(shared: &Shared, period_ns: u64, vsync_origin: u64) {
    let origin = Instant::now();
    let period = Duration::from_nanos(period_ns);
    let mut deadline = origin;
    let (mut last_report, mut last_ping, mut ping_id) = (origin, origin - PING_EVERY, 0u32);
    // The pause test: the counts of arrived frames at the points of the script
    let (mut paused, mut counts): (bool, Vec<(f32, u64)>) = (false, Vec::new());
    let mut before = (0.0f32, 0u64);
    let mut console = shared.console.clone();
    let mut keyboard = shared.keyboard.clone();
    keyboard.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut keyboard_next = 0usize;
    let mut probe_windows = shared.probe_windows.clone();
    probe_windows.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut probe_next = 0usize;
    let mut lift_window = shared.lift_window;
    let mut focus_window = shared.focus_window;
    let mut hide_display = shared.hide_display;
    let mut hide_window = shared.hide_window;
    let mut wished_crop_stream: Option<u8> = None;
    // The input that went out last, whose counts of edges the next input carries on
    let mut sent_input = Input::default();
    // The second of the last tap of --taps
    let mut tapped = 0u32;
    while !shared.stop.load(Ordering::Relaxed) {
        let t = origin.elapsed().as_secs_f32();
        if let Some((_, request)) = console.take_if(|(at, _)| t >= *at) {
            println!("probe: {t:.2} s: the console asks the host: {request}");
            shared.link.duplex.send_control(&ClientMsg::Console(request)).ok();
        }
        while let Some((at, action)) = keyboard.get(keyboard_next) {
            if t < *at {
                break;
            }
            match action {
                KeyboardAction::Text(text) => {
                    println!("probe: {t:.2} s: keyboard text ({} UTF-16 units)", text.encode_utf16().count());
                    shared.link.duplex.send_control(&ClientMsg::KeyText(text.clone())).ok();
                }
                KeyboardAction::Key { code, modifiers } => {
                    println!("probe: {t:.2} s: keyboard key {code:?} {modifiers:?}");
                    shared.link.duplex.send_control(&ClientMsg::Key { code: *code, modifiers: *modifiers }).ok();
                }
            }
            keyboard_next += 1;
        }
        while let Some((at, uv)) = probe_windows.get(probe_next) {
            if t < *at {
                break;
            }
            println!("probe: {t:.2} s: probing window at ({:.3}, {:.3}) on display 1", uv[0], uv[1]);
            shared.link.duplex.send_control(&ClientMsg::Window(WindowRequest::Probe { stream: DESKTOP_STREAM, at: *uv })).ok();
            probe_next += 1;
        }
        if let Some((_, uv)) = lift_window.take_if(|(at, _)| t >= *at) {
            println!("probe: {t:.2} s: lifting window at ({:.3}, {:.3}) on display 1", uv[0], uv[1]);
            shared.link.duplex.send_control(&ClientMsg::Window(WindowRequest::Lift { stream: DESKTOP_STREAM, at: uv })).ok();
        }
        if focus_window.take_if(|at| t >= *at).is_some() {
            if let Some(win) = shared.lifted_windows.lock().unwrap().first().cloned() {
                println!("probe: {t:.2} s: focusing lifted window {} ({:?})", win.window_id, win.title);
                shared.link.duplex.send_control(&ClientMsg::Window(WindowRequest::Focus { window_id: win.window_id })).ok();
            }
        }
        if hide_display.take_if(|at| t >= *at).is_some() {
            if let Some(desktop) = &shared.desktop {
                desktop.wish(&shared.link, false, (0, 0));
            }
            if let Some(win) = shared.lifted_windows.lock().unwrap().first().cloned() {
                let probe = shared.ensure_window_probe(win.crop_stream);
                let size = shared.displays.wish_size();
                probe.wish(&shared.link, true, size);
                wished_crop_stream = Some(win.crop_stream);
                println!("probe: {t:.2} s: hid display 1 and wished window crop stream {} at up to {} px and {} fps", win.crop_stream, size.0, size.1);
            } else {
                println!("probe: {t:.2} s: hid display 1 (no lifted window yet)");
            }
        }
        if hide_window.take_if(|at| t >= *at).is_some() {
            if let Some(stream) = wished_crop_stream.take() {
                if let Some(probe) = shared.window_probe(stream) {
                    probe.wish(&shared.link, false, (0, 0));
                    println!("probe: {t:.2} s: hid window crop stream {stream}");
                }
            }
        }
        if let Some((at, length)) = shared.pause {
            let seen = shared.units_seen.load(Ordering::Relaxed);
            let now_paused = t >= at && t < at + length;
            if t >= at - 1.5 && before.0 == 0.0 {
                before = (t, seen);
            }
            if now_paused != paused {
                paused = now_paused;
                let state = if paused { Focus::Visible } else { Focus::Focused };
                println!("probe: {:.2} s: the focus {} ({} frames arrived so far)", t, if paused { "leaves" } else { "returns" }, seen);
                shared.link.duplex.send_control(&ClientMsg::Focus(state)).ok();
                counts.push((t, seen));
            }
            // The points of the script after the pause began: 0.3 s in, and 1.5 s after the return
            if paused && counts.len() == 1 && t >= at + 0.3 {
                counts.push((t, seen));
            }
            if !paused && counts.len() == 3 && t >= at + length + 1.5 {
                let (settled, returned) = (counts[1].1, counts[2].1);
                *shared.pause_result.lock().unwrap() = Some(PauseResult {
                    before: counts[0].1 - before.1,
                    settling: counts[1].1 - counts[0].1,
                    paused: returned - settled,
                    resumed: seen - returned,
                });
                counts.push((t, seen));
            }
        }
        let sample_time = now_ns();
        // The simulated display shows the frame of this sample at its second refresh after the
        // sample. The head's pose is the one that is valid then, as a headset predicts it.
        let display_time = next_refresh(vsync_origin, period_ns, sample_time + 2 * period_ns);
        // A tracking script keeps the head still: the game's LOCAL space is then the room itself
        let head = if shared.still_head { head_at(shared.pose_origin, shared.pose_origin) } else { head_at(shared.pose_origin, display_time) };
        // The left hand stays where it is. The right hand swings 10 cm to each side of a point in
        // front of the head, with its velocity. Each hand has a grip pose and its own aim pose
        // (see hands.rs).
        let lift = shared.hands_lift;
        let left = hands::grip(0, [hands::LEFT_AT[0], hands::LEFT_AT[1] + lift, hands::LEFT_AT[2]], [0.0; 3]);
        let swing = (t * std::f32::consts::PI).sin();
        let right = hands::grip(
            1,
            [hands::RIGHT_AT[0] + hands::RIGHT_SWING * swing, hands::RIGHT_AT[1] + lift, hands::RIGHT_AT[2]],
            [hands::RIGHT_SWING * std::f32::consts::PI * (t * std::f32::consts::PI).cos(), 0.0, 0.0],
        );
        {
            let mut sent = shared.sent_poses.lock().unwrap();
            if sent.len() >= 512 {
                sent.pop_front();
            }
            sent.push_back((sample_time, head.pose));
        }
        // An app without the input focus sends no tracking and no input
        if !paused {
            let controllers = !shared.no_controllers;
            shared.link.duplex.send_datagram(&ClientDatagram::Tracking(Tracking {
                    sample_time,
                    display_time,
                    head,
                    left_grip: controllers.then_some(left),
                    right_grip: controllers.then_some(right),
                    left_aim: controllers.then(|| hands::aim_with(0, &left)),
                    right_aim: controllers.then(|| hands::aim_with(1, &right)),
                })).ok();
            send_tracked(shared, sample_time, display_time);
            // The input goes out with each sample, as the client's does. For half a second in every
            // 3 seconds the left grip squeezes, the right trigger goes to 0.75, A is down and the right
            // stick leans to 0.5, as a game test may ask. A game answers the squeeze with a haptic pulse.
            // A test that pulls a trigger once plays only the pulls: the cycle would press the other
            // trigger at times of its own
            let held = t % 3.0 > 2.5 && shared.left_trigger.is_none() && shared.right_trigger.is_none() && !shared.taps;
            let on = |v: f32| if held { v } else { 0.0 };
            let mut input = Input { sample_time, ..Default::default() };
            // With --hold-script the right hand points at a panel in every other window of the
            // script: a press that is the panel's (the trigger at 0.35 and B) while the app holds
            // the hand back, and for 0.1 s after the hold ends, as when the ray leaves the panel
            // with the trigger still down. The game must see none of it: it never sees 0.35 or B.
            let window = (t / 3.0) as u32;
            let in_window = shared.hold_script && window % 2 == 1 && t % 3.0 > 2.5;
            let in_tail = shared.hold_script && window.is_multiple_of(2) && window > 0 && t % 3.0 < 0.1;
            let panel_press = in_window || in_tail;
            // A headset with no controller reports every input at rest
            if controllers {
                // The left trigger's pull, once, for a game that waits for the first press of that hand
                let pulled = shared.left_trigger.is_some_and(|(at, length)| (at..at + length).contains(&t));
                let menu = shared.menu.is_some_and(|at| (at..at + 0.3).contains(&t));
                input.hands[0] = HandInput {
                    grip: on(1.0),
                    trigger: if pulled { 1.0 } else { 0.0 },
                    buttons: (buttons::GRIP_CLICK * u32::from(held)) | (buttons::TRIGGER_CLICK * u32::from(pulled)) | (buttons::MENU * u32::from(menu)),
                    touches: buttons::TRIGGER_CLICK * u32::from(pulled),
                    ..Default::default()
                };
                let right_pulled = shared.right_trigger.is_some_and(|(at, length)| (at..at + length).contains(&t));
                input.hands[1] = if panel_press {
                    HandInput {
                        trigger: 0.35,
                        buttons: buttons::SECONDARY | buttons::TRIGGER_CLICK,
                        touches: buttons::SECONDARY,
                        ..Default::default()
                    }
                } else {
                    HandInput {
                        trigger: if right_pulled { 1.0 } else { on(0.75) },
                        stick: [on(0.5), 0.0],
                        buttons: (buttons::PRIMARY * u32::from(held)) | (buttons::TRIGGER_CLICK * u32::from(held || right_pulled)),
                        touches: (buttons::PRIMARY * u32::from(held)) | (buttons::TRIGGER_CLICK * u32::from(right_pulled)),
                        ..Default::default()
                    }
                };
            }
            // The input goes with the hands that the app holds back
            let held_hands = if shared.hold_hands { [true, true] } else { [false, in_window] };
            // The client counts the changes of each button and touch from frame to frame, except for
            // a hand that the app holds back
            for ((hand, before), held) in input.hands.iter_mut().zip(&sent_input.hands).zip(held_hands) {
                if held {
                    hand.edges = before.edges;
                } else {
                    hand.count_edges(before);
                }
            }
            if shared.taps && t as u32 > tapped {
                tapped = t as u32;
                let squeeze = &mut input.hands[0].edges.buttons[buttons::GRIP_CLICK.trailing_zeros() as usize];
                *squeeze = squeeze.wrapping_add(2);
                println!("probe: {t:.2} s: the left grip squeezes and lets go between two inputs");
            }
            sent_input = input;
            shared.link.duplex.send_datagram(&ClientDatagram::InputHold(InputHold { input, held: held_hands })).ok();
        }
        if last_ping.elapsed() >= PING_EVERY {
            last_ping = Instant::now();
            shared.link.duplex.send_datagram(&ClientDatagram::Ping(Ping { id: ping_id, sent: now_ns() })).ok();
            ping_id += 1;
        }
        if last_report.elapsed() >= REPORT_EVERY {
            last_report = Instant::now();
            let (report, lost) = {
                let mut receiver = shared.receiver.lock().unwrap();
                receiver.expire(now_ns(), UNIT_TIMEOUT.as_nanos() as u64);
                (receiver.take_report(), receiver.take_lost())
            };
            if report != LossReport::default() {
                shared.link.duplex.send_datagram(&ClientDatagram::Loss(report)).ok();
                let mut totals = shared.totals.lock().unwrap();
                totals.packets_expected += report.packets_expected;
                totals.packets_received += report.packets_received;
                totals.units_complete += report.units_complete;
                totals.units_recovered += report.units_recovered;
                totals.units_lost += report.units_lost;
                totals.packets_recovered += report.packets_recovered;
            }
            on_lost(shared, &lost);
        }
        // Wait for the next refresh. `park_timeout` may wake early, so it checks the clock. A
        // thread that fell far behind starts again from now, not with a burst of samples.
        deadline += period;
        if deadline + period * 4 < Instant::now() {
            deadline = Instant::now();
        }
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            thread::park_timeout(deadline - now);
        }
    }
}

/// The script of tracked.rs for each feature that the host asked for. The host asks only after a game
/// uses the feature, so a run with no such game sends nothing.
fn send_tracked(shared: &Shared, sample_time: u64, display_time: u64) {
    if !shared.tracking {
        return;
    }
    let wish = Features(shared.wish.load(Ordering::Relaxed));
    let send = |index: usize, datagram: ClientDatagram| {
        if shared.link.duplex.send_datagram(&datagram).is_ok() {
            shared.sent_tracking[index].fetch_add(1, Ordering::Relaxed);
        }
    };
    if wish.contains(Features::HANDS) {
        send(0, ClientDatagram::Hands(tracked::hands(sample_time, display_time)));
    }
    if wish.contains(Features::FULL_BODY) {
        send(1, ClientDatagram::Body(tracked::body(sample_time, display_time, BodySet::Full)));
    } else if wish.contains(Features::BODY) {
        send(1, ClientDatagram::Body(tracked::body(sample_time, display_time, BodySet::Default)));
    }
    if wish.contains(Features::FACE) {
        send(2, ClientDatagram::Face(tracked::face(sample_time, display_time, shared.face_source)));
    }
    if wish.contains(Features::EYES) {
        send(3, ClientDatagram::Eyes(tracked::eyes(sample_time, display_time)));
    }
}

/// The first refresh at or after `t` on the grid `origin + k * period`.
fn next_refresh(origin: u64, period: u64, t: u64) -> u64 {
    if t <= origin {
        origin
    } else {
        origin + (t - origin).div_ceil(period) * period
    }
}

fn decode_loop(
    shared: &Shared,
    units: &mpsc::Receiver<Received>,
    points: Vec<(f32, f32)>,
    check: BadgeCheck,
    (vsync_origin, period): (u64, u64),
    results: &Mutex<DecodeResults>,
) {
    let (decoded_sender, decoded_receiver) = mpsc::channel::<DecodedFrame>();
    let mut decoder: Option<Decoder> = None;
    let mut hevc_out = shared.save_hevc.as_ref().and_then(|path| {
        match std::fs::File::create(path) {
            Ok(f) => Some(std::io::BufWriter::new(f)),
            Err(e) => {
                eprintln!("probe: failed to create {}: {e}", path.display());
                None
            }
        }
    });
    let mut config_seen = 0;
    let mut last_frame: Option<u32> = None;
    // The headset frame loop starts two periods before the display, as the probe's tracking samples
    // say with their display times
    let mut compositor = compositor::Compositor::new(vsync_origin, period, 2 * period, now_ns());
    let ms = |ns: u64| ns as f64 / 1e6;
    for unit in units {
        // Each display's stream has its own decoder
        if unit.meta.stream != 0 {
            match display_index(unit.meta.stream) {
                Some(0) => {
                    if let Some(desktop) = &shared.desktop {
                        desktop.on_unit(&unit, &shared.link, &shared.clock);
                    }
                }
                Some(_) => {
                    if let Some(display) = shared.displays.extra(unit.meta.stream) {
                        display.on_unit(&unit, &shared.link, &shared.clock);
                    }
                }
                None if window_index(unit.meta.stream).is_some() => {
                    if let Some(win) = shared.window_probe(unit.meta.stream) {
                        win.on_unit(&unit, &shared.link, &shared.clock);
                    }
                }
                None => {}
            }
            continue;
        }
        shared.units_seen.fetch_add(1, Ordering::Relaxed);
        let mut r = results.lock().unwrap();
        // A new decoder config, or the first one
        let (generation, config) = shared.config.lock().unwrap().clone();
        if generation != config_seen {
            config_seen = generation;
            decoder = None;
            if let Some(out) = hevc_out.as_mut() {
                let _ = std::io::Write::write_all(out, &config);
            }
            match Decoder::new(&config, points.clone(), decoded_sender.clone()) {
                Ok(d) => {
                    println!("probe: decoder ready ({} bytes of parameter sets)", config.len());
                    decoder = Some(d);
                    shared.waiting_key.store(true, Ordering::Relaxed);
                }
                Err(e) => eprintln!("probe: decoder: {e}"),
            }
        }
        let Some(d) = decoder.as_mut() else {
            r.no_decoder += 1;
            continue;
        };
        // The host numbers its frames one by one. A gap means that a unit never came, so the next
        // frame refers to a picture that the decoder does not have.
        let in_order = last_frame.is_none_or(|last| unit.meta.frame == last.wrapping_add(1));
        last_frame = Some(unit.meta.frame);
        if unit.meta.key {
            shared.waiting_key.store(false, Ordering::Relaxed);
        } else if !in_order {
            shared.waiting_key.store(true, Ordering::Relaxed);
        }
        if !unit.meta.key && shared.waiting_key.load(Ordering::Relaxed) {
            // A frame that refers to one the decoder never saw: ask for a key frame
            r.waiting_for_key += 1;
            shared.request_key_frame(unit.meta.frame);
            continue;
        }
        if unit.meta.slices.len() != 1 {
            r.invalid_slices += 1;
            continue;
        }
        r.received += 1;
        if let Some(out) = hevc_out.as_mut() {
            let _ = std::io::Write::write_all(out, unit.payload());
        }
        if let Err(e) = d.decode(unit.meta.tracking_sample, unit.payload()) {
            eprintln!("probe: decode: {e}");
            continue;
        }
        let decode_end = now_ns();
        let Ok(frame) = decoded_receiver.try_recv() else { continue };
        compositor.submit(compositor::Frame {
            number: unit.meta.frame,
            sample: unit.meta.tracking_sample,
            received: unit.completed,
            decode_end,
            target: unit.meta.target_display,
        });
        run_compositor(shared, &mut compositor, decode_end, period, &mut r);

        let l = &mut r.latencies;
        l.pose_to_decode.push(ms(decode_end.saturating_sub(unit.meta.tracking_sample)));
        l.decode.push(ms(decode_end.saturating_sub(unit.completed)));
        if let Some(sent) = shared.clock.lock().unwrap().to_local(unit.meta.sent) {
            l.pose_to_send.push(ms(sent.saturating_sub(unit.meta.tracking_sample)));
            l.network.push(ms(unit.completed.saturating_sub(sent)));
        }

        // What the host put in the metadata
        let sent = shared.sent_poses.lock().unwrap().iter().rev().find(|(t, _)| (*t..*t + 3).contains(&unit.meta.tracking_sample)).map(|(_, p)| *p);
        match sent {
            Some(head) => {
                let eyes = |head: &Pose| [eye_pose(head, -EYE_X), eye_pose(head, EYE_X)];
                let matches = |expected: [Pose; 2], tolerance: f32| unit.meta.eye_poses.iter().zip(&expected).all(|(a, b)| same_pose(a, b, tolerance));
                // The host renders for the pose that is valid at its target display time when it
                // locks its frames to the display. Otherwise it renders for the sample's pose. The
                // head turns at a constant rate, so both are exact up to rounding.
                let expected = eyes(&head);
                if unit.meta.target_display != 0 && matches(eyes(&head_at(shared.pose_origin, unit.meta.target_display).pose), 2e-3) {
                    r.poses_ok += 1;
                    r.poses_at_target += 1;
                } else if matches(expected, 1e-4) {
                    r.poses_ok += 1;
                } else {
                    r.poses_bad += 1;
                    if r.poses_bad <= 3 {
                        eprintln!("probe: eye poses {:?} differ from {:?}", unit.meta.eye_poses, expected);
                    }
                }
            }
            None => r.poses_unknown += 1,
        }
        if unit.meta.slices.len() == 1 && (unit.meta.slices[0].x, unit.meta.slices[0].y) == (0, 0) && (unit.meta.slices[0].w as usize, unit.meta.slices[0].h as usize) == (frame.width, frame.height) {
            r.slices_ok += 1;
        }
        if unit.meta.target_display == 0 {
            r.no_target += 1;
        }

        r.decoded += 1;
        r.size = (frame.width, frame.height);
        let (left, right) = (frame.samples[0], frame.samples[1]);
        let size_ok = r.size == check.expected_size;
        if !size_ok && r.bad == 0 {
            eprintln!("probe: frame is {}x{}, the client expects {}x{}", r.size.0, r.size.1, check.expected_size.0, check.expected_size.1);
        }
        let (red, blue) = if check.game { (right, left) } else { (left, right) };
        let badges_ok = red.cr > 180 && red.cb < 128 && blue.cb > 180 && blue.cr < 128;
        if size_ok && (check.any_picture || badges_ok) {
            r.good += 1;
        } else {
            r.bad += 1;
            if r.bad_at.len() < 100_000 {
                r.bad_at.push(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis()));
            }
            if r.bad <= 3 {
                eprintln!("probe: wrong badge colors: left {left:?} right {right:?}");
            }
        }
    }
    // The frames that the headset frames after the last decode would have shown
    run_compositor(shared, &mut compositor, now_ns() + 4 * period, period, &mut results.lock().unwrap());
}

/// Runs the model of the headset up to `now`: sends the report of each frame that entered its
/// queue and notes the frames that it shows.
fn run_compositor(shared: &Shared, compositor: &mut compositor::Compositor, now: u64, period: u64, r: &mut DecodeResults) {
    let out = compositor.advance(now);
    for intake in out.intakes {
        let f = intake.frame;
        let timing = FrameTiming {
            stream: 0,
            frame: f.number,
            tracking_sample: f.sample,
            received: f.received,
            decode_end: f.decode_end,
            picked: intake.picked,
            display_time: intake.display_time,
            next_display_time: intake.display_time + period,
        };
        shared.link.duplex.send_datagram(&ClientDatagram::FrameTiming(timing)).ok();
    }
    let ms = |ns: i128| ns as f64 / 1e6;
    for (frame, display) in out.shown {
        r.latencies.pose_to_display.push(ms(i128::from(display) - i128::from(frame.sample)));
        if frame.target != 0 {
            r.latencies.target_gap.push(ms(i128::from(display) - i128::from(frame.target)));
        }
    }
    r.queue = compositor.counts;
}

/// The pose of an eye that sits `x` meters to the side of a head, in the head's own frame.
fn eye_pose(head: &Pose, x: f32) -> Pose {
    let [qx, qy, qz, qw] = head.orientation;
    // Rotates the vector (x, 0, 0) by the quaternion: v + 2w(q x v) + 2 q x (q x v)
    let v = [x, 0.0, 0.0];
    let cross = |a: [f32; 3], b: [f32; 3]| [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
    let q = [qx, qy, qz];
    let t = cross(q, v).map(|c| 2.0 * c);
    let u = cross(q, t);
    let rotated = [v[0] + qw * t[0] + u[0], v[1] + qw * t[1] + u[1], v[2] + qw * t[2] + u[2]];
    Pose { orientation: head.orientation, position: [head.position[0] + rotated[0], head.position[1] + rotated[1], head.position[2] + rotated[2]] }
}

fn same_pose(a: &Pose, b: &Pose, tolerance: f32) -> bool {
    let pos_ok = a.position.iter().zip(&b.position).all(|(x, y)| (x - y).abs() < tolerance);
    let same_sign = a.orientation.iter().zip(&b.orientation).all(|(x, y)| (x - y).abs() < tolerance);
    let opp_sign = a.orientation.iter().zip(&b.orientation).all(|(x, y)| (x + y).abs() < tolerance);
    pos_ok && (same_sign || opp_sign)
}

/// The probe's head at `time` on the client's clock: it turns about the vertical axis at 20 degrees
/// a second, from no turn at `origin`.
fn head_at(origin: u64, time: u64) -> Motion {
    let turn_rate = 20f32.to_radians();
    let seconds = (time as i128 - origin as i128) as f32 / 1e9;
    let (sin, cos) = (turn_rate * seconds / 2.0).sin_cos();
    Motion {
        pose: Pose { orientation: [0.0, sin, 0.0, cos], position: [0.0, 1.6, 0.0] },
        linear_velocity: [0.0; 3],
        angular_velocity: [0.0, turn_rate, 0.0],
    }
}

/// The mean, the median, the 95th percentile and the largest value.
fn describe(values: &[f64]) -> String {
    if values.is_empty() {
        return "no data".into();
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize];
    let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
    format!("mean {mean:.2}, median {:.2}, p95 {:.2}, max {:.2}", at(0.5), at(0.95), sorted[sorted.len() - 1])
}

fn print_summary(shared: &Shared, r: &DecodeResults, seconds: f32, expected: u64) {
    let c = &shared.counters;
    let totals = *shared.totals.lock().unwrap();
    let lost = totals.packets_expected.saturating_sub(totals.packets_received);
    let q = &r.queue;
    println!(
        "probe: native: {:.1} frames per second decoded, {} skipped before the decoder (of about {expected} expected)",
        r.decoded as f32 / seconds,
        r.no_decoder + r.waiting_for_key + r.invalid_slices
    );
    println!(
        "probe: skipped before decoding: no_decoder={} waiting_for_key={} invalid_slices={}",
        r.no_decoder, r.waiting_for_key, r.invalid_slices
    );
    println!(
        "probe: native: the headset's queue of 3 frames showed {:.1} frames a second, skipped {:.1} and repeated {:.1} (headset frames that showed the last picture again); {:.1}% of {} frames came after the headset frame of their own display point",
        q.shown as f32 / seconds,
        q.skipped as f32 / seconds,
        q.repeated as f32 / seconds,
        100.0 * q.late as f64 / q.intakes.max(1) as f64,
        q.intakes
    );
    println!(
        "probe: native: packets {} seen, {} dropped by the test, {} malformed; units {} complete, {} lost; {} units needed parity, {} data packets restored; {} lost on the wire of {} expected ({:.2}%); {} key frame requests",
        c.packets.load(Ordering::Relaxed),
        c.dropped.load(Ordering::Relaxed),
        c.malformed.load(Ordering::Relaxed),
        totals.units_complete,
        totals.units_lost,
        totals.units_recovered,
        totals.packets_recovered,
        lost,
        totals.packets_expected,
        100.0 * lost as f64 / totals.packets_expected.max(1) as f64,
        c.key_requests.load(Ordering::Relaxed),
    );
    if let Some(e) = shared.clock.lock().unwrap().estimate() {
        println!("probe: native: clock offset to the host {:.3} ms, round trip {:.3} ms", e.offset_ns as f64 / 1e6, e.rtt_ns as f64 / 1e6);
    }
    let l = &r.latencies;
    println!(
        "probe: native: frame metadata: eye poses right in {} frames ({} of them for the target display time), wrong in {}, sample unknown in {}; slice rectangle right in {}; no target display in {}",
        r.poses_ok, r.poses_at_target, r.poses_bad, r.poses_unknown, r.slices_ok, r.no_target
    );
    let near = l.target_gap.iter().filter(|g| g.abs() < 1.0).count();
    println!(
        "probe: native: display time of the headset model minus the host's target display time (ms): {}; {:.0}% within 1 ms",
        describe(&l.target_gap),
        100.0 * near as f64 / l.target_gap.len().max(1) as f64
    );
    println!("probe: frame arrival: pose to display (ms): {}", describe(&l.pose_to_display));
    println!("probe: frame arrival: pose to decode end (ms): {}", describe(&l.pose_to_decode));
    println!("probe: frame arrival: pose to send start (ms): {}", describe(&l.pose_to_send));
    println!("probe: frame arrival: network, send start to last packet (ms): {}", describe(&l.network));
    println!("probe: frame arrival: decode (ms): {}", describe(&l.decode));
}

/// The time on `mach_continuous_time` in ns, the clock of Wine's performance counter
fn continuous_ns() -> u64 {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    extern "C" {
        fn mach_continuous_time() -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }
    let mut info = Timebase { numer: 0, denom: 0 };
    // SAFETY: `info` is a place for the timebase, and the clock is a plain read
    let ticks = unsafe {
        mach_timebase_info(&mut info);
        mach_continuous_time()
    };
    (u128::from(ticks) * u128::from(info.numer) / u128::from(info.denom.max(1))) as u64
}

/// Sends the microphone while the host asks: 10 ms a datagram in real time, silence with a click of
/// 2 ms every 500 ms. Each click prints its time, so a test compares it with the time at which a
/// program under Wine heard it.
fn microphone_loop(shared: &Shared) {
    use cranvr_proto::message::{Microphone, MICROPHONE_FRAMES};
    const CLICK_EVERY: u64 = 24_000;
    const CLICK_FRAMES: u64 = 96;
    let (mut sequence, mut frame, mut start) = (0u32, 0u64, None::<Instant>);
    while !shared.stop.load(Ordering::Relaxed) {
        if !shared.recording.load(Ordering::Relaxed) {
            start = None;
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        let begun = *start.get_or_insert_with(|| {
            frame = 0;
            Instant::now()
        });
        let due = (begun.elapsed().as_secs_f64() * 48_000.0) as u64;
        while frame + MICROPHONE_FRAMES as u64 <= due {
            let mut pcm = Vec::with_capacity(MICROPHONE_FRAMES * 2);
            for k in frame..frame + MICROPHONE_FRAMES as u64 {
                let value: i16 = if k % CLICK_EVERY < CLICK_FRAMES { if (k / 4) % 2 == 0 { 20_000 } else { -20_000 } } else { 0 };
                pcm.extend_from_slice(&value.to_le_bytes());
                if k % CLICK_EVERY == 0 {
                    println!("probe: microphone click at {} ns", continuous_ns());
                }
            }
            shared.link.duplex.send_datagram(&ClientDatagram::Microphone(Microphone { sequence, captured: now_ns(), pcm })).ok();
            sequence = sequence.wrapping_add(1);
            frame += MICROPHONE_FRAMES as u64;
        }
        thread::sleep(Duration::from_millis(2));
    }
}
