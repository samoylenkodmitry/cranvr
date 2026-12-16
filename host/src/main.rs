//! cranvr-host: streams to a headset through cranvr's own protocol (see headset.rs). It shows a
//! game when the BasaltVR OpenXR runtime inside Wine connects (see runtime_link.rs). Without a
//! game it shows a head-tracked test scene.

mod benchmark;
mod bitrate;
mod client_capture;
mod crop;
mod cutout;
mod desktop;
mod desktop_layer;
mod display_modes;
mod eac;
mod eye_check;
mod game_audio;
mod game_eye;
mod game_pace;
mod game_pose;
mod game_screen;
mod gpu_health;
mod hand_controller;
mod hand_interaction;
mod hand_mask;
mod headset;
mod keyboard;
mod logger;
mod ltr;
mod mac_capture;
mod missed_edges;
mod mp4_writer;
mod network;
mod pacer;
mod pairing;
mod pose;
mod pose_gaps;
mod private_file;
mod recording_align;
mod recording_mux;
mod recording_sound;
mod render;
mod runtime_link;
mod screen_capture;
mod send_queue;
mod session;
mod status;
mod test_bitrate;
mod test_input;
mod test_sound;
mod tracking;
mod usb_speed;
mod virtual_display;
mod wav;
mod window_list;

use cranvr_common::{
    audio::AudioOutput,
    codec::StreamCodec,
    foveation::{Foveation, FoveationLevel},
    game_sizes,
    inputs::{RIGHT_THUMBSTICK_CLICK_ID, RIGHT_THUMBSTICK_Y_ID, RIGHT_TRIGGER_VALUE_ID},
};
use cranvr_proto::{message::HostWishes, wire::Codec};
use cranvr_vt::{EncodeOptions, EncodedFrame, Encoder, EncoderConfig, PixelBuffer};
use headset::{Device, Event, FrameSlice, Headset, OutFrame, WireSlice};
use log::{error, info, warn};
use pose::Pose;
use render::{ComposeParams, Params, RenderError, Renderer};
use runtime_link::{GameEvent, GameFrame, GameSkybox, RuntimeLink, Swapchains};
use send_queue::{Push, SendQueue};
use serde_json::json;
use session::{Negotiated, Options};
use std::{
    collections::VecDeque,
    env,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

/// What the event loop learns and the frame loop uses.
struct Shared {
    stream: Mutex<Option<Negotiated>>,
    /// Newest tracking sample time from the headset, in ns; 0 = none yet
    latest_sample_ns: AtomicU64,
    views: Mutex<Views>,
    force_idr: AtomicBool,
    force_ltr_refresh: AtomicBool,
    /// The app on the headset has no input focus (`Event::Focus`): the frame loop sends no pictures
    paused: AtomicBool,
    inputs: Mutex<Inputs>,
    /// What the frame loop and the headset's desktop panel share (desktop_layer.rs)
    layer: Arc<desktop_layer::LayerState>,
}

/// Controller inputs the desktop uses.
#[derive(Clone, Copy, Default)]
struct Inputs {
    right_trigger: f32,
    right_stick_y: f32,
    /// Set by a click of the right thumbstick: put the screen in front of the user again
    recenter: bool,
}

/// The Mac desktop in VR, shown when no game runs.
#[derive(Clone, Copy)]
struct DesktopOptions {
    enabled: bool,
    /// How much lower than the controller's handle the pointing ray goes, in degrees
    pointer_pitch: f32,
    /// Capture width in pixels
    max_width: usize,
    /// Captures per second. Each capture costs GPU time in the window server (about 3 ms on a 6K
    /// display), so 30 leaves more room for the stream than 60.
    fps: i32,
    /// A virtual display of this size in points, for the headset alone (see virtual_display.rs)
    virtual_size: Option<(u32, u32)>,
    /// The screen goes where the headset looks, tilt included: for tests with a headset that
    /// lies still
    screen_in_view: bool,
    /// The headset shows the desktop as a panel of its own (headset/native/desktop.rs)
    layer: bool,
    /// The virtual display becomes the main display while a headset is connected
    vr_main: bool,
    /// The display to capture; None for the main display
    display_id: Option<u32>,
}

#[derive(Clone, Copy)]
struct Views {
    fov: [[f32; 4]; 2],
    eye_q: [[f32; 4]; 2],
    eye_p: [[f32; 4]; 2],
}

impl Default for Views {
    fn default() -> Self {
        Self {
            fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
            eye_q: [[0.0, 0.0, 0.0, 1.0]; 2],
            eye_p: [[-0.032, 0.0, 0.0, 0.0], [0.032, 0.0, 0.0, 0.0]],
        }
    }
}

fn usage() -> ! {
    eprintln!(
        "usage: cranvr-host [--native-port PORT] [--fps 72|80|90|120, default 120] [--eye-width PIXELS] [--mbps N] [--trust-all] [--approve-loopback] [--no-cable] [--discovery-port N] [--loopback] [--no-display-lock] [--tcp] [--foveation off|low|medium|high] [--game-scale F] [--no-auto-game-scale] [--strict-rate-control] [--ten-bit] [--audio-output headset_only|both|mac_only|muted] [--no-microphone] [--no-hand-controllers] [--desktop] [--desktop-fps N] [--virtual-display WxH] [--vr-main-display] [--pointer-pitch DEG] [--screen-in-view] [--no-desktop-layer] [--config-dir DIR] [--status]\n\
         \n  --native-port N   the TCP port to listen on (default 9950)\
         \n  --trust-all       accept any client on the network without a pairing (for tests)\
         \n  --approve-loopback  ask for approval for unknown clients on 127.0.0.1 too (for pairing tests)\
         \n  A headset that the host does not know waits for the user: the cranvr app on this Mac\
         \n                    shows Allow and Deny. With --status you may type `allow KEY`, `deny KEY`\
         \n                    or `forget KEY` into the host's input (the status line gives the key). The\
         \n                    host remembers an allowed headset in paired-headsets.txt. It has a key of its\
         \n                    own in host-identity.txt: keep it, or the paired headsets refuse the host.\
         \n  --no-cable        take no link over a USB cable: a headset on the cable connects over\
         \n                    Wi-Fi (the app's Connection choice Wi-Fi). With --status the host\
         \n                    takes `cable on` and `cable off` on its input.\
         \n  --discovery-port N  the UDP port that answers the headsets' search for this Mac\
         \n                    (default 9950; 0 turns it off)\
         \n  --loopback        listen on 127.0.0.1 alone, with no USB network listener and no\
         \n                    discovery: a test host that `adb reverse` reaches, which never asks\
         \n                    macOS for Local Network access\
         \n  --no-display-lock render at the arrival of each pose, not at a time that follows the\
         \n                    headset's display (for comparison)\
         \n  --tcp             send the media over TCP to every headset instead of UDP\
         \n  --foveation LEVEL how strongly each eye is foveated: off, low, medium (the default) or\
         \n                    high. A stronger level keeps a smaller center at full density and\
         \n                    squeezes the edges more. Off encodes every pixel at full density,\
         \n                    with a smaller eye.\
         \n  --game-scale F    a game renders each eye at this share of the stream's eye size\
         \n                    (0.3 to 1, default 0.7; foveated encoding sends about a third of\
         \n                    the pixels anyway)\
         \n  --no-auto-game-scale  do not auto-lower a game's per-game render size after slow runs\
         \n  --strict-rate-control  VideoToolbox's low-latency rate control: even frame sizes, one\
         \n                    frame at a time; slower per frame on an M5 (6.1 ms against 3.6 to 5.0)\
         \n  --ten-bit         encode eye frames in 10-bit HEVC (Main10) instead of 8-bit (Main)\
         \n  --codec MODE      eye stream codec: auto, hevc, or eac (default auto)\
         \n  --audio-output MODE  where Mac and game sound plays while a headset is active:\
         \n                    headset_only, both (default), mac_only, or muted\
         \n  --no-microphone   keep no ring of the headset's microphone for games (microphone.pcm in the\
         \n                    config dir), so the headset never records\
         \n  --no-hand-controllers  a game without hand tracking gets no controllers made of the headset's\
         \n                    tracked hands. By default a tracked hand is the controller of its hand,\
         \n                    while the headset tracks no controller: a pinch is the trigger.\
         \n  --keep-display-modes  keep the Mac's displays in their modes while a game runs (by\
         \n                    default a scaled display gets its panel's own pixels: less GPU time)\
         \n  --desktop         show the Mac's main display as a panel in the headset while no game\
         \n                    runs; the right controller moves the mouse, the trigger clicks, the\
         \n                    thumbstick scrolls\
         \n  --desktop-fps N   desktop captures per second (default 30; 60 costs more GPU time)\
         \n  --virtual-display WxH  with --desktop: a display of W x H points (HiDPI) for the headset\
         \n                    alone, such as 1920x1080; the desktop panel shows it\
         \n  --vr-main-display with --virtual-display: it is the main display while a headset is\
         \n                    connected, so the menu bar, the Dock and new windows open in VR\
         \n  --pointer-pitch DEG  tilt of the pointing ray below the controller handle (default -40)\
         \n  --screen-in-view  put the eye stream's screen where the headset looks, tilt included: for\
         \n                    tests with a headset that lies on a desk\
         \n  --no-desktop-layer do not show the desktop as a panel in the headset\
         \n\nEnvironment: CRANVR_POINTER_DRY_RUN=1 logs the mouse events that a controller would make\
         \nand posts none (for tests with a controller on a desk).\
         \n  --status          print status lines (@cranvr JSON) on stdout, for the cranvr app. The\
         \n                    line `menu open` on the input opens the headset's hand menu.\
         \n\nGames: the host writes runtime-control.txt into the config dir. Start the game under Wine\
         \nwith BASALT_CONTROL set to that file's Windows path (scripts/run-game.sh does this)."
    );
    std::process::exit(2)
}

/// The host's options before the command line changes any.
fn default_options() -> Options {
    Options {
        native_port: 9950,
        fps: 120.0,
        eye_width: 0,
        eye_width_unfoveated: 0,
        eye_width_given: false,
        mbps: 100,
        trust_all: false,
        approve_loopback: false,
        loopback: false,
        cable: true,
        discovery_port: Some(cranvr_proto::discovery::DEFAULT_PORT),
        display_lock: true,
        tcp: false,
        foveation: FoveationLevel::default(),
        game_scale: 0.7,
        auto_game_scale: true,
        strict_rate: false,
        ten_bit: false,
        codec: StreamCodec::Auto,
        audio_output: AudioOutput::default(),
        microphone: true,
        unscale_displays: true,
        hand_controllers: true,
        slices: 2,
    }
}

/// Picks the eye widths that the command line left open. A width that the user gave counts for
/// every client. Otherwise a client that takes no foveation gets the size of the unfoveated table.
fn settle_eye_widths(options: &mut Options) {
    options.eye_width_given = options.eye_width != 0;
    options.eye_width_unfoveated = if options.eye_width == 0 { default_eye_width(false, options.fps as u32) } else { 0 };
    if options.eye_width == 0 {
        options.eye_width = default_eye_width(options.foveation != FoveationLevel::Off, options.fps as u32);
    }
}

fn parse_args() -> (Options, DesktopOptions, PathBuf) {
    let mut options = default_options();
    let mut desktop = DesktopOptions {
        enabled: false,
        pointer_pitch: -40.0,
        screen_in_view: false,
        layer: true,
        max_width: 2560,
        fps: 30,
        virtual_size: None,
        vr_main: false,
        display_id: None,
    };
    let mut config_dir = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("Library/Application Support/cranvr");
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage());
        match arg.as_str() {
            "--native-port" => options.native_port = value().parse().unwrap_or_else(|_| usage()),
            "--fps" => options.fps = value().parse().unwrap_or_else(|_| usage()),
            "--eye-width" => options.eye_width = value().parse().unwrap_or_else(|_| usage()),
            "--mbps" => options.mbps = value().parse().unwrap_or_else(|_| usage()),
            "--trust-all" => options.trust_all = true,
            "--approve-loopback" => options.approve_loopback = true,
            "--loopback" => options.loopback = true,
            "--no-cable" => options.cable = false,
            "--discovery-port" => {
                // 0 turns discovery off
                options.discovery_port = Some(value().parse().unwrap_or_else(|_| usage())).filter(|port| *port != 0)
            }
            "--no-display-lock" => options.display_lock = false,
            "--tcp" => options.tcp = true,
            "--foveation" => {
                options.foveation = FoveationLevel::parse(&value()).unwrap_or_else(|| usage())
            }
            "--game-scale" => {
                options.game_scale = value()
                    .parse::<f32>()
                    .ok()
                    .filter(|s| (game_sizes::MIN_SHARE..=game_sizes::MAX_GAME_SCALE).contains(s))
                    .unwrap_or_else(|| usage())
            }
            "--no-auto-game-scale" => options.auto_game_scale = false,
            "--strict-rate-control" => options.strict_rate = true,
            "--ten-bit" => options.ten_bit = true,
            "--codec" => {
                options.codec = StreamCodec::parse(&value()).unwrap_or_else(|| usage());
            }
            "--slices" => {
                options.slices = value()
                    .parse::<u8>()
                    .ok()
                    .filter(|s| (1..=2).contains(s))
                    .unwrap_or_else(|| usage())
            }
            "--audio-output" => {
                options.audio_output = AudioOutput::parse(&value()).unwrap_or_else(|| usage());
            }
            "--no-microphone" => options.microphone = false,
            "--keep-display-modes" => options.unscale_displays = false,
            "--no-hand-controllers" => options.hand_controllers = false,
            "--desktop" => desktop.enabled = true,
            "--pointer-pitch" => {
                desktop.pointer_pitch = value().parse().unwrap_or_else(|_| usage())
            }
            "--screen-in-view" => desktop.screen_in_view = true,
            "--no-desktop-layer" => desktop.layer = false,
            "--desktop-fps" => desktop.fps = value().parse().unwrap_or_else(|_| usage()),
            "--virtual-display" => {
                desktop.virtual_size = Some(parse_size(&value()).unwrap_or_else(|| usage()))
            }
            "--vr-main-display" => desktop.vr_main = true,
            "--config-dir" => config_dir = PathBuf::from(value()),
            "--status" => status::enable(),
            _ => usage(),
        }
    }
    settle_eye_widths(&mut options);
    (options, desktop, config_dir)
}

/// The eye width that the host picks when the user gives none.
fn default_eye_width(foveation: bool, fps: u32) -> u32 {
    // Keep unfoveated streams at full Quest 3 recommended width (1680 px) while staying below the
    // 4096 px hardware stereo width ceiling that caused Quest 3 green-block artifacts at 4128 px.
    match (foveation, fps) {
        (true, _) => 2064,
        (false, 0..=72) => 1728,
        (false, _) => 1680,
    }
}

#[derive(Clone, Copy)]
struct AudioState {
    output: AudioOutput,
    connected: bool,
    paused: bool,
    device_gen: u64,
}

impl AudioState {
    fn tap_active(self) -> bool {
        self.connected && !self.paused && self.output.needs_tap()
    }
}

/// Coordinates the background Core Audio process tap with headset connection, focus, and live
/// audio-routing changes so Mac speakers never mute while no headset is active.
#[derive(Clone)]
struct AudioRoute {
    inner: Arc<(Mutex<AudioState>, Condvar)>,
}

impl AudioRoute {
    fn new(output: AudioOutput) -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(AudioState {
                    output,
                    connected: false,
                    paused: false,
                    device_gen: 0,
                }),
                Condvar::new(),
            )),
        }
    }

    fn set_output(&self, output: AudioOutput) {
        let mut state = self.inner.0.lock().unwrap();
        if state.output != output {
            state.output = output;
            self.inner.1.notify_all();
        }
    }

    fn set_connected(&self, connected: bool) {
        let mut state = self.inner.0.lock().unwrap();
        if state.connected != connected || (!connected && state.paused) {
            state.connected = connected;
            if !connected {
                state.paused = false;
            }
            self.inner.1.notify_all();
        }
    }

    fn set_paused(&self, paused: bool) {
        let mut state = self.inner.0.lock().unwrap();
        if state.paused != paused {
            state.paused = paused;
            self.inner.1.notify_all();
        }
    }

    fn note_device_change(&self) {
        let mut state = self.inner.0.lock().unwrap();
        state.device_gen = state.device_gen.wrapping_add(1);
        self.inner.1.notify_all();
    }
}

fn discard_audio(_pcm: &[u8]) {}

/// Runs the Mac's sound capture in the background according to [`AudioRoute`]. Waits for the
/// System Audio Recording permission when needed, activates the tap only while a headset is
/// connected and focused, and switches mute/stream modes live without restarting the host.
fn start_game_audio(route: AudioRoute) {
    use cranvr_common::system_audio::{self, Access};
    thread::Builder::new()
        .name("game-audio".into())
        .spawn(move || {
            // A test's made-up sound needs no permission and no tap
            if test_sound::configured().is_some() {
                if route.inner.0.lock().unwrap().output.sends_to_headset() {
                    info!("Game audio: the test sound of CRANVR_TEST_SOUND plays in place of the tap");
                    status::emit(json!({"type": "audio", "ok": true}));
                    if let Err(e) = test_sound::run(headset::native::audio::send, &AtomicBool::new(false)) {
                        warn!("Game audio: {e}");
                    }
                }
                return;
            }
            let (changed, change) = mpsc::channel();
            game_audio::watch_default_output(changed.clone());
            let device_route = route.clone();
            thread::Builder::new()
                .name("game-audio-devices".into())
                .spawn(move || {
                    while change.recv().is_ok() {
                        device_route.note_device_change();
                    }
                })
                .ok();
            let mut last_status: Option<Result<(), String>> = None;
            let mut emit_status = |next: Result<(), String>| {
                if last_status.as_ref() != Some(&next) {
                    match &next {
                        Ok(()) => status::emit(json!({"type": "audio", "ok": true})),
                        Err(message) => status::emit(json!({"type": "audio", "ok": false, "message": message})),
                    }
                    last_status = Some(next);
                }
            };
            let mut told_access = None;
            loop {
                let snap = *route.inner.0.lock().unwrap();
                if !snap.output.needs_tap() {
                    emit_status(Ok(()));
                    let guard = route.inner.0.lock().unwrap();
                    drop(route.inner.1.wait_while(guard, |s| s.output == snap.output).unwrap());
                    continue;
                }
                let access = system_audio::access();
                if access != Access::Granted {
                    let message = "cranvr may not record this Mac's sound: allow System Audio Recording for cranvr";
                    if told_access != Some(access) {
                        warn!("Game audio: {message} (the permission reads {access:?}); the capture starts once it is allowed");
                        told_access = Some(access);
                    }
                    emit_status(Err(message.into()));
                    let guard = route.inner.0.lock().unwrap();
                    let _ = route
                        .inner
                        .1
                        .wait_timeout_while(guard, Duration::from_secs(1), |s| s.output == snap.output)
                        .unwrap();
                    continue;
                }
                told_access = None;
                if !snap.tap_active() {
                    emit_status(Ok(()));
                    let guard = route.inner.0.lock().unwrap();
                    drop(
                        route
                            .inner
                            .1
                            .wait_while(guard, |s| !s.tap_active() && s.output == snap.output)
                            .unwrap(),
                    );
                    continue;
                }
                let mute_mac = snap.output.mutes_mac();
                let sink: fn(&[u8]) = if snap.output.sends_to_headset() {
                    headset::native::audio::send
                } else {
                    discard_audio
                };
                match game_audio::Capture::start(changed.clone(), mute_mac, sink) {
                    Ok(capture) => {
                        info!(
                            "Game audio: route {} (mac speakers {}): {}",
                            snap.output.name(),
                            if mute_mac { "muted" } else { "audible" },
                            capture.summary
                        );
                        emit_status(Ok(()));
                        let guard = route.inner.0.lock().unwrap();
                        let guard = route
                            .inner
                            .1
                            .wait_while(guard, |s| {
                                s.tap_active() && s.output == snap.output && s.device_gen == snap.device_gen
                            })
                            .unwrap();
                        let after = *guard;
                        drop(guard);
                        drop(capture);
                        if after.device_gen != snap.device_gen && after.tap_active() && after.output == snap.output {
                            // Coalesce bursty output-device notifications without delaying disconnect or mode switches.
                            let guard = route.inner.0.lock().unwrap();
                            let _ = route
                                .inner
                                .1
                                .wait_timeout_while(guard, Duration::from_millis(500), |s| {
                                    s.tap_active() && s.output == snap.output
                                })
                                .unwrap();
                            info!("Game audio: the output device changed: the capture starts again");
                        }
                    }
                    Err(e) => {
                        warn!("Game audio: {e}; the capture tries again when the output device changes");
                        emit_status(Err(e));
                        let guard = route.inner.0.lock().unwrap();
                        let _ = route
                            .inner
                            .1
                            .wait_timeout_while(guard, Duration::from_secs(2), |s| {
                                s.tap_active() && s.output == snap.output && s.device_gen == snap.device_gen
                            })
                            .unwrap();
                    }
                }
            }
        })
        .ok();
}

/// "1920x1080" as (1920, 1080).
fn parse_size(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once('x')?;
    let (w, h) = (w.parse().ok()?, h.parse().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// Lets the host keep more files open than the 256 that macOS allows by default. A leak of pipes
/// in ScreenCaptureKit once took all 256, and the desktop layer then sent no frames.
fn raise_file_limit() {
    #[repr(C)]
    struct Limit {
        current: u64,
        max: u64,
    }
    extern "C" {
        fn getrlimit(resource: i32, limit: *mut Limit) -> i32;
        fn setrlimit(resource: i32, limit: *const Limit) -> i32;
    }
    const RLIMIT_NOFILE: i32 = 8;
    const WANTED: u64 = 10240;
    let mut limit = Limit { current: 0, max: 0 };
    if unsafe { getrlimit(RLIMIT_NOFILE, &mut limit) } == 0 && limit.current < WANTED {
        limit.current = WANTED.min(limit.max);
        unsafe { setrlimit(RLIMIT_NOFILE, &limit) };
    }
}

/// What the native protocol takes from the command line.
fn native_config(
    options: &Options,
    config_dir: &std::path::Path,
    desktop: headset::native::desktop::Options,
) -> headset::native::Config {
    headset::native::Config {
        port: options.native_port,
        identity: pairing::host_identity(config_dir),
        pairings: Arc::new(pairing::Pairings::load(config_dir)),
        name: pairing::mac_name(),
        // A loopback host answers no search on the network
        discovery_port: options.discovery_port.filter(|_| !options.loopback),
        loopback: options.loopback,
        approval_wait: cranvr_proto::message::APPROVAL_WAIT,
        approve_loopback: options.approve_loopback,
        trust_all: options.trust_all,
        cable: Arc::new(AtomicBool::new(options.cable)),
        display_lock: options.display_lock,
        desktop,
        audio: options.audio_output.sends_to_headset(),
        microphone: options.microphone.then(|| config_dir.join("microphone.pcm")),
        tcp_media: options.tcp,
        codec: options.codec,
        game_scale: options.game_scale,
        wishes: wishes(options),
    }
}

fn wished_eye_width(options: &Options) -> u32 {
    if options.eye_width_given || options.foveation == FoveationLevel::Off { options.eye_width } else { 0 }
}

/// What the host wants from a headset's stream. The link negotiates with these, and so does the
/// size for a game that starts before any link (game_eye.rs).
fn wishes(options: &Options) -> HostWishes {
    HostWishes {
        // A foveated eye takes the size that the headset asks for: its recommended size, within
        // its decoder's limits.
        eye_width: wished_eye_width(options),
        eye_width_unfoveated: options.eye_width_unfoveated,
        refresh_hz: options.fps,
        bitrate_bps: options.mbps * 1_000_000,
        codecs: vec![Codec::Hevc],
        foveation: options.foveation.config().map(Into::into),
        full_range: true,
        slices: options.slices,
    }
}

/// The options of `cranvr-host --fps FPS --foveation LEVEL [--eye-width WIDTH]`, for tests.
#[cfg(test)]
fn options_for(fps: f32, foveation: FoveationLevel, eye_width: u32) -> Options {
    let mut options = Options { fps, foveation, eye_width, ..default_options() };
    settle_eye_widths(&mut options);
    options
}

/// `--record-sound DIR [--microphone RING]` (recording_sound.rs) or `--mux-recording VIDEO DIR OUT`
/// (recording_mux.rs). Ends the process.
fn recording_main(args: &[String], sound: bool) -> ! {
    status::enable();
    let result = if sound {
        let microphone = args.iter().position(|arg| arg == "--microphone").and_then(|at| args.get(at + 1)).map(PathBuf::from);
        match args.first() {
            Some(dir) => recording_sound::run(std::path::Path::new(dir), microphone.as_deref()),
            None => Err("--record-sound needs a folder".into()),
        }
    } else {
        match recording_mux::paths(args) {
            Some((video, dir, out)) => recording_mux::run(&video, &dir, &out).map(|numbers| status::emit(json!({"type": "recording_file", "ok": true, "numbers": numbers}))),
            None => Err("--mux-recording needs VIDEO DIR OUT".into()),
        }
    };
    if let Err(e) = &result {
        status::emit(json!({"type": "recording_file", "ok": false, "message": e}));
    }
    std::process::exit(i32::from(result.is_err()));
}

fn main() {
    raise_file_limit();
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--display-helper") {
        virtual_display::helper_main(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some("--unscale-displays") {
        display_modes::helper_main();
    }
    // The cranvr app runs the parts of a recording of what the headset shows as processes of their own
    if args.get(1).map(String::as_str) == Some("--record-sound") {
        recording_main(&args[2..], true);
    }
    if args.get(1).map(String::as_str) == Some("--mux-recording") {
        recording_main(&args[2..], false);
    }
    if args.get(1).map(String::as_str) == Some("--benchmark-settings") {
        benchmark::cli_main(&args[2..]);
    }
    let (mut options, mut desktop, config_dir) = parse_args();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    status::set_menu_file(config_dir.join("vr-menu.json"));
    logger::init(&config_dir.join("crash_log.txt"));
    let audio_route = AudioRoute::new(options.audio_output);
    start_game_audio(audio_route.clone());
    // The headset shows the desktop as a panel (headset/native/desktop.rs)
    let desktop_panel = desktop.enabled && desktop.layer;
    let layer: Arc<desktop_layer::LayerState> = Arc::default();
    let eye_width_label = match wished_eye_width(&options) {
        0 => "recommended eye width".to_string(),
        width => format!("{width} px per eye"),
    };
    info!(
        "cranvr-host: {} Hz, {eye_width_label}, codec {}, {}-bit, {} Mbps, foveation {}, config in {}",
        options.fps,
        options.codec.name(),
        if options.ten_bit { 10 } else { 8 },
        options.mbps,
        options.foveation.name(),
        config_dir.display()
    );
    if options.trust_all {
        warn!("--trust-all: any client on this network can connect");
    }

    // The virtual display lives as long as this variable: to the end of main
    let mut virtual_display = None;
    if let (true, Some((width, height))) = (desktop.enabled, desktop.virtual_size) {
        match virtual_display::VirtualDisplay::create(width, height, 60.0) {
            Ok(display) => {
                info!("Virtual display {}: {}", display.id, display.describe());
                desktop.display_id = Some(display.id);
                virtual_display = Some(display);
            }
            Err(e) => {
                warn!("Virtual display: {e}; the desktop view shows the main display");
                status::emit(json!({"type": "virtual_display", "ok": false, "message": e}));
            }
        }
    }

    let mac_capture = Arc::new(mac_capture::MacCapture::new());
    let (headset, mut events) = {
        let panel = headset::native::desktop::Options {
            enabled: desktop_panel,
            display_id: desktop.display_id,
            layer: Arc::clone(&layer),
            mbps: headset::native::desktop::MBPS,
            mac_capture: Some(Arc::clone(&mac_capture)),
            ..Default::default()
        };
        let config = native_config(&options, &config_dir, panel);
        let (pairings, cable) = (Arc::clone(&config.pairings), Arc::clone(&config.cable));
        let started = headset::native::start(config).unwrap_or_else(|e| {
            error!("Native protocol: cannot listen on port {}: {e}", options.native_port);
            std::process::exit(1)
        });
        // The cranvr app sends the user's answers to the headsets' requests and its other lines on
        // the host's input. A host without --status leaves its input alone: a background job that
        // reads its terminal would stop.
        if status::enabled() {
            headset::native::read_input(options.native_port, pairings, cable, Arc::clone(&started.0));
        }
        started
    };
    let shared = Arc::new(Shared {
        stream: Mutex::new(None),
        latest_sample_ns: AtomicU64::new(0),
        views: Mutex::new(Views::default()),
        force_idr: AtomicBool::new(true),
        force_ltr_refresh: AtomicBool::new(false),
        paused: AtomicBool::new(false),
        inputs: Mutex::new(Inputs::default()),
        layer,
    });

    let (link, game_events) = {
        let (haptics, screens) = (Arc::clone(&headset), Arc::clone(&headset));
        let on_haptic = move |h: runtime_link::Haptic| haptics.send_haptics(h);
        let on_screen = move |screen| screens.set_game_screen(screen);
        let control_file = config_dir.join("runtime-control.txt");
        // A game that starts before any headset links renders at the eye that a Quest 3 would get.
        // A whole Quest 3 eye here gave such a game 2.8 times the pixels of the stream (#170).
        let (eye, fps) = game_eye::before_link(&wishes(&options), options.game_scale).unwrap_or((runtime_link::MAX_VIEW, options.fps as u32));
        RuntimeLink::start(&control_file, eye, fps, on_haptic, on_screen).expect("runtime control socket")
    };
    let (eye, fps) = link.written();
    info!(
        "Game runtime control file: {}; a game that starts before a headset links renders {}x{} per eye at {fps} Hz, as for a Quest 3",
        link.control_file().display(),
        eye.0,
        eye.1
    );

    {
        let headset = Arc::clone(&headset);
        let shared = Arc::clone(&shared);
        let link = Arc::clone(&link);
        let mac_capture = Arc::clone(&mac_capture);
        thread::Builder::new()
            .name("frames".into())
            .spawn(move || frame_loop(headset, shared, link, game_events, FrameConfig { mbps: options.mbps, strict_rate: options.strict_rate, ten_bit: options.ten_bit, unscale_displays: options.unscale_displays, auto_game_scale: options.auto_game_scale }, desktop, mac_capture))
            .unwrap();
    }

    let mut watch = network::StreamWatch::default();
    // Hands, body, face and eyes between the headset and the game (tracking.rs)
    let mut tracking = tracking::Hub::new(Arc::clone(&link), Arc::clone(&headset), options.hand_controllers);
    // Predicts head and controller poses separately for a connected game (game_pose.rs)
    let mut game_predictor = game_pose::GamePredictor::default();
    let mut game_was_connected = false;
    // The console in the headset gets the menu on its own thread so disk reads, JSON parsing,
    // and TCP writes never stall the 120 Hz tracking-pose loop.
    let console = ConsoleMenu::start(Arc::clone(&headset));
    realtime_thread();
    loop {
        let event = match events.next(Duration::from_millis(50)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match event {
            Event::Connected { stream: negotiated, ip: client_ip, cable, screen_capture, media_sync, caps } => {
                watch.connected();
                console.connected();
                audio_route.set_connected(true);
                info!("Headset address: {client_ip}");
                if let Some(problem) = network::check_route(client_ip) {
                    warn!("{}", problem["message"].as_str().unwrap_or_default());
                    status::emit(problem);
                }
                if matches!(negotiated.codec, Codec::Hevc | Codec::Eac) {
                    info!("Headset connected: {negotiated:?}");
                } else {
                    error!("Headset connected with codec {:?}, which this host does not encode", negotiated.codec);
                }
                let n = &negotiated;
                // `cable` tells the app which way the stream travels
                // `foveation` names the level of a foveated stream, which the window shows
                let level = if n.foveated { options.foveation } else { FoveationLevel::Off };
                // Games that start from now on render at the stream's eye size. The file comes before the status
                // line, so a game that starts at the line gets this size (scripts/e2e.sh starts its program there).
                let eye = game_eye::for_stream([n.eye_width, n.eye_height], n.foveated, options.eye_width_given, options.game_scale);
                if let Err(e) = link.write_control_file(eye, n.fps.round() as u32) {
                    warn!("Game runtime control file: {e}");
                }
                // A game reads its size once, at its start: a running game keeps the size that it read
                if let Some(kept) = link.game_eye().filter(|kept| *kept != link.written().0) {
                    let message = game_eye::kept_message(kept, link.written().0);
                    warn!("{message}");
                    status::emit(json!({"type": "game_eye", "kept": [kept.0, kept.1], "eye": [link.written().0 .0, link.written().0 .1], "message": message}));
                }
                let codec = match n.codec {
                    Codec::Eac => "eac",
                    Codec::Hevc => "hevc",
                    _ => "other",
                };
                status::emit(json!({
                    "type": "headset",
                    "connected": true,
                    "eye": [n.eye_width, n.eye_height],
                    "fps": n.fps,
                    "codec": codec,
                    "foveated": n.foveated,
                    "foveation": level.name(),
                    "ip": client_ip.to_string(),
                    "cable": cable,
                    "screen_capture": screen_capture,
                    "media_sync": media_sync,
                    "link_kbps": caps.link_kbps,
                    "supports_eac": caps.supports_eac,
                    "supports_foveation": caps.supports_foveation,
                    "refresh_rates": caps.refresh_rates,
                }));
                *shared.stream.lock().unwrap() = Some(negotiated).filter(|n| matches!(n.codec, Codec::Hevc | Codec::Eac));
                headset.reset_ltr();
                shared.force_ltr_refresh.store(false, Ordering::Relaxed);
                shared.force_idr.store(true, Ordering::Relaxed);
            }
            Event::Disconnected => {
                info!("Headset disconnected");
                pose_gaps::reset();
                console.disconnected();
                audio_route.set_connected(false);
                game_predictor.reset();
                game_was_connected = false;
                if let Some(display) = virtual_display.as_mut().filter(|d| d.is_main()) {
                    match display.restore() {
                        Ok(()) => status::emit(json!({"type": "vr_display", "main": false, "display": display.id})),
                        Err(e) => warn!("Virtual display: {e}"),
                    }
                }
                if let Some(problem) = watch.disconnected(options.tcp) {
                    warn!("{}", problem["message"].as_str().unwrap_or_default());
                    status::emit(problem);
                }
                status::emit(json!({"type": "headset", "connected": false}));
                *shared.stream.lock().unwrap() = None;
                shared.latest_sample_ns.store(0, Ordering::Relaxed);
                // The next headset starts focused
                shared.paused.store(false, Ordering::Relaxed);
            }
            // A sample that was on its way when the app lost the focus
            Event::Tracking { .. } if shared.paused.load(Ordering::Relaxed) => {}
            Event::Tracking { sample_ns: ns } => {
                shared.latest_sample_ns.store(ns, Ordering::Relaxed);
                pose_gaps::record();
                watch.pose();
                // The switch waits for the first pose: a headset that connects and leaves again,
                // as at the first connection or behind a VPN, must not move every window
                if let (true, Some(display)) = (desktop.vr_main, virtual_display.as_mut().filter(|d| !d.is_main())) {
                    match display.make_main() {
                        Ok(()) => {
                            info!("Virtual display {} is the main display while the headset streams", display.id);
                            status::emit(json!({"type": "vr_display", "main": true, "display": display.id}));
                        }
                        Err(e) => {
                            warn!("Virtual display: {e}");
                            // A refusal would repeat at every pose: no more tries in this run
                            desktop.vr_main = false;
                        }
                    }
                }
                link.new_pose();
                let connected = link.is_connected();
                if game_was_connected && !connected {
                    game_predictor.reset();
                    headset.reset_game_horizon();
                }
                game_was_connected = connected;
                let horizon_s = if connected { headset.game_horizon_s(ns).unwrap_or(0.0) } else { 0.0 };
                let display_time = if connected { headset.sample_display_time(ns).unwrap_or(ns) } else { ns };
                let head = connected
                    .then(|| headset.motion(Device::Head, ns).map(|m| game_pose::GamePredictor::predict_head(&m, horizon_s)))
                    .flatten();
                let mut mask = 0;
                let mut predicted_controllers: [Option<(pose::DeviceMotion, Option<pose::DeviceMotion>)>; 2] = [None, None];
                for (hand, device) in [Device::LeftHand, Device::RightHand].into_iter().enumerate() {
                    if let Some(grip) = headset.motion(device, ns) {
                        if connected {
                            let aim = headset.aim_motion(device, ns);
                            predicted_controllers[hand] =
                                Some(game_predictor.predict_controller(hand, display_time, &grip, aim.as_ref(), horizon_s));
                        }
                        mask |= 1 << hand;
                    } else if connected {
                        game_predictor.reset_hand(hand);
                    }
                }
                // A hand that makes a controller counts as tracked. The hub also sets the wish for
                // the headset's tracking from what the game uses.
                let mask = tracking.on_sample(ns, mask);
                if connected {
                    let refs = [
                        predicted_controllers[0].as_ref().map(|(g, a)| (g, a.as_ref())),
                        predicted_controllers[1].as_ref().map(|(g, a)| (g, a.as_ref())),
                    ];
                    link.send_tracking_batch(ns, head.as_ref(), refs, mask);
                }
            }
            Event::Views(config) => {
                let mut views = shared.views.lock().unwrap();
                let mut angles = [[0.0; 4]; 2];
                for e in 0..2 {
                    let f = config.fov[e];
                    views.fov[e] = [f.left.tan(), f.right.tan(), f.up.tan(), f.down.tan()];
                    angles[e] = [f.left, f.right, f.up, f.down];
                    let t = config.local_view_transforms[e];
                    views.eye_q[e] = t.orientation.to_array();
                    views.eye_p[e] = [t.position.x, t.position.y, t.position.z, 0.0];
                }
                let ipd = config.local_view_transforms[1].position.x - config.local_view_transforms[0].position.x;
                let degrees = |a: [f32; 4]| a.map(|r| format!("{:.1}", r.to_degrees())).join(", ");
                info!(
                    "Headset views (left, right, up, down in degrees): left eye {}, right eye {}; IPD {:.1} mm",
                    degrees(angles[0]),
                    degrees(angles[1]),
                    ipd * 1000.0
                );
                link.set_view_config(ipd, angles);
            }
            Event::Buttons(buttons) => {
                let mut inputs = shared.inputs.lock().unwrap();
                for button in buttons {
                    let value = button.value;
                    if button.path_id == RIGHT_TRIGGER_VALUE_ID {
                        inputs.right_trigger = value;
                    } else if button.path_id == RIGHT_THUMBSTICK_Y_ID {
                        inputs.right_stick_y = value;
                    } else if button.path_id == RIGHT_THUMBSTICK_CLICK_ID && value > 0.5 {
                        inputs.recenter = true;
                    }
                    link.button(button.path_id, button.scalar, value);
                }
            }
            Event::Console(request) => {
                info!("The console asks for {request}");
                if !status::console_request(&request) {
                    warn!("A console request that is no JSON object");
                }
            }
            Event::Focus(focus) => {
                let paused = !focus.is_focused();
                shared.paused.store(paused, Ordering::Relaxed);
                audio_route.set_paused(paused);
                if paused {
                    // The first frame after the return must render for a pose of that moment, not for
                    // the last one before the pause
                    let last_sample = shared.latest_sample_ns.swap(0, Ordering::Relaxed);
                    // Meta's rule: an app without the input focus shows no controllers and takes no
                    // input. The link let go of the buttons already. The game sees no controller
                    // until the next sample, and a hand that made one lets go of it.
                    if link.is_connected() {
                        link.controller_mask(last_sample, 0);
                    }
                    tracking.pause();
                    pose_gaps::pause();
                    game_predictor.reset();
                } else {
                    // The headset's decoder may have dropped what came while the app was away
                    headset.reset_ltr();
                    shared.force_ltr_refresh.store(false, Ordering::Relaxed);
                    shared.force_idr.store(true, Ordering::Relaxed);
                }
            }
            Event::Held(held) => tracking.set_held(held),
            Event::TrackingOffer(offered) => tracking.on_offer(offered),
            Event::Tracked(data) => tracking.on_tracked(data),
            Event::RequestIdr => {
                if headset.request_ltr_recovery() {
                    shared.force_ltr_refresh.store(true, Ordering::Relaxed);
                } else {
                    shared.force_idr.store(true, Ordering::Relaxed);
                }
            }
            // The headset's new origin makes the old screen place wrong: put the screen in front
            // of the user again, as a click of the right thumbstick does
            Event::Recenter => {
                game_predictor.reset();
                shared.inputs.lock().unwrap().recenter = true;
            }
            Event::GameScale(scale) => {
                options.game_scale = scale;
                let eye = match shared.stream.lock().unwrap().as_ref() {
                    Some(n) => game_eye::for_stream([n.eye_width, n.eye_height], n.foveated, options.eye_width_given, scale),
                    None => game_eye::before_link(&wishes(&options), scale)
                        .map_or(runtime_link::MAX_VIEW, |(eye, _)| eye),
                };
                let fps = link.written().1;
                if let Err(e) = link.write_control_file(eye, fps) {
                    warn!("Game runtime control file: {e}");
                } else {
                    info!("Game render size updated to {:.0}% ({}x{} per eye at {fps} Hz)", scale * 100.0, eye.0, eye.1);
                }
            }
            Event::AudioOutput(output) => {
                options.audio_output = output;
                audio_route.set_output(output);
                info!("Audio output updated to {}", output.name());
            }
        }
    }
}

/// How often the host looks for a new menu for the headset's console
const MENU_EVERY: Duration = Duration::from_secs(1);

#[derive(Default)]
struct MenuSync {
    connected: bool,
    generation: u64,
    stop: bool,
}

/// Sends the console's menu and the stream's state to a connected headset from a dedicated
/// background thread, keeping filesystem I/O, JSON parsing, and TCP sends off the tracking loop.
struct ConsoleMenu {
    sync: Arc<(Mutex<MenuSync>, Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ConsoleMenu {
    fn start(headset: Arc<dyn Headset>) -> Self {
        let sync = Arc::new((Mutex::new(MenuSync::default()), Condvar::new()));
        let bg = Arc::clone(&sync);
        let thread = thread::Builder::new()
            .name("console-menu".into())
            .spawn(move || console_menu_loop(headset, bg))
            .ok();
        Self { sync, thread }
    }

    fn connected(&self) {
        let (lock, wake) = &*self.sync;
        let mut state = lock.lock().unwrap();
        state.connected = true;
        state.generation = state.generation.wrapping_add(1);
        wake.notify_one();
    }

    fn disconnected(&self) {
        let (lock, wake) = &*self.sync;
        let mut state = lock.lock().unwrap();
        state.connected = false;
        wake.notify_one();
    }
}

impl Drop for ConsoleMenu {
    fn drop(&mut self) {
        {
            let (lock, wake) = &*self.sync;
            let mut state = lock.lock().unwrap();
            state.stop = true;
            wake.notify_one();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn console_menu_loop(headset: Arc<dyn Headset>, sync: Arc<(Mutex<MenuSync>, Condvar)>) {
    let (lock, wake) = &*sync;
    let mut cache = desktop_layer::MenuCache::default();
    let mut last_menu: Option<String> = None;
    let mut last_status: Option<String> = None;
    let mut seen_gen = 0u64;
    loop {
        let generation = {
            let mut state = lock.lock().unwrap();
            while !state.connected && !state.stop {
                state = wake.wait(state).unwrap();
            }
            if state.stop {
                return;
            }
            state.generation
        };
        if generation != seen_gen {
            seen_gen = generation;
            cache.clear();
            last_menu = None;
            last_status = None;
        }
        if let Some(menu) = cache.read() {
            // The state goes first, so the console knows whether a game runs when the first menu comes
            let status = desktop_layer::menu_status();
            if last_status.as_deref() != Some(&status) {
                headset.send_menu_status(&status);
                last_status = Some(status);
            }
            if last_menu.as_deref() != Some(menu) {
                info!("The console's menu goes to the headset: {} bytes", menu.len());
                headset.send_menu(menu);
                last_menu = Some(menu.to_string());
            }
        }
        let state = lock.lock().unwrap();
        if !state.stop && state.connected && state.generation == seen_gen {
            let _ = wake.wait_timeout(state, MENU_EVERY).unwrap();
        }
    }
}

/// One rendered frame on its way to the encoder.
struct EncodeJob {
    encoder: Arc<Encoder>,
    buffer: PixelBuffer,
    /// Where the frame stands on the encoder's time line (see [`TimeLine`])
    presentation: Duration,
    sample: u64,
    idr: bool,
    ltr_refresh: bool,
    acknowledged_ltr_tokens: Vec<i64>,
    bitrate: Option<u64>,
}

/// Hands frames to the encoder on its own thread. With strict rate control the encode call blocks
/// for the whole encode, and the next frame renders meanwhile. Without it the call returns at once
/// and the encoder overlaps frames; `MAX_IN_FLIGHT` bounds them.
fn encode_loop(jobs: mpsc::Receiver<EncodeJob>) {
    realtime_thread();
    for job in jobs {
        if let Some(b) = job.bitrate {
            job.encoder.set_bitrate(b);
        }
        let options = EncodeOptions {
            force_idr: job.idr,
            force_ltr_refresh: job.ltr_refresh,
            acknowledged_ltr_tokens: &job.acknowledged_ltr_tokens,
        };
        if let Err(e) = job.encoder.encode_with(&job.buffer, job.presentation, job.sample, options) {
            error!("Encode: {e}");
        }
    }
}

/// The encoder of the eye stream: frames of `width` x `height` at `fps` and `bitrate_bps` on average,
/// a key frame at least every 10 s.
fn eye_encoder_config([width, height]: [u32; 2], fps: f32, full_range: bool, bitrate_bps: u64, strict_rate: bool) -> EncoderConfig {
    EncoderConfig {
        width,
        height,
        fps,
        bitrate_bps,
        full_range,
        strict_rate,
        key_every: Some(cranvr_vt::KEY_EVERY),
        max_qp: None,
        real_time: true,
        chroma_location: cranvr_vt::ChromaLocation::Center,
        bit_depth: cranvr_vt::BitDepth::Eight,
    }
}

/// Where the eye stream's frames stand on the encoder's time line: each frame stands after the one
/// before by the real time between them, capped at one display period plus any unused time carried
/// from early frames in a jitter pair (at most half a period). VideoToolbox's rate control gives a
/// frame the bits of that step: at 120 Hz and 100 Mbps, 104 KB for 8.33 ms. Keeping the sustained
/// step at or below `1.0 / fps` prevents slow-game dips (such as 60 fps on a 120 Hz stream) and
/// loading pauses from doubling single-frame byte budgets (#317) while keeping full bitrate across
/// steady 120 Hz jitter (#90).
struct TimeLine {
    /// One nominal frame period at the stream's refresh rate.
    period: Duration,
    /// Unused presentation time carried from early frames in a jitter pair (at most `period / 2`).
    slack: Duration,
    /// The last frame: when it left the render and where it stands.
    last: Option<(Instant, Duration)>,
}

impl TimeLine {
    fn new(fps: f32) -> Self {
        Self {
            period: Duration::from_secs_f64(1.0 / f64::from(fps.max(1.0))),
            slack: Duration::ZERO,
            last: None,
        }
    }

    /// The place of a frame that leaves the render at `now`. Sustained gaps above one period (slow
    /// games or loading pauses) advance by one period so each frame stays inside the nominal
    /// per-frame byte budget. An early frame banks its unused fraction (up to half a period) so the
    /// following late frame in a jitter pair keeps full bitrate. The time line grows by at least a
    /// microsecond.
    fn at(&mut self, now: Instant) -> Duration {
        let at = match self.last {
            None => Duration::ZERO,
            Some((then, at)) => {
                let dt = now.saturating_duration_since(then);
                let step = dt.clamp(Duration::from_micros(1), self.period + self.slack);
                self.slack = (self.slack + self.period).saturating_sub(step).min(self.period / 2);
                at + step
            }
        };
        self.last = Some((now, at));
        at
    }
}

/// What the headset needs to show a frame, besides the encoder's output.
#[derive(Clone)]
struct FrameNote {
    sample: u64,
    eye_poses: [Pose; 2],
    /// The encoded slices' rectangles in the full stereo frame
    rects: Vec<[u32; 4]>,
    /// The plan that the frame followed
    plan: Option<headset::FramePlan>,
    /// Shared wire frame index when a frame is sent as multiple pipelined slices
    wire_frame: Option<u32>,
    /// Slices still waiting to be sent before this note is removed
    remaining: u8,
}

/// One encoded slice waiting to be sent to the headset.
struct EncodedSlice {
    slice: u8,
    frame: EncodedFrame,
}

/// Notes of frames that the encoder has not returned yet. The encoder holds at most
/// `MAX_IN_FLIGHT` frames. A frame that it drops leaves its note behind, so the list has a bound.
const MAX_NOTES: usize = 16;

impl FrameNote {
    fn push(notes: &Mutex<VecDeque<FrameNote>>, note: FrameNote) {
        let mut notes = notes.lock().unwrap();
        if notes.len() >= MAX_NOTES {
            notes.pop_front();
        }
        notes.push_back(note);
    }

    /// Forgets the note of a frame that the encoder refused.
    fn cancel(notes: &Mutex<VecDeque<FrameNote>>, sample: u64) {
        notes.lock().unwrap().retain(|n| n.sample != sample);
    }

    /// Returns a copy of the note for `sample`, decrementing its remaining slice count and removing
    /// it once all slices have been claimed. Searching in place handles interleaved slice
    /// completions across consecutive frames (e.g. frame N+1 slice 0 finishing before frame N
    /// slice 1) without discarding in-flight notes; `MAX_NOTES` bounds stale entries.
    fn take(notes: &Mutex<VecDeque<FrameNote>>, sample: u64) -> FrameNote {
        let mut notes = notes.lock().unwrap();
        if let Some(pos) = notes.iter().position(|n| n.sample == sample) {
            if notes[pos].remaining <= 1 {
                return notes.remove(pos).unwrap();
            }
            let note = notes[pos].clone();
            notes[pos].remaining -= 1;
            return note;
        }
        FrameNote {
            sample,
            eye_poses: Default::default(),
            rects: vec![[0; 4]],
            plan: None,
            wire_frame: None,
            remaining: 0,
        }
    }
}

/// Hands an encoded slice of the eye stream to the queue of the send. A drop that leaves the frames
/// after it without their reference asks the encoder for a key frame.
fn queue_slice(
    queue: &SendQueue<EncodedSlice>,
    force_idr: &AtomicBool,
    slice: u8,
    frame: EncodedFrame,
) {
    let key = frame.is_idr || frame.is_ltr_refresh;
    if queue.push(EncodedSlice { slice, frame }, key) == (Push::Dropped { wants_key: true }) {
        force_idr.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
fn queue_frame(queue: &SendQueue<EncodedSlice>, force_idr: &AtomicBool, frame: EncodedFrame) {
    queue_slice(queue, force_idr, 0, frame);
}

/// The thread `video-send`: sends the slices of the queue to the headset with their notes, until
/// the queue closes.
fn send_frames(
    queue: &SendQueue<EncodedSlice>,
    headset: &dyn Headset,
    notes: &Mutex<VecDeque<FrameNote>>,
) {
    let mut last_config: Option<Vec<u8>> = None;
    while let Some(EncodedSlice { slice, frame }) = queue.pop() {
        if let Some(config) = frame.config_nals {
            if last_config.as_ref() != Some(&config) {
                headset.set_decoder_config(config.clone());
                last_config = Some(config);
            }
        }
        let note = FrameNote::take(notes, frame.timestamp_ns);
        let rect = note
            .rects
            .get(usize::from(slice))
            .copied()
            .unwrap_or([0; 4]);
        let wire_slice = note.wire_frame.map(|wire_frame| WireSlice {
            frame: wire_frame,
            slice,
            rects: note.rects,
        });
        headset.send_frame(OutFrame {
            plan: note.plan,
            sample_ns: frame.timestamp_ns,
            idr: frame.is_idr,
            ltr_refresh: frame.is_ltr_refresh,
            ltr_token: frame.ltr_token,
            eye_poses: note.eye_poses,
            slices: vec![FrameSlice {
                rect,
                data: frame.data,
            }],
            wire_slice,
        });
    }
}

/// The frames of the eye stream that may wait for the send (`send_queue.rs`). On a Quest 3 at 120 Hz with the moving
/// test game at 200 Mbps (#157), at most one frame waited in each of 57 seconds over the USB network (UDP, a send of
/// 0.6 to 0.9 ms) and over `adb reverse` (TCP, 0.25 ms), and in each of 12 seconds of the probe over TCP. Two more frames
/// let a send take up to two periods longer now and then, as under the Mac's load, before a frame goes. A frame then
/// waits at most 25 ms at 120 Hz: behind a link of 60 Mbps the time from the pose to the display was 98 to 118 ms,
/// against 0.45 to 2.5 s without the bound.
const SEND_QUEUE_DEPTH: usize = 3;

/// A planned frame may reuse the sample of the frame before it this many times in a row.
const MAX_REPEATS: u64 = 2;

/// Frames the encoder may hold at once. More would wait inside the encoder and add latency.
const MAX_IN_FLIGHT: usize = 2;

/// Asks macOS to schedule this thread before ordinary work (and to run the GPU work it submits
/// sooner). Without it, a busy Mac delays the frame and tracking threads and the stream drops frames.
pub(crate) fn realtime_thread() {
    extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

/// How long the frame loop sleeps between two turns while the headset's app has no input focus. A
/// game's frames go back to it within this time, and the stream starts again within it.
const PAUSED_TURN: Duration = Duration::from_millis(4);
/// Frame interval while the headset discards the eye scene (passthrough room with no game running).
/// Keeps one probe frame every 500 ms (2 Hz) so switching back to the streamed room reports a frame
/// and wakes full refresh rate within a second without starving the 4K desktop VideoToolbox encoder.
const UNSEEN_SCENE_INTERVAL: Duration = Duration::from_millis(500);
/// A game that sent no frame for this long no longer counts as running at the headset's rate: the stats
/// leave its slow windows out. The headset still shows the game's last picture (see `GAME_STALL`).
const GAME_IDLE: Duration = Duration::from_millis(500);
/// A stream whose last stats line is this old gets a line that says that its frames stopped. It is
/// one second more than the window of the stats line after frames. A stream with frames therefore
/// never gets one.
const NO_FRAME_STATS: Duration = Duration::from_secs(6);

/// Whether a stream whose frames stopped only waits for the headset's poses: each turn of the loop
/// found no new pose, and nothing else held a frame back. A headset on a desk in a dark room is
/// linked and gives no pose. A new host would get none either.
fn waits_for_pose(no_sample: u32, no_buffer: u32, busy: u32, missing: u32) -> bool {
    no_sample > 0 && no_buffer == 0 && busy == 0 && missing == 0
}
/// A planned frame's wait ends this long before its start, and the loop spins until the start. A
/// timer wakes the thread up to a millisecond late: the lateness counted as part of the frame's need
/// and widened its spread.
const START_SPIN: Duration = Duration::from_micros(1500);
/// A game that sent frames and then none for this long gives the desktop back, with the console
/// and its Stop button. SUPERHOT VR sent no frame after the headset left for 11 seconds and came
/// back, and the user saw only black. Until then the game holds the headset's picture: the host
/// draws no scene of its own, and the headset shows the game's last frame again, corrected for the
/// head's newer pose. A game that loads a level or compiles shaders sends no frame for a second or
/// more. The host's own scene replaced the game's picture after half a second then, and the user
/// saw it flash in (a Serious Sam VR session had 82 such frames in one 5-second window).
const GAME_STALL: Duration = Duration::from_secs(3);
/// A game that sent no frame this long after it connected gives the desktop back too.
const GAME_LOAD: Duration = Duration::from_secs(90);

/// The game's skybox override state for the frame loop: what the runtime sent, whether the
/// renderer needs an upload or clear, whether we already logged that it is drawing, and when
/// `CRANVR_EYE_DUMP` last wrote a skybox frame.
#[derive(Default)]
struct SkyboxState {
    current: Option<GameSkybox>,
    dirty: bool,
    drawing: bool,
    last_dump: Option<Instant>,
}

impl SkyboxState {
    fn is_set(&self) -> bool {
        self.current.is_some()
    }

    fn set(&mut self, skybox: Option<GameSkybox>) {
        self.current = skybox;
        self.dirty = true;
        self.drawing = false;
        self.last_dump = None;
    }

    fn clear(&mut self) {
        self.set(None);
    }

    fn on_swapchain(&mut self, id: u64) {
        if self.current.is_some_and(|s| s.swapchain == id) {
            self.dirty = true;
        }
    }

    fn on_swapchain_gone(&mut self, id: u64) {
        if self.current.is_some_and(|s| s.swapchain == id) {
            self.clear();
        }
    }

    fn on_game_frame(&mut self) {
        self.drawing = false;
    }

    /// Uploads or clears the renderer's skybox texture when the state changed.
    fn sync(&mut self, swapchains: &Swapchains, renderer: &mut Renderer) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        match self.current {
            Some(sky) => {
                let count = sky.layout.face_count();
                match swapchains.slice(sky.swapchain, sky.first_image, count) {
                    Some(images) => match renderer.set_skybox(sky.layout, images) {
                        Ok(()) => info!(
                            "Game skybox: loaded {:?} ({}x{}, {} face(s))",
                            sky.layout,
                            images[0].width(),
                            images[0].height(),
                            count
                        ),
                        Err(e) => {
                            warn!("Game skybox: {e}");
                            renderer.clear_skybox();
                        }
                    },
                    None => {
                        warn!("Game skybox: swapchain {} lacks {} face(s) at {}", sky.swapchain, count, sky.first_image);
                        renderer.clear_skybox();
                    }
                }
            }
            None => {
                if renderer.has_skybox() {
                    info!("Game skybox: cleared");
                }
                renderer.clear_skybox();
            }
        }
    }

    fn begin_draw(
        &mut self,
        renderer: &mut Renderer,
        buffer: &PixelBuffer,
        params: &Params,
    ) -> Result<render::PendingDispatch, RenderError> {
        if !self.drawing {
            self.drawing = true;
            info!("Game skybox: drawing");
        }
        renderer.begin_render_skybox(buffer, params)
    }

    fn after_draw(&mut self, buffer: &PixelBuffer, params: &Params, full_range: bool) {
        eye_check::dump_skybox(&mut self.last_dump, buffer, params.eye_w, params.eye_h, full_range);
    }
}

/// What the frame loop knows about the game under Wine.
#[derive(Default)]
struct Game {
    swapchains: Swapchains,
    connected: bool,
    /// When the game connected
    since: Option<Instant>,
    last_frame: Option<Instant>,
    /// The game's program path, from the runtime
    program: Option<String>,
    /// The game's name from its runtime's hello: the GPU, or cranvr's SteamVR driver for a game in SteamVR
    name: String,
    /// The game's frame rate in each stats window after its first 20 s. The host decides on its size for
    /// the next start when the game disconnects.
    run: game_sizes::Run,
    /// Frames the game delivered since the last stats window, encoded or not
    delivered: u32,
    /// Looks for a black picture in this run (see eye_check.rs)
    eye_watch: eye_check::Watch,
    /// Set the displays to their panels' pixels while the game runs
    unscale: bool,
    /// Automatically learn per-game render sizes after slow runs of 5 minutes or more
    auto_scale: bool,
    /// The helper that holds those modes
    unscaled: Option<display_modes::Unscaled>,
    /// The game's skybox override, shown while the game holds no picture
    skybox: SkyboxState,
}

impl Game {
    /// Whether the game hides the desktop: while it sends frames, while it has a skybox override,
    /// and while it loads.
    fn hides_desktop(&self, frame_now: bool) -> bool {
        self.hides_desktop_at(frame_now, Instant::now())
    }

    fn hides_desktop_at(&self, frame_now: bool, now: Instant) -> bool {
        frame_now
            || self.connected
                && (self.skybox.is_set()
                    || match self.last_frame {
                        Some(at) => now.saturating_duration_since(at) < GAME_STALL,
                        None => self.since.is_some_and(|since| now.saturating_duration_since(since) < GAME_LOAD),
                    })
    }

    fn active(&self) -> bool {
        self.active_at(Instant::now())
    }

    fn active_at(&self, now: Instant) -> bool {
        self.connected && self.last_frame.is_some_and(|t| now.saturating_duration_since(t) < GAME_IDLE)
    }

    /// Whether the game's last picture stays on the headset: the game sent a frame lately, so the
    /// host draws no scene of its own and waits for the next frame. With a skybox override set, the
    /// host switches to the skybox after `GAME_IDLE` instead of waiting `GAME_STALL`.
    fn holds_picture(&self) -> bool {
        self.holds_picture_at(Instant::now())
    }

    fn holds_picture_at(&self, now: Instant) -> bool {
        let hold = if self.skybox.is_set() { GAME_IDLE } else { GAME_STALL };
        self.connected && self.last_frame.is_some_and(|t| now.saturating_duration_since(t) < hold)
    }

    /// Applies one event. A frame replaces `newest`; the replaced frame goes back to the game.
    fn apply(&mut self, event: GameEvent, newest: &mut Option<GameFrame>, link: &RuntimeLink, sizes: &game_sizes::Sizes, dropped: &mut u32) {
        match event {
            GameEvent::Connected { renderer, program } => {
                info!("Game connected ({renderer})");
                self.program = program;
                self.run = Default::default();
                self.eye_watch = Default::default();
                status::emit(json!({"type": "game", "connected": true, "name": renderer, "program": self.program}));
                self.name = renderer;
                self.swapchains.clear();
                self.skybox.clear();
                self.connected = true;
                self.since = Some(Instant::now());
                if self.unscale && self.unscaled.is_none() {
                    match display_modes::Unscaled::start() {
                        Ok(helper) => self.unscaled = Some(helper),
                        Err(e) => warn!("Display modes: {e}"),
                    }
                }
            }
            GameEvent::Swapchain { id, images } => {
                self.swapchains.insert(id, images);
                self.skybox.on_swapchain(id);
            }
            GameEvent::SwapchainGone { id } => {
                self.swapchains.remove(id);
                self.skybox.on_swapchain_gone(id);
            }
            GameEvent::Skybox(skybox) => self.skybox.set(skybox),
            GameEvent::Frame(frame) => {
                self.delivered += 1;
                self.last_frame = Some(Instant::now());
                if let Some(old) = newest.replace(frame) {
                    link.frame_consumed(old.number);
                    *dropped += 1;
                }
            }
            GameEvent::HeadPose => {}
            GameEvent::Disconnected => {
                if self.connected {
                    info!("Game disconnected");
                    status::emit(json!({"type": "game", "connected": false}));
                    // A connection that the host refused before its hello had no run
                    if let Some(program) = &self.program {
                        let run = std::mem::take(&mut self.run);
                        if self.auto_scale {
                            learn_size(sizes, program, &run);
                        } else {
                            let name = program.rsplit('\\').next().unwrap_or(program);
                            info!("Game: {name} disconnected; automatic render scaling is off.");
                        }
                    }
                }
                *newest = None;
                self.swapchains.clear();
                self.skybox.clear();
                self.connected = false;
                self.since = None;
                self.eye_watch = Default::default();
                // The displays get their modes back
                self.unscaled = None;
                self.last_frame = None;
            }
        }
    }
}

/// Decides at the end of a game's run whether its next start renders at another size, and says so.
fn learn_size(sizes: &game_sizes::Sizes, program: &str, run: &game_sizes::Run) {
    let name = program.rsplit('\\').next().unwrap_or(program);
    match sizes.learn(program, run) {
        Ok(game_sizes::Verdict::Short { windows }) => info!(
            "Game: {name} ran {windows} stats windows after its first 20 s. The host decides on a game's size after {} windows (5 minutes).",
            game_sizes::MIN_WINDOWS
        ),
        Ok(game_sizes::Verdict::Locked) => {
            info!("Game: {name} has a fixed render size in its options; automatic scaling skipped.")
        }
        Ok(game_sizes::Verdict::Keeps { fps, windows }) => {
            info!("Game: {name} made {fps:.0} fps in the median of {windows} stats windows. Its next start keeps its size.")
        }
        Ok(game_sizes::Verdict::Step(game_sizes::Step::Smaller { old, new })) => warn!(
            "Game: {name} stayed below the headset's rate. Its next start renders at {:.0}% of the size set in cranvr, after {:.0}%.",
            new * 100.0,
            old * 100.0
        ),
        Ok(game_sizes::Verdict::Step(game_sizes::Step::Back { old, new, fps })) => warn!(
            "Game: {name} made {fps:.0} fps at {:.0}% of the size set in cranvr. The smaller size did not raise its frame rate, so its size does not limit it. Its next start renders at {:.0}% again.",
            old * 100.0,
            new * 100.0
        ),
        Err(e) => warn!("Game sizes: cannot update files for {name}: {e}"),
    }
}

/// Checks the two eyes of a game frame about once a second. The cranvr app hears of a black picture
/// once for each game run, as a `black_eye` status line, and decides what to do. The line names the
/// game's runtime as the `game` line does, because the answer differs for a game in SteamVR. The
/// caller holds the images, so this takes the fields of `Game` that it needs, not the whole of it.
fn watch_eyes(watch: &mut eye_check::Watch, program: Option<&str>, name: &str, frame: &GameFrame, left: &PixelBuffer, right: &PixelBuffer) {
    if !watch.due() {
        return;
    }
    if let Some(symptom) = watch.check([left, right], [frame.views[0].rect, frame.views[1].rect]) {
        match symptom {
            eye_check::Symptom::RightEye => {
                warn!("The right eye of the game stays black while the left eye shows a picture")
            }
            eye_check::Symptom::BothEyes => {
                warn!("Both eyes of the game stay black while the game delivers frames")
            }
        }
        status::emit(json!({"type": "black_eye", "eye": symptom.eye(), "program": program, "name": name}));
    }
}

/// Ends the host because the GPU no longer draws its frames. The cranvr app starts a new host,
/// which macOS lets use the GPU again (issue #148).
fn end_for_gpu(reason: &str) -> ! {
    error!("Render: {reason}. The host ends. The cranvr app starts a new one");
    status::emit(json!({"type": "gpu", "ok": false, "message": reason}));
    std::process::exit(gpu_health::EXIT_GPU)
}

/// Ends the host when a frame waits for the GPU longer than macOS takes to stop a hung command
/// buffer. The GPU then does not come back for this host. The frame loop would wait forever.
fn watch_gpu_waits(wait: render::GpuWait) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(250));
        if let Some(waited) = wait.waited().filter(|w| *w > gpu_health::MAX_GPU_WAIT) {
            end_for_gpu(&format!("a frame has waited {:.1} s for the GPU", waited.as_secs_f64()));
        }
    });
}

struct FrameConfig {
    mbps: u64,
    strict_rate: bool,
    ten_bit: bool,
    unscale_displays: bool,
    auto_game_scale: bool,
}

/// Encodes one frame per game frame while a game runs, and one test scene frame per headset
/// frame otherwise.
fn frame_loop(
    headset: Arc<dyn Headset>,
    shared: Arc<Shared>,
    link: Arc<RuntimeLink>,
    game_events: mpsc::Receiver<GameEvent>,
    frame_cfg: FrameConfig,
    desktop_options: DesktopOptions,
    mac_capture: Arc<mac_capture::MacCapture>,
) {
    let FrameConfig { mbps, strict_rate, ten_bit, unscale_displays, auto_game_scale } = frame_cfg;
    realtime_thread();
    let mut renderer = match Renderer::new() {
        Ok(r) => r,
        Err(e) => {
            error!("Metal: {e}");
            return;
        }
    };
    info!("Rendering on {}", renderer.device_name());
    watch_gpu_waits(renderer.gpu_wait());
    let mut gpu_health = gpu_health::GpuHealth::default();

    let capture = desktop_options
        .enabled
        .then(|| desktop::Capture::start(desktop_options.display_id, desktop_options.max_width, desktop_options.fps))
        .and_then(|c| c.map_err(|e| error!("Desktop: {e}")).ok());
    match &capture {
        Some(c) => {
            let is_virtual = desktop_options.display_id == Some(c.display_id);
            info!("Desktop: capturing display {} (aspect {:.2}, virtual: {is_virtual})", c.display_id, c.aspect);
            let message = if is_virtual { "the virtual display".to_string() } else { format!("display {}", c.display_id) };
            status::emit(json!({"type": "desktop", "ok": true, "message": message, "display": c.display_id, "virtual": is_virtual}));
        }
        None if desktop_options.enabled => {
            status::emit(json!({"type": "desktop", "ok": false, "message": "no screen capture; see the log"}));
        }
        None => {}
    }
    let mut pointer = capture.as_ref().map(|c| desktop::Pointer::new(c.display_id));
    let mut screen: Option<desktop::Screen> = None;
    let mut desktop_seq = 0u64;

    // The slices between the encoder and the send (#157): holds up to SEND_QUEUE_DEPTH two-slice frames
    let queue = Arc::new(SendQueue::new(SEND_QUEUE_DEPTH * 2));
    // Encoder time of the frames encoded since the last stats line, and their count
    let encoder_time_us = Arc::new(AtomicU64::new(0));
    let encoded_frames = Arc::new(AtomicU64::new(0));
    // Each frame's encoder time in microseconds since the last stats line, for the line's p95. The
    // Vec keeps its room from window to window.
    let encode_times = Arc::new(Mutex::new(Vec::<u32>::with_capacity(1024)));
    // The bytes of the encoded frames since the last stats line, for the bitrate that the stream sends
    let encoded_bytes = Arc::new(AtomicU64::new(0));
    // What the video-send thread needs to know about each frame besides the encoder's output. The
    // frame loop notes it when it hands the frame to the encoder. The thread takes it by the
    // frame's tracking sample.
    let notes = Arc::new(Mutex::new(VecDeque::<FrameNote>::new()));
    {
        let (headset, queue, notes) = (Arc::clone(&headset), Arc::clone(&queue), Arc::clone(&notes));
        thread::Builder::new()
            .name("video-send".into())
            .spawn(move || {
                realtime_thread();
                send_frames(&queue, &*headset, &notes);
            })
            .unwrap();
    }
    // Where each slice encoder's frames go, on its own thread: the counts of the stats line, then the queue
    let output: Arc<dyn Fn(u8, EncodedFrame) + Send + Sync> = {
        let (queue, shared) = (Arc::clone(&queue), Arc::clone(&shared));
        let (encoder_time_us, encoded_frames, encoded_bytes) = (Arc::clone(&encoder_time_us), Arc::clone(&encoded_frames), Arc::clone(&encoded_bytes));
        let encode_times = Arc::clone(&encode_times);
        Arc::new(move |slice: u8, frame: EncodedFrame| {
            encoder_time_us.fetch_add(frame.encode_time.as_micros() as u64, Ordering::Relaxed);
            encoded_frames.fetch_add(1, Ordering::Relaxed);
            encode_times.lock().unwrap().push(frame.encode_time.as_micros().min(u128::from(u32::MAX)) as u32);
            encoded_bytes.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
            queue_slice(&queue, &shared.force_idr, slice, frame);
        })
    };

    // One encode worker per slice so slice 0 and slice 1 never block each other's submit call
    let jobs: [mpsc::SyncSender<EncodeJob>; 2] = std::array::from_fn(|slice| {
        let (tx, rx) = mpsc::sync_channel::<EncodeJob>(1);
        thread::Builder::new()
            .name(format!("encode-{slice}"))
            .spawn(move || encode_loop(rx))
            .unwrap();
        tx
    });

    enum ActiveEncoder {
        Hevc(Vec<Arc<Encoder>>),
        Eac(Box<eac::EacEncoder>),
    }
    let mut encoder: Option<(ActiveEncoder, Negotiated, Option<Foveation>)> = None;
    let mut time_line = TimeLine::new(120.0);
    let mut game = Game { unscale: unscale_displays, auto_scale: auto_game_scale, ..Game::default() };
    let mut last_sample = 0;
    // How many frames in a row rendered again for `last_sample`
    let mut repeats = 0u64;
    // The stream's rate replaces this when the encoder starts
    let mut pacer = pacer::Pacer::new(120.0).with_ready(headset.pacer_ready());
    // Zero-hold burst gate locking game output to the headset's live display cadence
    let mut game_pacer = game_pace::GamePacer::new(Duration::from_secs_f64(1.0 / 120.0));
    // The display lock's plan that the loop waits for, with the instant at which its start is due
    let mut pending_plan: Option<(headset::FramePlan, Instant)> = None;
    // The eye stream's bitrate follows the link, at most the user's setting (bitrate.rs). A new
    // stream or a new session starts the control again.
    let ceiling = mbps * 1_000_000;
    let mut control = bitrate::Control::new(ceiling, ceiling, 120.0);
    let mut bitrate = control.target();
    let mut new_bitrate = None;
    let mut tick_at = Instant::now();
    // The frames handed to the encoder since the last tick
    let mut tick_sent = 0u32;
    // The frames that the queue before the send dropped since the last stats line, and the most that waited
    let (mut send_dropped, mut send_most) = (0u32, 0usize);
    let (mut count, mut game_count, mut gpu_ms, mut gpu_exec_ms, mut since) = (0u32, 0u32, 0.0f64, 0.0f64, Instant::now());
    // Stats windows in a row in which a running game made fewer frames than the headset shows
    let mut slow_windows = 0u32;
    // Whether the app on the headset had no input focus in the last turn
    let mut was_paused = false;
    // Whether the headset showed no eye stream right before the active game connected
    let mut unseen_before_game = false;
    let mut last_frame_sent = Instant::now() - UNSEEN_SCENE_INTERVAL;
    let sizes = game_sizes::Sizes::new(link.control_dir());
    // frames not encoded: no new tracking sample, no free buffer, encoder still busy, game frames
    // replaced by a newer one, game frames with an unknown swapchain image
    let (mut no_sample, mut no_buffer, mut busy, mut dropped, mut paced, mut missing, mut paused_frames) = (0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 0u32);

    loop {
        game.skybox.sync(&game.swapchains, &mut renderer);
        if let Some(period) = headset.display_period() {
            game_pacer.set_period(period);
        } else if let Some((_, negotiated, _)) = &encoder {
            game_pacer.set_period(Duration::from_secs_f64(1.0 / f64::from(negotiated.fps.max(1.0))));
        }
        // While a game runs its frames set the pace. Otherwise the display lock plans the frame,
        // when the link has one: the frame starts at a time that makes it reach the headset's
        // display on its grid. Without a plan the headset's vsync sets the pace.
        // A plan holds while its start lies ahead: a pose that arrives meanwhile wakes the loop,
        // and the loop goes on waiting for the same start. A plan whose start passed without a
        // frame is made again.
        let unseen_throttle = control.is_unseen()
            && !game.connected
            && !game.holds_picture()
            && test_bitrate::fixed_mbps().is_none();
        let planned = if game.holds_picture() || unseen_throttle {
            pending_plan = None;
            None
        } else {
            match pending_plan {
                Some((plan, start_at)) if Instant::now() < start_at => Some(headset::FramePlan {
                    start_in: start_at - Instant::now(),
                    ..plan
                }),
                _ => {
                    let plan = headset.frame_plan();
                    pending_plan = plan.map(|plan| (plan, Instant::now() + plan.start_in));
                    plan
                }
            }
        };
        let planned_at = Instant::now();
        let wait = if game.holds_picture() {
            GAME_IDLE
        } else if unseen_throttle {
            UNSEEN_SCENE_INTERVAL.saturating_sub(last_frame_sent.elapsed()).min(GAME_IDLE)
        } else if let Some(plan) = &planned {
            plan.start_in.saturating_sub(START_SPIN)
        } else {
            headset.until_next_vsync().unwrap_or(Duration::from_millis(5))
        };
        let mut game_frame = None;
        // How long before its planned start a planned frame began, at the arrival of a pose
        let mut early = Duration::ZERO;
        match game_events.recv_timeout(wait) {
            Ok(event) => {
                let was_game_connected = game.connected;
                let mut pose = false;
                let mut next = Some(event);
                while let Some(event) = next {
                    match event {
                        GameEvent::HeadPose => pose = true,
                        event => {
                            let flush_cache = matches!(
                                event,
                                GameEvent::Connected { .. }
                                    | GameEvent::SwapchainGone { .. }
                                    | GameEvent::Disconnected
                            );
                            if matches!(event, GameEvent::Connected { .. } | GameEvent::Disconnected) {
                                game_pacer.reset();
                            }
                            game.apply(event, &mut game_frame, &link, &sizes, &mut dropped);
                            if flush_cache {
                                renderer.flush_texture_cache();
                            }
                        }
                    }
                    next = game_events.try_recv().ok();
                }
                if was_game_connected && !game.connected {
                    let _ = headset.take_link_window();
                    tick_sent = 0;
                    let queued = queue.take_counts();
                    (send_dropped, send_most) = (send_dropped + queued.dropped, send_most.max(queued.most));
                    tick_at = Instant::now();
                    if std::mem::take(&mut unseen_before_game) && test_bitrate::fixed_mbps().is_none() {
                        let eac = matches!(encoder.as_ref(), Some((ActiveEncoder::Eac(_), ..)));
                        if let Some(bitrate::Change::Unseen { from, to }) = control.enter_unseen() {
                            if eac {
                                info!("Eye stream (EAC): unseen idle (game ended)");
                            } else {
                                info!("Eye stream bitrate: {} -> {} Mbps (game ended)", from / 1_000_000, to / 1_000_000);
                                if to != bitrate {
                                    bitrate = to;
                                    new_bitrate = Some(to);
                                }
                            }
                        }
                        headset.clear_in_flight();
                        pending_plan = None;
                        last_frame_sent = Instant::now();
                    } else {
                        control.hold();
                    }
                }
                // Update the desktop-hiding flag at once. A turn without a rendered frame still
                // clears it when a game ends.
                shared.layer.game.store(game.hides_desktop(game_frame.is_some()), Ordering::Relaxed);
                // Without a game the host's own scene draws as soon as a pose arrives: waiting
                // for the next vsync would add up to a frame between the pose and the picture.
                // The pacer keeps it to the headset's refresh rate.
                // A planned frame starts at its planned time, or at the arrival of the pose that
                // it renders for when the next pose is not due before that time (see
                // `DisplayLock::starts_early`).
                let mut start_now = false;
                if let (Some(plan), true) = (&planned, game_frame.is_none()) {
                    if pose && headset.start_early(plan) {
                        early = plan.start_in.saturating_sub(planned_at.elapsed());
                        start_now = true;
                    } else {
                        continue;
                    }
                }
                if !start_now && game_frame.is_none() && (game.holds_picture() || !pose || !pacer.ready()) {
                    continue;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                shared.layer.game.store(game.hides_desktop(false), Ordering::Relaxed);
                // The plan holds the frame to the display's grid, so the pacer's budget does not
                // refuse it.
                if game.holds_picture() || (planned.is_none() && !pacer.ready()) {
                    continue;
                }
                // The wait ended early: the loop spins until the start
                if let Some(plan) = &planned {
                    while planned_at.elapsed() < plan.start_in {
                        std::hint::spin_loop();
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => thread::sleep(wait),
        }
        // A frame that began at the arrival of a pose started before its plan: its need counts from
        // there. A game frame is never a planned host-scene frame.
        let planned = if game_frame.is_some() {
            None
        } else {
            planned.map(|plan| headset::FramePlan {
                start: plan.start.saturating_sub(early.as_nanos() as u64),
                ..plan
            })
        };
        let give_back = |frame: &Option<GameFrame>| {
            if let Some(f) = frame {
                link.frame_consumed(f.number);
            }
        };

        let Some(stream) = shared.stream.lock().unwrap().clone() else {
            give_back(&game_frame);
            game_pacer.reset();
            unseen_before_game = false;
            pending_plan = None;
            if encoder.take().is_some() {
                renderer.flush_texture_cache();
            }
            // Without a headset nobody sees the desktop. A running capture would make WindowServer
            // work on every change of the screen (issue #118): it ran from the host's start until
            // the first headset came.
            if let Some(c) = capture.as_ref().filter(|c| c.set_running(false)) {
                renderer.flush_texture_cache();
                info!("Desktop: no headset streams, so the capture of display {} stops", c.display_id);
            }
            continue;
        };
        // The stats line at the end of the loop comes only after a frame that went out. A stream
        // whose frames stopped (no new pose, no free buffer, a busy encoder) gets a line too, with
        // the frames of its window and the reasons. The cranvr app starts a new host when such
        // lines or the silence of a stuck loop last 15 s (issue #148). A stream that only waits for
        // the headset's poses says so: the host is alive, and a new host would get no pose either
        // (issue #234).
        if since.elapsed() >= NO_FRAME_STATS {
            let secs = since.elapsed().as_secs_f64();
            info!(
                "The stream sent {count} frames in {secs:.0} s and none in its last second; skipped: {no_sample} no new pose, {no_buffer} no buffer, {busy} encoder busy, {missing} unknown images"
            );
            let hevc = !matches!(encoder.as_ref(), Some((ActiveEncoder::Eac(_), ..)));
            status::emit(json!({
                "type": "stats", "fps": count as f64 / secs, "game_frames": game_count, "render_ms": 0.0, "render_gpu_ms": 0.0, "encode_ms": 0.0,
                "mbps": hevc.then_some(bitrate / 1_000_000), "mbps_set": hevc.then_some(mbps), "audio_s": 0.0, "latency": null, "stopped": true,
                "waits_for_pose": waits_for_pose(no_sample, no_buffer, busy, missing),
            }));
            (count, game_count, gpu_ms, gpu_exec_ms, since) = (0, 0, 0.0, 0.0, Instant::now());
            (no_sample, no_buffer, busy, dropped, paced, missing) = (0, 0, 0, 0, 0, 0);
            (send_dropped, send_most) = (0, 0);
            encoded_frames.store(0, Ordering::Relaxed);
            encoder_time_us.store(0, Ordering::Relaxed);
            encode_times.lock().unwrap().clear();
            encoded_bytes.store(0, Ordering::Relaxed);
        }
        if encoder.as_ref().is_none_or(|(_, n, _)| *n != stream) {
            if encoder.take().is_some() {
                renderer.flush_texture_cache();
            }
            let foveation = stream
                .foveated
                .then(|| Foveation::new([stream.eye_width, stream.eye_height], &stream.foveation));
            let (eye_w, eye_h) = foveation.map_or((stream.eye_width, stream.eye_height), |f| (f.optimized[0], f.optimized[1]));
            let start = bitrate::start_for(ceiling, headset.link_is_cable().unwrap_or(false), stream.fps);
            control = bitrate::Control::new(ceiling, start, stream.fps);
            bitrate = test_bitrate::fixed_mbps().map_or(control.target(), |m| m * 1_000_000);
            new_bitrate = None;
            tick_at = Instant::now();
            let (effective_strict, want_ltr) = ltr::eye_stream_ltr_mode(
                strict_rate,
                headset.media_is_udp().unwrap_or(false),
                eye_w,
                eye_h,
            );
            let slice_count = if stream.codec == Codec::Eac { 1 } else { usize::from(stream.slices.clamp(1, 2)) };
            time_line = TimeLine::new(stream.fps);
            encoder = if stream.codec == Codec::Eac {
                let hybrid_ncm = headset.datagrams_are_udp().unwrap_or(false);
                match eac::EacEncoder::new(&renderer, eye_w * 2, eye_h, stream.full_range, hybrid_ncm, stream.fps) {
                    Ok(eac_enc) => {
                        let fov_tag = if foveation.is_some() { " (foveated)" } else { "" };
                        let link_tag = if hybrid_ncm { "hybrid USB 3" } else { "TCP" };
                        info!("Encoder: EAC-NV12 11-bit {}x{} at {} Hz ({link_tag}){fov_tag}", eye_w * 2, eye_h, stream.fps);
                        pacer.set_fps(stream.fps);
                        game_pacer.set_period(
                            headset
                                .display_period()
                                .unwrap_or_else(|| Duration::from_secs_f64(1.0 / f64::from(stream.fps.max(1.0)))),
                        );
                        game_pacer.reset();
                        Some((ActiveEncoder::Eac(Box::new(eac_enc)), stream.clone(), foveation))
                    }
                    Err(e) => {
                        error!("EAC encoder: {e}");
                        thread::sleep(Duration::from_secs(1));
                        None
                    }
                }
            } else {
                info!("Eye stream: {} Mbps of the {mbps} Mbps set", bitrate / 1_000_000);
                let slice_size = if slice_count == 2 {
                    [eye_w, eye_h]
                } else {
                    [eye_w * 2, eye_h]
                };
                let slice_bitrate = bitrate / slice_count as u64;
                let mut config = eye_encoder_config(
                    slice_size,
                    stream.fps,
                    stream.full_range,
                    slice_bitrate,
                    effective_strict,
                );
                config.bit_depth = if ten_bit { cranvr_vt::BitDepth::Ten } else { cranvr_vt::BitDepth::Eight };
                let mut created = Vec::with_capacity(slice_count);
                let mut err = None;
                for slice in 0..slice_count {
                    let deliver = Arc::clone(&output);
                    let slice_u8 = slice as u8;
                    let res = if want_ltr {
                        Encoder::with_ltr_output(&config, move |frame| deliver(slice_u8, frame))
                    } else {
                        Encoder::with_output(&config, move |frame| deliver(slice_u8, frame))
                    };
                    match res {
                        Ok(e) => created.push(Arc::new(e)),
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                match err {
                    None => {
                        let mut flags = Vec::new();
                        if foveation.is_some() {
                            flags.push("foveated");
                        }
                        if slice_count > 1 {
                            flags.push("2 slices");
                        }
                        if created.iter().all(|e| e.ltr_enabled()) {
                            flags.push("LTR");
                        }
                        let suffix = if flags.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", flags.join(", "))
                        };
                        info!(
                            "Encoder: HEVC {}x{}x{slice_count} at {} Hz{suffix}",
                            config.width, config.height, config.fps
                        );
                        pacer.set_fps(stream.fps);
                        game_pacer.set_period(
                            headset
                                .display_period()
                                .unwrap_or_else(|| Duration::from_secs_f64(1.0 / f64::from(stream.fps.max(1.0)))),
                        );
                        game_pacer.reset();
                        Some((ActiveEncoder::Hevc(created), stream.clone(), foveation))
                    }
                    Some(e) => {
                        error!("Encoder: {e}");
                        thread::sleep(Duration::from_secs(1));
                        None
                    }
                }
            };
            shared.force_idr.store(true, Ordering::Relaxed);
        }
        let Some((active_enc, _, foveation)) = &mut encoder else {
            give_back(&game_frame);
            continue;
        };
        let (eye_w, eye_h) = foveation.map_or((stream.eye_width, stream.eye_height), |f| (f.optimized[0], f.optimized[1]));
        let views = *shared.views.lock().unwrap();

        let sample = match &game_frame {
            Some(f) => {
                game.last_frame = Some(Instant::now());
                f.tracking_ns
            }
            None => shared.latest_sample_ns.load(Ordering::Relaxed),
        };
        // A planned frame that cannot go out waits a moment, so the loop does not spin
        let retry_later = || {
            if planned.is_some() {
                thread::sleep(Duration::from_micros(500));
            }
        };
        // The client shows each frame for its own tracking sample, so a sample is sent once. Two
        // frames are the exception. A planned frame's start does not wait for a pose: when no
        // newer pose came, it renders again for the same sample, with the pose moved on to the
        // new target. A game's frame comes when the game finishes it. A game that runs near the
        // rate of the poses finishes two frames for one pose now and then, and the second has new
        // content. Dropping it wasted a frame (a fifth of the game's frames in a test with Beat
        // Saber on a loaded Mac) that the headset would show one point later.
        // The frame needs a number of its own, because the notes, the encoder and the headset's
        // reports find a frame by it. The number is the sample's time plus the count of repeats.
        // The pose lookup takes the sample for the nearest one.
        let repeat = (planned.is_some() || (game_frame.is_some() && headset.repeats_samples()))
            && sample != 0
            && sample == last_sample
            && repeats < MAX_REPEATS;
        // An app without the input focus gets no pictures, and its tracking does not come. The game
        // keeps running: its frames go back at once, as the frames of a stream that is not wanted.
        let paused = shared.paused.load(Ordering::Relaxed);
        // The bitrate's control learns nothing from a pause. Its first second after the pause would
        // hold the frames from before it and the reports of frames that the headset never showed,
        // so the control starts its next second fresh and holds as at a start. The target stays: the
        // link did not change.
        if was_paused && !paused {
            if headset.take_link_window().is_some_and(|w| w.first) {
                control = bitrate::Control::new(ceiling, bitrate::start_for(ceiling, headset.link_is_cable().unwrap_or(false), stream.fps), stream.fps);
                unseen_before_game = false;
            }
            headset.clear_in_flight();
            pending_plan = None;
            control.hold();
            tick_sent = 0;
            queue.take_counts();
            tick_at = Instant::now();
        }
        if was_paused && !paused && game.connected {
            // A game that waits for the headset's poses sends no frame during the pause. It counts as
            // running when the focus returns, so the loop does not draw its own scene for the frames
            // that the game still owes.
            game.last_frame = Some(Instant::now());
            game_pacer.reset();
        }
        was_paused = paused;
        if paused {
            give_back(&game_frame);
            game_pacer.reset();
            paused_frames += 1;
            if capture.as_ref().is_some_and(|c| c.set_running(false)) {
                renderer.flush_texture_cache();
            }
            // The stats block below runs only for a frame that went out. The cranvr app keeps the last
            // numbers that it heard, so a pause says so: no frames, nothing sent.
            if since.elapsed() >= Duration::from_secs(5) {
                info!("Headset focus: the stream is paused. No frame went out in {:.0} s", since.elapsed().as_secs_f64());
                let hevc = !matches!(encoder.as_ref(), Some((ActiveEncoder::Eac(_), ..)));
                status::emit(json!({
                    "type": "stats", "fps": 0.0, "game_frames": 0, "render_ms": 0.0, "render_gpu_ms": 0.0, "encode_ms": 0.0,
                    "mbps": hevc.then_some(bitrate / 1_000_000), "mbps_set": hevc.then_some(mbps), "audio_s": 0.0, "latency": null, "paused": true,
                }));
                (count, game_count, gpu_ms, gpu_exec_ms, since) = (0, 0, 0.0, 0.0, Instant::now());
                encoded_frames.store(0, Ordering::Relaxed);
                encoder_time_us.store(0, Ordering::Relaxed);
                encode_times.lock().unwrap().clear();
                encoded_bytes.store(0, Ordering::Relaxed);
                paused_frames = 0;
            }
            // Nothing is due until the focus returns: the loop turns slowly
            thread::sleep(PAUSED_TURN);
            continue;
        }
        // Wake the bitrate controller immediately when a game starts while the headset was in passthrough.
        if (game.connected || game_frame.is_some()) && test_bitrate::fixed_mbps().is_none() {
            let eac = matches!(active_enc, ActiveEncoder::Eac(_));
            if let Some(bitrate::Change::Seen { from, to }) = control.wake_if_unseen() {
                unseen_before_game = true;
                headset.clear_in_flight();
                pending_plan = None;
                let _ = headset.take_link_window();
                tick_sent = 0;
                tick_at = Instant::now();
                if eac {
                    info!("Eye stream (EAC): active (game started)");
                } else {
                    info!("Eye stream bitrate: {} -> {} Mbps (game active)", from / 1_000_000, to / 1_000_000);
                    if to != bitrate {
                        bitrate = to;
                        new_bitrate = Some(to);
                    }
                }
            }
        }
        // Skip invisible eye renders and encodes between 2 Hz probes while in passthrough with no game.
        if control.is_unseen()
            && !game.connected
            && game_frame.is_none()
            && !game.holds_picture()
            && !shared.force_idr.load(Ordering::Relaxed)
            && test_bitrate::fixed_mbps().is_none()
            && last_frame_sent.elapsed() < UNSEEN_SCENE_INTERVAL
        {
            if capture.as_ref().is_some_and(|c| c.set_running(false)) {
                renderer.flush_texture_cache();
            }
            continue;
        }
        if sample == 0 || (sample == last_sample && !repeat) {
            give_back(&game_frame);
            no_sample += 1;
            retry_later();
            continue;
        }
        // Drop excess game burst frames immediately before encode without stalling `frame_consumed`,
        // keeping sustained output locked to the headset's real display cadence with 0 ms added hold.
        if game_frame.is_some() && !game_pacer.ready() {
            give_back(&game_frame);
            dropped += 1;
            paced += 1;
            continue;
        }
        let sample_id = if repeat { sample + repeats + 1 } else { sample };
        let is_eac = matches!(active_enc, ActiveEncoder::Eac(_));
        let slice_count = match &*active_enc {
            ActiveEncoder::Hevc(encs) => encs.len(),
            ActiveEncoder::Eac(_) => 1,
        };
        let mut buffers: [Option<cranvr_vt::PixelBuffer>; 2] = [None, None];
        match &*active_enc {
            ActiveEncoder::Hevc(encs) => {
                if encs.iter().any(|enc| enc.in_flight() >= MAX_IN_FLIGHT) {
                    give_back(&game_frame);
                    busy += 1;
                    retry_later();
                    continue;
                }
                let mut acquired = 0usize;
                for (slot, enc) in buffers.iter_mut().zip(encs.iter()) {
                    let Some(buffer) = enc.pixel_buffer() else {
                        break;
                    };
                    *slot = Some(buffer);
                    acquired += 1;
                }
                if acquired != slice_count {
                    give_back(&game_frame);
                    no_buffer += 1;
                    retry_later();
                    continue;
                }
            }
            ActiveEncoder::Eac(_) => {
                // Skip before touching the GPU XOR reference if the previous EAC frame still waits on TCP.
                if queue.len() >= 1 {
                    give_back(&game_frame);
                    busy += 1;
                    retry_later();
                    continue;
                }
            }
        }
        // Spend the game cadence slot at admission (before GPU compose) so compose time cannot be
        // clipped against CAP and distort the inter-frame budget.
        if game_frame.is_some() {
            game_pacer.spend();
        }
        if let Some(plan) = &planned {
            // The time that the wait took beyond the plan's start
            headset.frame_started(plan.target, planned_at.elapsed().saturating_sub(plan.start_in));
            // The plan is used up, also when the frame began before its start
            pending_plan = None;
        }
        // The pose of a device for this frame: at the plan's target when the frame follows a plan
        let motion_of = |device: Device| match &planned {
            Some(plan) => headset.motion_at(device, sample, plan.target),
            None => headset.motion(device, sample),
        };
        let aim_of = |device: Device| match &planned {
            Some(plan) => headset.aim_motion_at(device, sample, plan.target),
            None => headset.aim_motion(device, sample),
        };
        let gpu_start = Instant::now();

        // A connected game hides the desktop, also while it loads and sends no frames
        let game_active = game.hides_desktop(game_frame.is_some());
        shared.layer.game.store(game_active, Ordering::Relaxed);
        mac_capture.set_game_running(game_frame.is_some() || game.holds_picture());
        // The eye stream needs the desktop capture only without a game and without the layer
        if let Some(c) = &capture {
            let want = !game.connected && game_frame.is_none() && !shared.layer.active.load(Ordering::Relaxed);
            if c.set_running(want) && !want {
                renderer.flush_texture_cache();
            }
        }
        game.skybox.sync(&game.swapchains, &mut renderer);

        // Prepare shared render inputs before slicing so slice 0 can enter VideoToolbox while
        // the Metal GPU draws slice 1.
        enum RenderPlan<'a> {
            Game {
                left: &'a PixelBuffer,
                right: &'a PixelBuffer,
                params: ComposeParams,
                number: u64,
            },
            Skybox(Params),
            Scene(Params),
        }
        let render_plan = match &game_frame {
            Some(frame) => {
                game.skybox.on_game_frame();
                let images = (
                    game.swapchains.image(&frame.views[0]),
                    game.swapchains.image(&frame.views[1]),
                );
                match images {
                    (Some(left), Some(right)) => {
                        watch_eyes(&mut game.eye_watch, game.program.as_deref(), &game.name, frame, left, right);
                        mac_capture.on_game_eye(left, frame.views[0].rect);
                        let mut params = ComposeParams {
                            fov: views.fov,
                            eye_w,
                            eye_h,
                            full_range: stream.full_range as u32,
                            ..Default::default()
                        };
                        for (e, (view, image)) in frame.views.iter().zip([left, right]).enumerate() {
                            let (w, h) = (image.width() as f32, image.height() as f32);
                            let r = view.rect;
                            params.src_fov[e] = view.fov_tan;
                            params.src_rect[e] = [r[0] as f32 / w, r[1] as f32 / h, r[2] as f32 / w, r[3] as f32 / h];
                        }
                        params.set_foveation(foveation.as_ref());
                        Some(RenderPlan::Game {
                            left,
                            right,
                            params,
                            number: frame.number,
                        })
                    }
                    _ => {
                        link.frame_consumed(frame.number);
                        missing += 1;
                        None
                    }
                }
            }
            None => {
                let mut params = Params {
                    fov: views.fov,
                    head_q: [0.0, 0.0, 0.0, 1.0],
                    head_p: [0.0, 1.6, 0.0, 0.0],
                    eye_q: views.eye_q,
                    eye_p: views.eye_p,
                    eye_w,
                    eye_h,
                    full_range: stream.full_range as u32,
                    ..Default::default()
                };
                params.set_foveation(foveation.as_ref());
                let head = motion_of(Device::Head);
                if let Some(head) = &head {
                    params.head_q = head.pose.orientation.to_array();
                    let p = head.pose.position;
                    params.head_p = [p.x, p.y, p.z, 0.0];
                }
                if game.connected && renderer.has_skybox() {
                    Some(RenderPlan::Skybox(params))
                } else {
                let mut right_ray = None;
                // cranvr's Quest app draws the controllers itself while it shows the layer
                let layer = shared.layer.active.load(Ordering::Relaxed);
                for (i, device) in [Device::LeftHand, Device::RightHand].into_iter().enumerate() {
                    if let Some(hand) = motion_of(device) {
                        let p = hand.pose.position;
                        if !layer {
                            params.ctl[i] = [p.x, p.y, p.z, 1.0];
                        }
                        if i == 1 {
                            // A headset that reports an aim pose says where the controller points.
                            // Otherwise the ray tilts down from the grip pose.
                            right_ray = Some(match aim_of(device) {
                                Some(aim) => desktop::aim_ray(&aim.pose),
                                None => desktop::pointing_ray(&hand.pose, desktop_options.pointer_pitch),
                            });
                        }
                    }
                }
                if let (Some(capture), Some(pointer), false) = (&capture, &mut pointer, game.connected) {
                    params.scene = 1;
                    let recenter = std::mem::replace(&mut shared.inputs.lock().unwrap().recenter, false);
                    let input = *shared.inputs.lock().unwrap();
                    if let Some(head) = &head {
                        if screen.is_none() || recenter {
                            screen = Some(if desktop_options.screen_in_view {
                                desktop::Screen::in_view_of(&head.pose, capture.aspect)
                            } else {
                                desktop::Screen::in_front_of(&head.pose, capture.aspect)
                            });
                        }
                    }
                    // cranvr's Quest app places the panels itself, finds where the controller
                    // points and tells the layer link: the eye stream leaves the screen out
                    if let (Some(s), false) = (screen, layer) {
                        params.screen = s.to_params();
                        let hit = right_ray.and_then(|(origin, direction)| s.hit(origin, direction));
                        pointer.update(hit, input.right_trigger, input.right_stick_y);
                    }
                    if let Some((seq, image)) = capture.latest() {
                        if seq != desktop_seq {
                            match renderer.set_desktop(&image) {
                                Ok(true) => desktop_seq = seq,
                                Ok(false) => {}
                                Err(e) => error!("Desktop: {e}"),
                            }
                        }
                    }
                }
                Some(RenderPlan::Scene(params))
                }
            }
        };
        let Some(render_plan) = render_plan else {
            continue;
        };

        // Once a second the bitrate's control reads what the headset reported. A new session with the
        // same stream keeps the encoder and starts the control again.
        if tick_at.elapsed() >= bitrate::TICK {
            tick_at = Instant::now();
            let window = headset.take_link_window();
            // A test that fixes the bitrate holds the control at its start, so the control starts
            // anew when the test lets go
            let fixed = test_bitrate::fixed_mbps();
            if let Some(w) = window.filter(|w| w.first || fixed.is_some()) {
                control = bitrate::Control::new(ceiling, bitrate::start_for(ceiling, w.cable, stream.fps), stream.fps);
                unseen_before_game = false;
            }
            let sent = std::mem::take(&mut tick_sent);
            let queued = queue.take_counts();
            (send_dropped, send_most) = (send_dropped + queued.dropped, send_most.max(queued.most));
            let change = window.filter(|_| fixed.is_none()).and_then(|w| {
                let second = bitrate::Second {
                    frames: w.frames,
                    missed: w.missed(),
                    sent,
                    dropped: queued.dropped,
                    network_ms: w.network_ms / f64::from(w.network_frames.max(1)),
                };
                if is_eac {
                    control.tick_visibility(Some(second))
                } else {
                    control.tick(Some(second))
                }
            });
            if matches!(change, Some(bitrate::Change::Unseen { .. } | bitrate::Change::Seen { .. })) {
                headset.clear_in_flight();
                pending_plan = None;
                if is_eac {
                    info!(
                        "Eye stream (EAC): {}",
                        if control.is_unseen() {
                            "headset shows no stream; throttling idle renders"
                        } else {
                            "headset shows the stream again"
                        }
                    );
                }
            }
            if !is_eac {
                let wanted = fixed.map_or(control.target(), |m| m * 1_000_000);
                if let Some(w) = window.filter(|_| change.is_some() || test_bitrate::active()) {
                    info!("{}", bitrate::describe(&w, sent, queued, change, wanted));
                }
                if wanted != bitrate {
                    bitrate = wanted;
                    new_bitrate = Some(wanted);
                }
            }
        }
        let idr = shared.force_idr.swap(false, Ordering::Relaxed);
        let ltr_enabled = match &*active_enc {
            ActiveEncoder::Hevc(encs) => encs.iter().all(|e| e.ltr_enabled()),
            ActiveEncoder::Eac(_) => false,
        };
        let ltr_refresh =
            !idr && ltr_enabled && shared.force_ltr_refresh.swap(false, Ordering::Relaxed);
        let eye_poses = if headset.wants_eye_poses() {
            match game_frame.as_ref().and_then(|frame| Some([frame.views[0].pose?, frame.views[1].pose?])) {
                Some(poses) => poses,
                None => {
                    let head = motion_of(Device::Head).map(|m| m.pose).unwrap_or_default();
                    headset::eye_poses(&head, views.eye_q, views.eye_p)
                }
            }
        } else {
            Default::default()
        };
        let rects = if slice_count == 2 {
            vec![[0, 0, eye_w, eye_h], [eye_w, 0, eye_w, eye_h]]
        } else {
            vec![[0, 0, eye_w * 2, eye_h]]
        };
        let wire_frame = (slice_count > 1).then(|| headset.next_frame_index());
        let presentation = time_line.at(Instant::now());
        let slice_bitrate = new_bitrate.take().map(|b| b / slice_count as u64);
        FrameNote::push(
            &notes,
            FrameNote {
                sample: sample_id,
                eye_poses,
                rects,
                plan: planned,
                wire_frame,
                remaining: slice_count as u8,
            },
        );

        let mut submitted_slices = 0usize;
        let mut frame_gpu_s = 0.0f64;
        let mut frame_wall_ms = None;
        let mut render_ok = true;
        // Commit all slice command buffers before waiting so two-slice GPUs run both eyes back to back.
        let mut pending: [Option<render::PendingDispatch>; 2] = [None, None];
        match active_enc {
            ActiveEncoder::Eac(eac_enc) => {
                let source = match &render_plan {
                    RenderPlan::Game { left, right, params, .. } => eac::EacSource::Game { left, right, params: *params },
                    RenderPlan::Skybox(params) => eac::EacSource::Skybox(*params),
                    RenderPlan::Scene(params) => eac::EacSource::Scene(*params),
                };
                match eac_enc.encode(&mut renderer, source, idr) {
                    Ok(out) => {
                        if let Some(line) = gpu_health.drew(out.wall_s * 1000.0, out.gpu_s * 1000.0, Instant::now()) {
                            warn!("{line}");
                        }
                        frame_gpu_s = out.gpu_s;
                        frame_wall_ms = Some(out.wall_s * 1000.0);
                        let encoded = EncodedFrame {
                            timestamp_ns: sample_id,
                            is_idr: out.key,
                            is_ltr_refresh: false,
                            ltr_token: None,
                            config_nals: out.key.then(|| vec![1]),
                            data: out.bytes,
                            encode_time: out.pack_time,
                        };
                        output(0, encoded);
                        submitted_slices = 1;
                    }
                    Err(RenderError::Setup(e)) => {
                        error!("EAC render: {e}");
                        eac_enc.force_key();
                        render_ok = false;
                    }
                    Err(RenderError::Gpu(e)) => {
                        let (verdict, line) = gpu_health.failed(&e, Instant::now());
                        if let Some(line) = line {
                            error!("{line}");
                        }
                        match verdict {
                            gpu_health::Verdict::Continue => {}
                            gpu_health::Verdict::NewQueues => {
                                warn!("Render: macOS ignores the GPU work of this host; the host tries new command queues");
                                if let Err(e) = renderer.renew_queues() {
                                    end_for_gpu(&format!("no new command queue: {e}"));
                                }
                                desktop_seq = 0;
                            }
                            gpu_health::Verdict::Exit(reason) => end_for_gpu(&reason),
                        }
                        eac_enc.force_key();
                        render_ok = false;
                    }
                }
            }
            ActiveEncoder::Hevc(encs) => {
        for (slice_idx, slot) in pending.iter_mut().take(slice_count).enumerate() {
            let buffer = buffers[slice_idx].as_ref().expect("acquired slice buffer");
            let started = match &render_plan {
                RenderPlan::Game { left, right, params, .. } => {
                    let mut p = *params;
                    p.eye_offset = slice_idx as u32;
                    p.flip_y = u32::from(stream.flip_y);
                    renderer.begin_compose(buffer, left, right, &p)
                }
                RenderPlan::Skybox(params) => {
                    let mut p = *params;
                    p.eye_offset = slice_idx as u32;
                    p.flip_y = u32::from(stream.flip_y);
                    game.skybox.begin_draw(&mut renderer, buffer, &p)
                }
                RenderPlan::Scene(params) => {
                    let mut p = *params;
                    p.eye_offset = slice_idx as u32;
                    p.flip_y = u32::from(stream.flip_y);
                    renderer.begin_render(buffer, &p)
                }
            };
            match started {
                Ok(dispatch) => *slot = Some(dispatch),
                Err(RenderError::Setup(e)) => {
                    error!("Render: {e}");
                    render_ok = false;
                    break;
                }
                Err(RenderError::Gpu(e)) => {
                    error!("Render: {e}");
                    render_ok = false;
                    break;
                }
            }
        }
        if render_ok {
            for (slice_idx, enc) in encs.iter().enumerate() {
                let Some(dispatch) = pending[slice_idx].take() else {
                    render_ok = false;
                    break;
                };
                let buffer = buffers[slice_idx].take().expect("acquired slice buffer");
                match renderer.finish(dispatch) {
                    Ok(()) => {
                        if let RenderPlan::Skybox(params) = &render_plan {
                            let mut p = *params;
                            p.eye_offset = slice_idx as u32;
                            game.skybox.after_draw(&buffer, &p, stream.full_range);
                        }
                        if slice_idx == 0 && game_frame.is_none() {
                            mac_capture.on_rendered_eyes(&buffer, eye_w, eye_h, stream.full_range, stream.flip_y);
                        }
                        if let Some(line) = gpu_health.drew(
                            renderer.last_wall_s * 1000.0,
                            renderer.last_gpu_s * 1000.0,
                            Instant::now(),
                        ) {
                            warn!("{line}");
                        }
                        frame_gpu_s += renderer.last_gpu_s;
                    }
                    Err(RenderError::Setup(e)) => {
                        error!("Render: {e}");
                        render_ok = false;
                        break;
                    }
                    Err(RenderError::Gpu(e)) => {
                        let (verdict, line) = gpu_health.failed(&e, Instant::now());
                        if let Some(line) = line {
                            error!("{line}");
                        }
                        match verdict {
                            gpu_health::Verdict::Continue => {}
                            gpu_health::Verdict::NewQueues => {
                                warn!("Render: macOS ignores the GPU work of this host; the host tries new command queues");
                                if let Err(e) = renderer.renew_queues() {
                                    end_for_gpu(&format!("no new command queue: {e}"));
                                }
                                // A desktop copy may have failed while macOS ignored the host: the next
                                // frame copies the newest capture again
                                desktop_seq = 0;
                            }
                            gpu_health::Verdict::Exit(reason) => end_for_gpu(&reason),
                        }
                        render_ok = false;
                        break;
                    }
                }
                let acknowledged_ltr_tokens = if ltr_enabled {
                    headset.take_ltr_acks_for(slice_idx)
                } else {
                    Vec::new()
                };
                let job = EncodeJob {
                    encoder: Arc::clone(enc),
                    buffer,
                    presentation,
                    sample: sample_id,
                    idr,
                    ltr_refresh,
                    acknowledged_ltr_tokens,
                    bitrate: slice_bitrate,
                };
                match jobs[slice_idx].try_send(job) {
                    Ok(()) => submitted_slices += 1,
                    Err(mpsc::TrySendError::Full(job)) => {
                        busy += 1;
                        if job.idr {
                            shared.force_idr.store(true, Ordering::Relaxed);
                        } else if job.ltr_refresh {
                            shared.force_ltr_refresh.store(true, Ordering::Relaxed);
                        }
                        if let Some(b) = job.bitrate {
                            new_bitrate = Some(b * slice_count as u64);
                        }
                        render_ok = false;
                        break;
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => return,
                }
            }
        }
            }
        }
        // Dropping any remaining dispatch waits for the GPU before releasing swapchain images.
        drop(pending);
        if let RenderPlan::Game { number, .. } = render_plan {
            // compose() waited for the GPU on all slices, so the game may draw into these images again
            link.frame_consumed(number);
        }
        if !render_ok || submitted_slices != slice_count {
            if submitted_slices == 0 {
                FrameNote::cancel(&notes, sample_id);
            } else {
                // Partial slice submission: request IDR on the next frame so both eye decoders resync
                shared.force_idr.store(true, Ordering::Relaxed);
            }
            continue;
        }
        gpu_ms += frame_wall_ms.unwrap_or_else(|| gpu_start.elapsed().as_secs_f64() * 1000.0);
        gpu_exec_ms += frame_gpu_s * 1000.0;
        repeats = if repeat { repeats + 1 } else { 0 };
        last_sample = sample;
        if game_frame.is_none() {
            pacer.spend();
        }
        headset.frame_submitted(sample_id);
        count += 1;
        tick_sent += 1;
        last_frame_sent = Instant::now();
        game_count += game_frame.is_some() as u32;

        if since.elapsed() >= Duration::from_secs(5) {
            if capture.is_some() {
                info!(
                    "Desktop: {} captures shown, copy GPU {:.2} ms each",
                    renderer.uploads,
                    renderer.upload_gpu_s * 1000.0 / renderer.uploads.max(1) as f64
                );
                (renderer.uploads, renderer.upload_gpu_s) = (0, 0.0);
            }
            let secs = since.elapsed().as_secs_f64();
            let n = count.max(1) as f64;
            let encoded = encoded_frames.swap(0, Ordering::Relaxed).max(1) as f64;
            let encode_ms = encoder_time_us.swap(0, Ordering::Relaxed) as f64 / 1000.0 / encoded;
            let encode_p95_ms = {
                let mut times = encode_times.lock().unwrap();
                times.sort_unstable();
                let p95 = times.get((times.len() * 95 / 100).min(times.len().saturating_sub(1))).copied().unwrap_or(0);
                times.clear();
                f64::from(p95) / 1000.0
            };
            let sent_mbps = encoded_bytes.swap(0, Ordering::Relaxed) as f64 * 8.0 / secs / 1e6;
            let latency = headset.take_stats();
            if let Some(l) = &latency {
                info!("Headset latency (ms, average of {} reports): {}", l["frames"], l);
            }
            let (audio_s, unreadable) = game_audio::take_counts();
            if unreadable > 0 {
                warn!("Game audio: {unreadable} buffers in a format the host cannot read");
            }
            let poses = pose_gaps::take(secs);
            let input = link.take_counts();
            if input.tracking.iter().any(|n| *n > 0) {
                info!(
                    "Game tracking: the game uses {}; {} hand, {} body, {} face and {} eye messages sent",
                    if input.requested.is_empty() { "none".to_string() } else { input.requested.names().join(", ") },
                    input.tracking[0],
                    input.tracking[1],
                    input.tracking[2],
                    input.tracking[3]
                );
            }
            if game.connected || input.buttons > 0 || input.haptics > 0 {
                // Where each hand is, and how far it moved in the window: a controller that lies still or that reports a pose at the
                // room's origin shows no travel
                let hand = |i: usize| {
                    let [x, y, z] = input.at_mm[i];
                    format!("at ({:.2}, {:.2}, {:.2}) m, moved {:.2} m", x as f32 / 1000.0, y as f32 / 1000.0, z as f32 / 1000.0, input.moved_mm[i] as f32 / 1000.0)
                };
                info!(
                    "Game input: {} left and {} right controller poses, {} and {} of them with an aim pose (tracked mask {:#b}), {} button and axis values, {} haptic pulses from the game; left hand {}; right hand {}",
                    input.poses[0], input.poses[1], input.aim_poses[0], input.aim_poses[1], input.mask, input.buttons, input.haptics, hand(0), hand(1)
                );
            }
            let layer_fps = shared.layer.frames.swap(0, Ordering::Relaxed) as f64 / secs;
            status::emit(json!({
                "type": "stats",
                "fps": count as f64 / secs,
                "pose_gap_ms": poses,
                "layer_fps": layer_fps,
                "game_frames": game_count,
                "render_ms": gpu_ms / n,
                "render_gpu_ms": gpu_exec_ms / n,
                "encode_ms": encode_ms,
                "encode_p95_ms": encode_p95_ms,
                "mbps": (!is_eac).then_some(bitrate / 1_000_000),
                "mbps_set": (!is_eac).then_some(mbps),
                "sent_mbps": sent_mbps,
                "send_dropped": send_dropped,
                "send_waited_most": send_most,
                "audio_s": audio_s,
                "latency": latency,
            }));
            let idle_note = if control.is_unseen() && !game.connected { ", unseen idle" } else { "" };
            let rate_note = if is_eac {
                format!("{sent_mbps:.1} Mbps (EAC)")
            } else {
                format!("{sent_mbps:.1} Mbps of {} Mbps target ({mbps} set)", bitrate / 1_000_000)
            };
            info!(
                "{:.1} fps ({game_count} game frames{idle_note}), render {:.2} ms (GPU {:.2} ms), encode {:.2} ms (p95 {encode_p95_ms:.2} ms), {rate_note}, skipped: {no_sample} no new pose, {paused_frames} loop turns while the headset's app had no focus, {no_buffer} no buffer, {busy} encoder busy, {dropped} game frames replaced ({paced} paced), {missing} unknown images; send queue: up to {send_most} frames waited, {send_dropped} dropped; desktop layer {layer_fps:.1} fps; poses {poses}",
                count as f64 / secs,
                gpu_ms / n,
                gpu_exec_ms / n,
                encode_ms
            );
            // A game below the headset's rate cost 10 to 18 ms in tests: the headset waits for frames and
            // its own loop slows down. The count starts 20 s after the game connects, past its
            // loading, and the warning needs three slow windows in a row.
            // The frames that the game delivered: a frame that comes without a new pose is not
            // encoded, and a smaller size would not change that
            let game_fps = std::mem::take(&mut game.delivered) as f64 / secs;
            let rate = stream.fps as f64;
            let pose_hz = poses["hz"].as_f64().filter(|&hz| hz > 0.0);
            let target_rate = pose_hz.map_or(rate, |hz| rate.min(hz));
            let loaded = game.since.is_some_and(|t| t.elapsed() > Duration::from_secs(20));
            slow_windows = if loaded && game.active() && game_fps < 0.95 * target_rate { slow_windows + 1 } else { 0 };
            if slow_windows % 12 == 3 {
                warn!(
                    "Game: {game_fps:.0} fps, below the headset's {rate:.0} Hz, which adds latency. Lower the game's anti-aliasing, or the game render size in cranvr's settings (--game-scale)."
                );
            }
            // The host decides on the game's size for its next start when the game disconnects
            if loaded && game.active() {
                game.run.push(game_fps, rate);
            }
            (count, game_count, gpu_ms, gpu_exec_ms, since) = (0, 0, 0.0, 0.0, Instant::now());
            (no_sample, no_buffer, busy, dropped, paced, missing, paused_frames) = (0, 0, 0, 0, 0, 0, 0);
            (send_dropped, send_most) = (0, 0);
        }
    }
}

#[cfg(test)]
#[path = "tests/eye_quality.rs"]
mod eye_quality;

#[cfg(test)]
#[path = "tests/foveation_levels.rs"]
mod foveation_levels;

#[cfg(test)]
#[path = "tests/main.rs"]
mod tests;
