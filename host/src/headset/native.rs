//! cranvr's own protocol behind the headset interface (see cranvr-proto). The host listens on a
//! TCP port. A cranvr client dials it. The two sides agree on a stream. After that this file:
//! - keeps the last tracking samples, so the frame loop can ask for the pose of a sample;
//! - estimates the offset between the headset's clock and the host's;
//! - turns the headset's frame timing reports into a display clock;
//! - sends each encoded slice with the render poses and the display time the host aims for. The
//!   display lock (`display_lock.rs`) plans each frame of the host's own scene for a point of the
//!   headset's display grid;
//! - sets the parity share of the media from the client's loss reports.
//!
//! One client connects at a time. A second one gets the reason `Busy`.
//!
//! A client that the host does not know waits for the user (see `pairing.rs`): the host holds its
//! connection, lists it in the status line and starts the session when the user allows it.
//! The host also answers the headsets' discovery queries (`cranvr_proto::discovery`).
//!
//! The desktop panel and the game sound are in `native/desktop.rs` and `native/audio.rs`.

pub mod audio;
pub mod desktop;
mod displays;
pub(crate) mod microphone;

use super::{
    display_lock::{DisplayLock, Report},
    Button, Device, Event, EventSource, FramePlan, Headset, LinkCaps, LinkWindow, OutFrame,
};
use crate::hand_mask::HandMask;
use crate::pose::{DeviceMotion, Fov as ViewFov, Pose as RoomPose, Quat, Vec3, ViewsConfig};
use crate::{
    missed_edges,
    pairing::{display_name, Pairings},
    runtime_link::Haptic,
    session::Negotiated,
    status,
};
use cranvr_common::{audio::AudioOutput, codec::StreamCodec, foveation::FoveationConfig};
use cranvr_common::inputs::*;
use cranvr_proto::{
    clock::{now_ns, ClockSync},
    discovery::{self, clean_name},
    eac::MIN_USB3_KBPS,
    fec::ParityController,
    identity::{fingerprint, format_code, from_hex, to_hex, Identity, KEY_LEN},
    link::{HostLink, HostListener, HostSide, Incoming, MediaMode, Pending},
    media::{FrameMeta, DEFAULT_SHARD_LEN},
    message::{
        buttons, is_panel_stream, negotiate, ClientCaptureCommand, ClientDatagram, ClientMsg,
        Focus, FrameTiming, GameScreen, HostDatagram, HostMsg, HostWishes, Input, InputHold,
        LossReport, MediaPlan, Ping, Pong, Recording, RejectReason, Screenshot, Tracking, Views as ProtoViews,
        UPDATE_HEADSET, UPDATE_MAC,
    },
    motion::extrapolate,
    tracking::{Features, Tracked},
    wire::{Codec, Error as ProtoError, Motion, Nanos, Pose as ProtoPose, Rect},
    PROTOCOL_VERSION,
};
use log::{debug, error, info, warn};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

/// What the host wants from native mode.
pub struct Config {
    pub port: u16,
    /// The host's own key. The host signs each handshake with it. Clients check it against the key
    /// that they paired with.
    pub identity: Identity,
    /// The headsets that the user paired. A client on this machine needs no pairing.
    pub pairings: Arc<Pairings>,
    /// The name of this Mac in the discovery answer and on the headset's panel
    pub name: String,
    /// The UDP port that answers discovery queries. `None` turns discovery off.
    pub discovery_port: Option<u16>,
    /// How long the host holds a client that it does not know for the user's answer
    pub approval_wait: Duration,
    /// Ask the user about a client on this machine as well. The USB link and a flat window of the
    /// client are on this machine and need no approval. Tests turn this on to reach the approval.
    pub approve_loopback: bool,
    /// Accept every client without a pairing (for tests)
    pub trust_all: bool,
    /// Listen on 127.0.0.1 alone with no listener for the USB network (`--loopback`, for tests)
    pub loopback: bool,
    /// Whether the host takes a link over a USB cable: the headset's USB network or `adb reverse`.
    /// The user turns it off with the Connection choice Wi-Fi. The host's preamble tells each client,
    /// and the host refuses a client that comes over the cable while it is off.
    pub cable: Arc<AtomicBool>,
    /// Send the media over TCP, as a USB link needs it
    pub tcp_media: bool,
    /// User choice for eye-stream codec (`auto`, `hevc`, or `eac`).
    pub codec: StreamCodec,
    /// Configured game render scale (`0.3..=1.25`); values above `1.0` raise foveated stream size.
    pub game_scale: f32,
    pub wishes: HostWishes,
    /// Plan the frames of the host's own scene for the headset's display grid
    pub display_lock: bool,
    /// The Mac's desktop as a panel in the client (see `desktop.rs`)
    pub desktop: desktop::Options,
    /// Send the Mac's sound (see `audio.rs`)
    pub audio: bool,
    /// The ring of the headset's microphone for games (see `microphone.rs`), or `None` for no
    /// microphone
    pub microphone: Option<std::path::PathBuf>,
}

/// The parity share with no loss. Five percent costs five packets on a frame of a hundred.
const PARITY_MIN: f32 = 0.05;
/// The highest parity share.
const PARITY_MAX: f32 = 0.5;
/// Tracking samples kept for `motion`. At 120 samples per second this is a second.
const HISTORY: usize = 128;
/// Without any packet from the client for this long the session ends while visible or focused.
const SILENCE: Duration = Duration::from_secs(5);
/// Without any packet from a visible session for this long, a new authenticated connection with
/// the same headset key replaces it immediately (for example when a USB cable drops out and the
/// headset fails over to Wi-Fi before `SILENCE` expires).
const SAME_KEY_SILENCE: Duration = Duration::from_secs(1);
/// While the headset app is hidden (headset asleep or another app open), Horizon OS may pause its
/// threads. Keep the paused zero-traffic session alive this long so waking resumes without a drop.
const HIDDEN_SILENCE: Duration = Duration::from_secs(60);
/// Pings per second at the start of a session, until the clock estimate has a few exchanges, and
/// after that.
const FAST_PING: Duration = Duration::from_millis(50);
const SLOW_PING: Duration = Duration::from_millis(200);
const FAST_PINGS: u32 = 20;
/// The display time that the host aims for lies this far after the frame should have arrived and
/// decoded.
const DISPLAY_MARGIN: Duration = Duration::from_millis(1);

struct Shared {
    events: mpsc::Sender<Event>,
    session: Mutex<Option<Arc<Session>>>,
    /// Notified when the active session clears its slot in `session`
    session_ended: Condvar,
    /// The last decoder config tagged with its codec. A new session gets it at once only when
    /// it negotiated the same codec, because the encoder sends it only when it changes.
    decoder_config: Mutex<Option<(Codec, Vec<u8>)>>,
    /// Held while a session starts, so two clients that were allowed together cannot both get one
    starting: Mutex<()>,
    /// The threads that hold a client for the user's answer
    asking: Asking,
    /// The connections in their handshake
    handshakes: Handshakes,
    /// The tracking features that a game uses now. A new session gets them at once.
    wish: Mutex<Features>,
    /// The state of the app's recording of what the headset shows. A new session gets it at once.
    recording: Mutex<Recording>,
    /// The state of the app's headset screenshot capture. A new session gets it at once.
    screenshot: Mutex<Screenshot>,
    /// What the game shows between its scenes. A new session gets it at once while it shows.
    game_screen: Mutex<Option<GameScreen>>,
    /// Whether the Mac's window shows the Headset card and wants the headset's counters.
    counters: AtomicBool,
    /// Whether the headset should automatically sync native captures (`MediaStore`) over TCP.
    auto_sync: AtomicBool,
    /// Optional Mac direct capture coordinator shared with `frame_loop` and `desktop.rs`.
    mac_capture: Option<Arc<crate::mac_capture::MacCapture>>,
}

/// The most threads that hold a client for the user's answer at once. A device that opens many
/// connections and finishes each handshake cannot make the host start threads without end.
const MAX_ASKING: usize = 4;

/// Counts the threads in [`ask_user`].
#[derive(Default)]
struct Asking(Arc<AtomicUsize>);

/// A place among the threads in [`ask_user`]. It frees the place when it goes.
struct AskingPlace(Arc<AtomicUsize>);

impl Asking {
    fn enter(&self) -> Option<AskingPlace> {
        let before = self.0.fetch_add(1, Ordering::AcqRel);
        if before >= MAX_ASKING {
            self.0.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(AskingPlace(Arc::clone(&self.0)))
    }
}

impl Drop for AskingPlace {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The most connections in their handshake at once, and from one address. Each handshake runs on a
/// thread of its own and ends within `HANDSHAKE_TIMEOUT`, so a peer that connects and sends nothing
/// holds a place for at most that long. The limit for one address keeps one peer from taking
/// every place.
const MAX_HANDSHAKES: usize = 32;
const MAX_HANDSHAKES_PER_ADDRESS: usize = 4;

/// The addresses of the connections in their handshake, one entry for each
#[derive(Default)]
struct Handshakes(Arc<Mutex<Vec<IpAddr>>>);

/// A place among the handshakes. It frees the place when it goes.
struct HandshakePlace {
    running: Arc<Mutex<Vec<IpAddr>>>,
    ip: IpAddr,
}

impl Handshakes {
    fn enter(&self, ip: IpAddr) -> Option<HandshakePlace> {
        let mut running = self.0.lock().unwrap();
        if running.len() >= MAX_HANDSHAKES || running.iter().filter(|seen| **seen == ip).count() >= MAX_HANDSHAKES_PER_ADDRESS {
            return None;
        }
        running.push(ip);
        Some(HandshakePlace { running: Arc::clone(&self.0), ip })
    }
}

impl Drop for HandshakePlace {
    fn drop(&mut self) {
        let mut running = self.running.lock().unwrap();
        if let Some(at) = running.iter().position(|seen| *seen == self.ip) {
            running.swap_remove(at);
        }
    }
}

impl Shared {
    fn emit(&self, event: Event) {
        self.events.send(event).ok();
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.session.lock().unwrap().clone()
    }

    fn can_take_session(&self, incoming_key: &[u8; KEY_LEN]) -> bool {
        match self.session() {
            None => true,
            Some(existing) => existing.replaceable_by(incoming_key),
        }
    }

    fn clear_replaceable(&self, incoming_key: &[u8; KEY_LEN]) -> bool {
        let Some(existing) = self.session() else {
            return true;
        };
        if !existing.replaceable_by(incoming_key) {
            return false;
        }
        let reason = if existing.is_hidden() { "hidden" } else { "silent" };
        info!("Native protocol: replacing a {reason} headset session for the incoming connection");
        existing.stop();
        let guard = self.session.lock().unwrap();
        let (guard, _) = self.session_ended.wait_timeout_while(guard, Duration::from_secs(2), |s| s.is_some()).unwrap();
        guard.is_none()
    }
}

struct Native {
    shared: Arc<Shared>,
}

struct Events(mpsc::Receiver<Event>);

impl EventSource for Events {
    fn next(&mut self, timeout: Duration) -> Result<Event, RecvTimeoutError> {
        self.0.recv_timeout(timeout)
    }
}

/// The `native` status line (see status.rs): where the host listens, the paired headsets (each with
/// its key and name) and the headsets that wait for the user. A waiting headset has its key (the
/// answer names it), its name, its address and the code that both screens show.
fn status_line(port: u16, pairings: &Pairings) -> Value {
    let paired: Vec<Value> = pairings
        .paired()
        .iter()
        .map(|headset| json!({"key": to_hex(&headset.key), "name": headset.name}))
        .collect();
    let pending: Vec<Value> = pairings
        .waiting()
        .iter()
        .map(|request| json!({"key": to_hex(&request.key), "name": request.name, "ip": request.ip.to_string(), "code": format_code(request.code)}))
        .collect();
    json!({"type": "native", "port": port, "paired": paired, "pending": pending})
}

fn announce(config: &Config) {
    status::emit(status_line(config.port, &config.pairings));
}

/// Starts listening. A bind error comes back to the caller.
pub fn start(config: Config) -> std::io::Result<(Arc<dyn Headset>, Box<dyn EventSource>)> {
    // Any machine on the network may connect. A client that the host does not know waits for the user.
    // A loopback host takes `adb reverse` and this Mac alone, so macOS never asks for Local Network
    // access for it.
    let address: SocketAddr = (if config.loopback { [127, 0, 0, 1] } else { [0, 0, 0, 0] }, config.port).into();
    let listener = HostListener::bind(address, config.identity.clone())
        .map_err(|e| std::io::Error::other(e.to_string()))?
        .share_cable_switch(Arc::clone(&config.cable));
    info!("Native protocol: this host's key starts with {}", to_hex(&config.identity.public_key()[..8]));
    if let Some(path) = &config.microphone {
        microphone::start(path);
    }
    info!("Native protocol: listening on {address}");
    if !config.cable.load(Ordering::Relaxed) {
        info!("Native protocol: the user chose Wi-Fi, so a headset on the USB cable connects over Wi-Fi");
    }
    // A headset's USB network to this Mac has IPv6 link-local addresses only. Without this
    // listener the headset still reaches the host over Wi-Fi and `adb reverse`.
    // A loopback host binds nothing beyond 127.0.0.1
    let cable_listener = match (!config.loopback).then(|| HostListener::bind_ipv6(config.port, config.identity.clone())) {
        None => None,
        Some(Ok(listener)) => {
            let listener = listener.share_cable_switch(Arc::clone(&config.cable));
            info!("Native protocol: listening on [::]:{} for a headset's USB network", config.port);
            Some(listener)
        }
        Some(Err(e)) => {
            warn!("Native protocol: no IPv6 listener on port {}: {e}. A headset's USB network cannot reach this host.", config.port);
            None
        }
    };
    if let Some(port) = config.discovery_port {
        start_discovery(port, &config);
    }
    announce(&config);
    let (events, receiver) = mpsc::channel();
    let mac_capture = config.desktop.mac_capture.clone();
    let shared = Arc::new(Shared { events, session: Mutex::new(None), session_ended: Condvar::new(), decoder_config: Mutex::new(None), starting: Mutex::new(()), asking: Asking::default(), handshakes: Handshakes::default(), wish: Mutex::new(Features::NONE), recording: Mutex::new(Recording::default()), screenshot: Mutex::new(Screenshot::default()), game_screen: Mutex::new(None), counters: AtomicBool::new(false), auto_sync: AtomicBool::new(false), mac_capture });
    {
        let shared = Arc::clone(&shared);
        let config = Arc::new(config);
        if let Some(listener) = cable_listener {
            let (config, shared) = (Arc::clone(&config), Arc::clone(&shared));
            thread::Builder::new().name("native-accept-ipv6".into()).spawn(move || accept_loop(listener, config, shared))?;
        }
        thread::Builder::new().name("native-accept".into()).spawn(move || accept_loop(listener, config, shared))?;
    }
    Ok((Arc::new(Native { shared }), Box::new(Events(receiver))))
}

/// Answers the headsets' queries on the local network: the Mac's name, the port and the start of
/// the key's fingerprint. A bind error only costs the discovery: a headset can still connect to a
/// typed address.
fn start_discovery(port: u16, config: &Config) {
    static NEVER: AtomicBool = AtomicBool::new(false);
    let responder = match discovery::Responder::bind(port) {
        Ok(responder) => responder,
        Err(e) => {
            warn!("Native protocol: no discovery on UDP port {port}: {e}. A headset needs the address of this Mac typed in.");
            return;
        }
    };
    // The headset asks for the Mac on its USB network by IPv6 multicast to every node on the cable
    let cable_responder = discovery::Responder::bind_ipv6(port)
        .inspect_err(|e| warn!("Native protocol: no IPv6 discovery on UDP port {port}: {e}. A headset's USB network does not find this Mac."))
        .ok();
    let answer = discovery::Answer {
        version: PROTOCOL_VERSION,
        port: config.port,
        fingerprint: fingerprint(&config.identity.public_key()),
        nonce: 0,
        name: config.name.clone(),
    };
    info!("Native protocol: answering discovery queries on UDP port {port} as \"{}\"", clean_name(&config.name));
    if let Some(cable_responder) = cable_responder {
        let answer = answer.clone();
        thread::Builder::new().name("native-discovery-ipv6".into()).spawn(move || cable_responder.run(&NEVER, &answer)).ok();
    }
    thread::Builder::new().name("native-discovery".into()).spawn(move || responder.run(&NEVER, &answer)).ok();
}

/// The `HostMsg::HeadsetRequest` payloads that ask the headset to send or stop sending its own
/// stream counters (`client/src/headset_page.rs`).
const COUNTERS_ON: &str = r#"{"action":"set","id":"headset.counters","value":"on"}"#;
const COUNTERS_OFF: &str = r#"{"action":"set","id":"headset.counters","value":"off"}"#;

/// Reads the cranvr app's lines from the host's input. `allow KEY` or `deny KEY` is the user's answer
/// to a headset's request, with the key that the status line shows. `forget KEY` removes a paired
/// headset from memory and `paired-headsets.txt` without restarting the host. `cable on` or `cable off`
/// is the user's Connection choice: off for Wi-Fi. `counters on` or `counters off` tells the headset
/// whether the Mac's window shows the Headset card. `menu open` opens the hand menu of the connected
/// headset. `headset JSON` is a press of the app on the headset's own page (`HostMsg::HeadsetRequest`).
/// `recording JSON` is the state of the app's recording (`HostMsg::Recording`). `screen JSON` shows a
/// game's screen in the headset (`HostMsg::GameScreen`, `null` hides it), for a check of the headset's
/// panel with no game. A person who runs the host by hand may type them.
pub fn read_input(port: u16, pairings: Arc<Pairings>, cable: Arc<AtomicBool>, headset: Arc<dyn Headset>) {
    thread::Builder::new()
        .name("native-input".into())
        .spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                if let Some(command) = parse_command(&line) {
                    apply_command(command, port, &pairings, &cable, &*headset, status::emit);
                }
            }
        })
        .ok();
}

/// Runs one parsed line of the host's input.
fn apply_command(
    command: Command,
    port: u16,
    pairings: &Pairings,
    cable: &AtomicBool,
    headset: &dyn Headset,
    mut emit: impl FnMut(Value),
) {
    match command {
        Command::Answer { allow, key } => {
            if !pairings.answer(&key, allow) {
                info!("Native protocol: no headset with the key {} waits for an answer", to_hex(&key[..4]));
            }
        }
        Command::Forget(key) => match pairings.forget(&key) {
            Some(name) => {
                let ended = headset.disconnect_key(&key);
                if ended {
                    info!("Native protocol: forgot {name} ({}) and ended its link", to_hex(&key[..4]));
                } else {
                    info!("Native protocol: forgot {name} ({})", to_hex(&key[..4]));
                }
                emit(status_line(port, pairings));
            }
            None => info!("Native protocol: no paired headset has the key {}", to_hex(&key[..4])),
        },
        Command::Cable(on) if cable.swap(on, Ordering::Relaxed) != on => info!(
            "Native protocol: {}. A running link keeps its way.",
            if on { "the user allowed the USB cable" } else { "the user chose Wi-Fi, so the next headset on the USB cable connects over Wi-Fi" }
        ),
        Command::Cable(_) => {}
        Command::Counters(on) => headset.set_headset_counters(on),
        Command::OpenMenu => {
            if headset.open_menu() {
                info!("Native protocol: the user asked the headset to open its hand menu");
            } else {
                info!("Native protocol: no headset is connected to open its hand menu");
            }
        }
        Command::Recording(state) => {
            info!("Native protocol: the recording runs: {}, blocked: {:?}", state.running, state.blocked);
            headset.set_recording(state);
        }
        Command::Screenshot(state) => {
            info!("Native protocol: screenshot capturing: {}, blocked: {:?}", state.capturing, state.blocked);
            headset.set_screenshot(state);
        }
        Command::Screen(screen) => {
            info!("Native protocol: the input shows a game's screen: {}", crate::game_screen::describe(screen.as_ref()));
            headset.set_game_screen(screen);
        }
        Command::Headset(request) => {
            if headset.send_headset_request(&request) {
                info!("Native protocol: the app asks the headset for {request}");
            } else {
                info!("Native protocol: no headset is connected for {request}");
            }
        }
        Command::ClientCapture(cmd) => {
            info!("Native protocol: client capture command {cmd:?}");
            headset.send_client_capture(cmd);
        }
        Command::MacScreenshot { out, crop } => {
            info!("Native protocol: mac screenshot -> {} (crop: {crop:?})", out.display());
            headset.mac_screenshot(out, crop);
        }
        Command::MacRecordStart { out, crop } => {
            info!("Native protocol: mac record start -> {} (crop: {crop:?})", out.display());
            headset.mac_record_start(out, crop);
        }
        Command::MacRecordStop => {
            info!("Native protocol: mac record stop");
            headset.mac_record_stop();
        }
        Command::GameScale(scale) => {
            headset.set_game_scale(scale);
        }
        Command::AudioOutput(output) => {
            headset.set_audio_output(output);
        }
    }
}

/// A line of the host's input.
#[derive(Debug, PartialEq)]
enum Command {
    /// The user's answer to the headset with this key
    Answer { allow: bool, key: [u8; KEY_LEN] },
    /// Forgets the paired headset with this key
    Forget([u8; KEY_LEN]),
    /// Whether the host takes a link over a USB cable
    Cable(bool),
    /// Whether the Mac's window shows the Headset card and wants the headset's counters
    Counters(bool),
    /// The user asks the headset to open its hand menu
    OpenMenu,
    /// A press of the app on the headset's own page, as a JSON object
    Headset(String),
    /// The state of the app's recording of what the headset shows
    Recording(Recording),
    /// The state of the app's headset screenshot capture
    Screenshot(Screenshot),
    /// A game's screen to show in the headset, or `None` to hide it
    Screen(Option<GameScreen>),
    /// A non-ADB headset capture or native media auto-sync command
    ClientCapture(ClientCaptureCommand),
    /// Direct Mac-side PNG screenshot request
    MacScreenshot { out: std::path::PathBuf, crop: Option<crate::mac_capture::CropTarget> },
    /// Start direct Mac-side HEVC MP4 video recording
    MacRecordStart { out: std::path::PathBuf, crop: Option<crate::mac_capture::CropTarget> },
    /// Stop direct Mac-side video recording
    MacRecordStop,
    /// Update the live game render scale (`0.3..=1.0`) in `runtime-control.txt` without restart
    GameScale(f32),
    /// Update live audio output routing without restart
    AudioOutput(AudioOutput),
}

#[derive(serde::Deserialize)]
struct MacCaptureRequest {
    out: std::path::PathBuf,
    #[serde(default)]
    crop: Option<crate::mac_capture::CropTarget>,
}

/// `allow KEY`, `deny KEY`, `forget KEY` (the key is 64 hex digits), `cable on`, `cable off`,
/// `counters on`, `counters off`, `menu open`, `headset JSON`, `recording JSON`, `screenshot JSON`,
/// `screen JSON`, `client_capture JSON`, `mac_screenshot JSON`, `mac_record start JSON`, or
/// `mac_record stop`.
fn parse_command(line: &str) -> Option<Command> {
    if let Some(state) = line.strip_prefix("recording ") {
        return serde_json::from_str(state.trim()).ok().map(Command::Recording);
    }
    if let Some(state) = line.strip_prefix("screenshot ") {
        return serde_json::from_str(state.trim()).ok().map(Command::Screenshot);
    }
    if let Some(screen) = line.strip_prefix("screen ") {
        return serde_json::from_str(screen.trim()).ok().map(Command::Screen);
    }
    if let Some(cmd) = line.strip_prefix("client_capture ") {
        return serde_json::from_str(cmd.trim()).ok().map(Command::ClientCapture);
    }
    if let Some(req) = line.strip_prefix("mac_screenshot ") {
        let parsed: MacCaptureRequest = serde_json::from_str(req.trim()).ok()?;
        return Some(Command::MacScreenshot { out: parsed.out, crop: parsed.crop });
    }
    if let Some(rest) = line.strip_prefix("mac_record ") {
        let rest = rest.trim();
        if rest == "stop" {
            return Some(Command::MacRecordStop);
        }
        if let Some(req) = rest.strip_prefix("start ") {
            let parsed: MacCaptureRequest = serde_json::from_str(req.trim()).ok()?;
            return Some(Command::MacRecordStart { out: parsed.out, crop: parsed.crop });
        }
        return None;
    }
    if let Some(request) = line.strip_prefix("headset ") {
        let request = request.trim();
        return matches!(serde_json::from_str::<serde_json::Value>(request), Ok(serde_json::Value::Object(_))).then(|| Command::Headset(request.to_string()));
    }
    let mut words = line.split_whitespace();
    let command = match words.next()? {
        word @ ("allow" | "deny") => Command::Answer { allow: word == "allow", key: from_hex(words.next()?)? },
        "forget" => Command::Forget(from_hex(words.next()?)?),
        "cable" => Command::Cable(match words.next()? {
            "on" => true,
            "off" => false,
            _ => return None,
        }),
        "counters" => Command::Counters(match words.next()? {
            "on" => true,
            "off" => false,
            _ => return None,
        }),
        "menu" => match words.next()? {
            "open" => Command::OpenMenu,
            _ => return None,
        },
        "game_scale" => {
            let scale: f32 = words.next()?.parse().ok()?;
            if scale.is_finite()
                && (cranvr_common::game_sizes::MIN_SHARE..=cranvr_common::game_sizes::MAX_GAME_SCALE).contains(&scale)
            {
                Command::GameScale(scale)
            } else {
                return None;
            }
        }
        "audio_output" => Command::AudioOutput(AudioOutput::parse(words.next()?)?),
        _ => return None,
    };
    words.next().is_none().then_some(command)
}

/// What a version mismatch says to the host's user. The client that could not talk is gone, so the
/// message names no address.
fn version_notice(error: &ProtoError) -> Option<String> {
    let headset_is_older = error.peer_must_update()?;
    Some(format!(
        "A headset tried to connect with a cranvr app of {} version. {}",
        if headset_is_older { "an older" } else { "a newer" },
        if headset_is_older { UPDATE_HEADSET } else { UPDATE_MAC }
    ))
}

/// Takes each connection and runs its handshake on a thread of its own, so a peer that connects
/// and sends nothing holds back no headset.
fn accept_loop(listener: HostListener, config: Arc<Config>, shared: Arc<Shared>) {
    let listener = Arc::new(listener);
    loop {
        let connecting = match listener.connecting() {
            Ok(connecting) => connecting,
            Err(e) => {
                warn!("Native protocol: a connection was not taken: {e}");
                continue;
            }
        };
        let Some(place) = shared.handshakes.enter(connecting.peer.ip()) else {
            // The dropped connection closes at once. A flood of them must not fill the log.
            debug!("Native protocol: {} was refused: too many handshakes run", connecting.peer);
            continue;
        };
        let (listener, config, shared) = (Arc::clone(&listener), Arc::clone(&config), Arc::clone(&shared));
        let spawned = thread::Builder::new().name("native-handshake".into()).spawn(move || {
            let pending = listener.handshake(connecting);
            drop(place);
            serve(pending, &config, &shared);
        });
        if let Err(e) = spawned {
            warn!("Native protocol: no thread for a handshake: {e}");
        }
    }
}

/// Decides about a client after its handshake: a session, a refusal or the user's answer
fn serve(pending: Result<Pending, ProtoError>, config: &Config, shared: &Arc<Shared>) {
    let pending = match pending {
        Ok(pending) => pending,
        // A connection that ends before the client's key is a probe: the headset app asks a
        // cabled Mac every second whether it answers (see `cranvr_proto::link::probe_host`).
        Err(ProtoError::Closed) => {
            debug!("Native protocol: a connection ended before its hello");
            return;
        }
        Err(e) => {
            warn!("Native protocol: a connection failed before its hello: {e}");
            if let Some(message) = version_notice(&e) {
                status::emit(json!({"type": "network", "problem": "incompatible_client", "message": message}));
            }
            return;
        }
    };
    let name = display_name(&pending.caps.name);
    if pending.caps.cable && !config.cable.load(Ordering::Relaxed) {
        // The headset probed the cable a moment before the user chose Wi-Fi. It connects over
        // Wi-Fi next, because the preamble of its next probe says that the cable is off.
        info!("Native protocol: {name} at {} came over the USB cable, and the user chose Wi-Fi", pending.peer);
        pending.reject(RejectReason::WiFiOnly);
        return;
    }
    if !shared.can_take_session(&pending.client_key) {
        warn!("Native protocol: {name} at {} was refused: another headset is connected", pending.peer);
        pending.reject(RejectReason::Busy);
        return;
    }
    // A client on this Mac needs no pairing. For another one the host looks up the key.
    // The handshake proved that the client holds it, so a client cannot claim the key of
    // another client.
    let known = config.trust_all
        || (pending.peer.ip().is_loopback() && !config.approve_loopback)
        || config.pairings.contains(&pending.client_key);
    if known {
        start_session(config, shared, pending, &name);
        return;
    }
    let Some(_place) = shared.asking.enter() else {
        warn!("Native protocol: {name} at {} was refused: too many headsets wait for the user", pending.peer);
        pending.reject(RejectReason::Busy);
        return;
    };
    ask_user(config, shared, pending, &name);
}

/// How an approval ended.
enum Outcome {
    Allowed,
    Denied,
    /// The client closed the connection
    Left,
    NoAnswer,
}

/// Ends the request of a waiting headset on every path out of [`ask_user`], and tells the app.
struct Held<'a> {
    config: &'a Config,
    key: [u8; KEY_LEN],
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.config.pairings.withdraw(&self.key);
        announce(self.config);
    }
}

/// Holds a client that the host does not know until the user answers. The client and the host
/// compute the same code. The app shows it to the user with Allow and Deny. The user compares it with
/// the code in the headset. The thread ends with the answer, a timeout or the client's departure.
fn ask_user(config: &Config, shared: &Arc<Shared>, mut pending: Pending, name: &str) {
    let (key, peer) = (pending.client_key, pending.peer);
    let code = match pending.hold_for_approval(&config.name) {
        Ok(code) => code,
        Err(e) => {
            warn!("Native protocol: {name} at {peer} did not take part in the approval: {e}");
            return;
        }
    };
    if !config.pairings.ask(key, name, peer.ip(), code) {
        warn!("Native protocol: {name} at {peer} was refused: another headset waits for the user");
        pending.reject(RejectReason::Busy);
        return;
    }
    let held = Held { config, key };
    announce(config);
    info!(
        "Native protocol: {name} at {peer} wants to connect and shows the code {}. Allow it in the cranvr app, or type `allow {key}` or `deny {key}` into this host's input.",
        format_code(code),
        key = to_hex(&key)
    );
    let deadline = Instant::now() + config.approval_wait;
    let outcome = loop {
        match config.pairings.answered(&key) {
            Some(true) => break Outcome::Allowed,
            Some(false) => break Outcome::Denied,
            None => {}
        }
        if pending.client_left() {
            break Outcome::Left;
        }
        if Instant::now() >= deadline {
            break Outcome::NoAnswer;
        }
        thread::sleep(APPROVAL_POLL);
    };
    match outcome {
        Outcome::Allowed => {
            config.pairings.add(&key, name);
            drop(held);
            info!("Native protocol: paired {name} at {peer}");
            start_session(config, shared, pending, name);
        }
        Outcome::Denied => {
            info!("Native protocol: the user denied {name} at {peer}");
            pending.reject(RejectReason::Denied);
        }
        Outcome::Left => info!("Native protocol: {name} at {peer} left before the user answered"),
        Outcome::NoAnswer => {
            info!("Native protocol: nobody answered for {name} at {peer} within {} s", config.approval_wait.as_secs());
            pending.reject(RejectReason::NoAnswer);
        }
    }
}

/// How often a waiting approval looks for the user's answer and for the client's departure
const APPROVAL_POLL: Duration = Duration::from_millis(100);

/// Maximum raw EAC-NV12 byte rate (bytes/s) that stays within Quest 3's USB 3 link budget.
/// Fits `1600x736` (`883 KB`, `106 MB/s`) and `1984x896` (`1.33 MB`, `160 MB/s`, ~557 Mbps LZ4
/// compressed live) at 120 Hz, and switches wider foveation or unfoveated 120 Hz streams to HEVC
/// automatically instead of saturating USB 3.
const MAX_AUTO_EAC_RAW_BYTES_PER_SEC: f64 = 165_000_000.0;

/// Resolves the wired USB link speed in kbps for a connecting headset. Uses the speed reported by
/// the client when present (USB NCM), and falls back to macOS IOKit `IOUSBHostDevice` speed when
/// connected over `adb reverse` (`cable = true`, `link_kbps = None`).
fn resolve_usb_link_kbps(cable: bool, reported: Option<u32>, client_name: &str) -> Option<u32> {
    if !cable {
        return None;
    }
    if reported.is_some() {
        return reported;
    }
    #[cfg(not(test))]
    {
        let detected = crate::usb_speed::headset_usb_kbps(client_name);
        if let Some(kbps) = detected {
            info!(
                "Native protocol: detected wired USB speed for {client_name} as {:.2} Gbps via macOS IOKit",
                f64::from(kbps) / 1_000_000.0
            );
        }
        detected
    }
    #[cfg(test)]
    {
        let _ = client_name;
        None
    }
}

fn eac_fits_auto_budget(wishes: &HostWishes, caps: &cranvr_proto::message::ClientCaps) -> bool {
    let mut probe = wishes.clone();
    probe.codecs = vec![Codec::Eac];
    let Ok(stream) = negotiate(&probe, caps) else {
        return false;
    };
    let Some(fov) = stream.foveation else {
        return false;
    };
    let foveation = cranvr_common::foveation::Foveation::new(stream.eye_size, &fov.into());
    let stereo_w = foveation.optimized[0] * 2;
    let height = foveation.optimized[1];
    let raw_bytes = cranvr_proto::eac::y_byte_len(stereo_w, height)
        + cranvr_proto::eac::uv_byte_len(stereo_w, height);
    (raw_bytes as f64) * f64::from(stream.refresh_hz) <= MAX_AUTO_EAC_RAW_BYTES_PER_SEC
}

/// Negotiates a stream with a client that may connect, sends the welcome and starts the session.
fn start_session(config: &Config, shared: &Arc<Shared>, pending: Pending, name: &str) {
    let _starting = shared.starting.lock().unwrap();
    // Another headset may have connected while this one waited for the user
    if !shared.clear_replaceable(&pending.client_key) {
        warn!("Native protocol: {name} at {} was refused: another headset is connected", pending.peer);
        pending.reject(RejectReason::Busy);
        return;
    }
    let resolved_link_kbps = resolve_usb_link_kbps(pending.caps.cable, pending.caps.link_kbps, name);
    let mut wishes = crate::game_eye::stream_wishes_for_scale(&config.wishes, &pending.caps, config.game_scale);
    let allow_eac = match config.codec {
        StreamCodec::Hevc => false,
        StreamCodec::Auto => {
            pending.caps.cable
                && resolved_link_kbps.is_some_and(|kbps| kbps >= MIN_USB3_KBPS)
                && wishes.foveation.is_some()
                && pending.caps.foveation
                && eac_fits_auto_budget(&wishes, &pending.caps)
        }
        StreamCodec::Eac => pending.caps.cable,
    };
    wishes.codecs = if allow_eac { vec![Codec::Eac, Codec::Hevc] } else { vec![Codec::Hevc] };
    let mut stream = match negotiate(&wishes, &pending.caps) {
        Ok(stream) => stream,
        Err(reason) => {
            warn!("Native protocol: no stream for {name}: {reason:?}");
            pending.reject(reason);
            return;
        }
    };
    // Android GLES external-texture and surface-swapchain paths sample Qualcomm hardware HEVC
    // output with limited-range BT.709 coefficients even when full-range VUI and MediaFormat keys
    // are set, clipping 0..15 shadows and 236..255 highlights. Keep full 11-bit range for EAC.
    stream.full_range = stream.codec == Codec::Eac && wishes.full_range;
    stream.audio = config.audio.then_some(cranvr_proto::message::AudioFormat::HOST_CAPTURE);
    let (mode, shard_len) = if config.tcp_media || pending.caps.tcp_only {
        (MediaMode::Tcp, 60_000)
    } else if stream.codec == Codec::Eac {
        (MediaMode::Hybrid, 60_000)
    } else {
        (MediaMode::Udp, DEFAULT_SHARD_LEN)
    };
    let link_caps = LinkCaps {
        link_kbps: resolved_link_kbps,
        supports_eac: pending.caps.codecs.contains(&Codec::Eac),
        supports_foveation: pending.caps.foveation,
        refresh_rates: pending.caps.refresh_rates.clone(),
    };
    let (peer, client_key, caps_views, cable, can_record, can_screen_capture, can_media_sync) = (
        pending.peer,
        pending.client_key,
        pending.caps.views,
        pending.caps.cable,
        pending.caps.microphone,
        pending.caps.screen_capture,
        pending.caps.media_sync,
    );
    let link = match pending.accept(stream.clone(), mode, shard_len) {
        Ok(link) => link,
        Err(e) => {
            warn!("Native protocol: the handshake with {name} failed: {e}");
            return;
        }
    };
    let media_label = match link.media {
        MediaPlan::Udp { .. } => "UDP",
        MediaPlan::Hybrid { .. } => "TCP+UDP hybrid",
        MediaPlan::Tcp => "TCP",
    };
    info!("Native protocol: {name} at {peer} connected, {media_label} media, sealed");
    let mut session = Session::new(link, client_key, &stream, config.display_lock, cable);
    session.microphone = can_record && config.microphone.is_some();
    session.screen_capture = can_screen_capture;
    session.media_sync = can_media_sync;
    let session = Arc::new(session);
    let displays = displays::Displays::start(config.desktop.clone(), Arc::clone(&session));
    if let Some(cap) = &shared.mac_capture {
        cap.set_display_lookup(Some(Arc::clone(&displays) as Arc<dyn crate::mac_capture::DisplayLookup>));
    }
    session.displays.set(displays).ok();
    if config.audio {
        audio::attach(&session);
    }
    microphone::attach(&session);
    *shared.session.lock().unwrap() = Some(Arc::clone(&session));
    let shared = Arc::clone(shared);
    thread::Builder::new()
        .name("native-session".into())
        .spawn(move || run_session(&shared, &session, stream, caps_views, peer, link_caps))
        .expect("session thread");
}

fn run_session(
    shared: &Shared,
    session: &Arc<Session>,
    stream: cranvr_proto::message::StreamParams,
    views: ProtoViews,
    peer: SocketAddr,
    caps: LinkCaps,
) {
    let negotiated = Negotiated {
        eye_width: stream.eye_size[0],
        eye_height: stream.eye_size[1],
        fps: stream.refresh_hz,
        full_range: stream.full_range,
        codec: stream.codec,
        foveated: stream.foveation.is_some(),
        foveation: stream
            .foveation
            .map(FoveationConfig::from)
            .unwrap_or_default(),
        slices: stream.slices.max(1),
        flip_y: stream.flip_y,
    };
    shared.emit(Event::Connected {
        stream: negotiated,
        ip: peer.ip(),
        cable: session.cable,
        screen_capture: session.screen_capture,
        media_sync: session.media_sync,
        caps,
    });
    shared.emit(Event::Views(views_config(&views)));
    if let Some((codec, config)) = shared.decoder_config.lock().unwrap().clone() {
        if codec == session.link.stream.codec {
            session.send_decoder_config(config);
        }
    }
    let recording = shared.recording.lock().unwrap().clone();
    session.link.duplex.send_control(&HostMsg::Recording(recording)).ok();
    let screenshot = shared.screenshot.lock().unwrap().clone();
    session.link.duplex.send_control(&HostMsg::Screenshot(screenshot)).ok();
    if shared.auto_sync.load(Ordering::Relaxed) && session.media_sync {
        session.link.duplex.send_control(&HostMsg::ClientCapture(ClientCaptureCommand::SetAutoSync(true))).ok();
    }
    // A headset that connects during a load sees the game's screen. With none it gets no message.
    let screen = shared.game_screen.lock().unwrap().clone();
    if screen.is_some() {
        session.link.duplex.send_control(&HostMsg::GameScreen(screen)).ok();
    }
    // While the Mac's window shows the Headset card, ask the connecting headset for its counters.
    if shared.counters.load(Ordering::Relaxed) {
        session.link.duplex.send_control(&HostMsg::HeadsetRequest(COUNTERS_ON.into())).ok();
    }
    let keys_before = crate::keyboard::injected_counts();
    crate::realtime_thread();
    thread::scope(|scope| {
        scope.spawn(|| {
            crate::realtime_thread();
            ping_loop(session);
        });
        if session.link.duplex.has_udp() {
            scope.spawn(|| {
                crate::realtime_thread();
                session.link.duplex.read_udp(|incoming| handle(shared, session, incoming));
            });
        }
        let reason = session.link.duplex.read_tcp(|incoming| handle(shared, session, incoming));
        info!("Native protocol: the headset link ended: {reason}");
        session.stop();
    });
    let keys_after = crate::keyboard::injected_counts();
    let texts = keys_after.texts - keys_before.texts;
    let code_units = keys_after.code_units - keys_before.code_units;
    let keys = keys_after.keys - keys_before.keys;
    if texts > 0 || keys > 0 {
        info!("Native protocol: keyboard events in this session: {texts} text chunks ({code_units} UTF-16 units), {keys} keys");
    }
    if let Some(displays) = session.displays.get() {
        displays.stop();
    }
    if let Some(cap) = &shared.mac_capture {
        cap.set_display_lookup(None);
    }
    session.client_capture.abort_all();
    audio::detach(session);
    microphone::detach(session);
    // No panel of a gone headset holds a hand back. Emit disconnect before clearing `shared.session`
    // so a replacing session cannot emit Connected before this session's Disconnected.
    shared.emit(Event::Held([false; 2]));
    shared.emit(Event::TrackingOffer(Features::NONE));
    shared.emit(Event::Disconnected);
    *shared.session.lock().unwrap() = None;
    shared.session_ended.notify_all();
}

/// Sends clock pings and ends a session whose client is silent.
fn ping_loop(session: &Session) {
    let mut id = 0u32;
    loop {
        if *session.stopped.lock().unwrap() {
            return;
        }
        let limit = session.silence_limit();
        if session.silent_for() > limit {
            warn!("Native protocol: no packet from the headset for {} s, closing the link", limit.as_secs());
            session.stop();
            return;
        }
        if session.fast_pings.swap(false, Ordering::Relaxed) {
            id = 0;
        }
        let ping = Ping { id, sent: now_ns() };
        session.link.duplex.send_datagram(&HostDatagram::Ping(ping)).ok();
        let interval = if id < FAST_PINGS { FAST_PING } else { SLOW_PING };
        id += 1;
        // `stop` wakes this wait. A stop that comes just before it leaves one interval to run out.
        let stopped = session.stopped.lock().unwrap();
        if *stopped {
            return;
        }
        drop(session.wake.wait_timeout(stopped, interval).unwrap());
    }
}

fn handle(shared: &Shared, session: &Session, incoming: Incoming<'_, HostSide>) {
    let now = now_ns();
    *session.heard.lock().unwrap() = Instant::now();
    match incoming {
        // Tracking and input go over UDP and the focus over TCP, so a datagram that the client sent
        // before it lost the focus may arrive after the message. It would press a button that the host
        // let go of. An app without the focus has none to send: the host drops what comes.
        Incoming::Datagram(
            ClientDatagram::Tracking(_)
            | ClientDatagram::InputHold(_)
            | ClientDatagram::Hands(_)
            | ClientDatagram::Body(_)
            | ClientDatagram::Face(_)
            | ClientDatagram::Eyes(_),
        ) if session.paused() => {}
        Incoming::Datagram(ClientDatagram::Tracking(mut t)) => {
            crate::test_input::tracking(&mut t);
            session.history.lock().unwrap().push(t);
            session.lock.lock().unwrap().on_tracking(t.display_time);
            shared.emit(Event::Tracking { sample_ns: t.sample_time });
            // A test hand that the headset tracks comes with each sample, as a headset's hands do
            if let Some(hands) = crate::test_input::hands(&t) {
                if let Some(mut tracked) = sanitized(Tracked::Hands(hands)) {
                    raise_to_host_room(&mut tracked, *session.floor.lock().unwrap());
                    shared.emit(Event::Tracked(tracked));
                }
            }
        }
        Incoming::Datagram(ClientDatagram::InputHold(InputHold { mut input, held })) => {
            let counts = if crate::test_input::input(&mut input) { Counts::Overridden } else { Counts::Client };
            session.on_input(shared, &input, held, counts)
        }
        Incoming::Datagram(ClientDatagram::FrameTiming(t)) => session.on_timing(&t),
        Incoming::Datagram(ClientDatagram::Loss(report)) => session.on_loss(&report),
        Incoming::Datagram(ClientDatagram::Ping(p)) => {
            let pong = Pong { id: p.id, ping_sent: p.sent, received: now, sent: now_ns() };
            session.link.duplex.send_datagram(&HostDatagram::Pong(pong)).ok();
        }
        Incoming::Datagram(ClientDatagram::Pong(p)) => {
            session.clock.lock().unwrap().add(p.ping_sent, p.received, p.sent, now);
        }
        Incoming::Datagram(
            data @ (ClientDatagram::Hands(_) | ClientDatagram::Body(_) | ClientDatagram::Face(_) | ClientDatagram::Eyes(_)),
        ) => {
            let tracked = match data {
                ClientDatagram::Hands(h) => Tracked::Hands(h),
                ClientDatagram::Body(b) => Tracked::Body(b),
                ClientDatagram::Face(f) => Tracked::Face(f),
                ClientDatagram::Eyes(e) => Tracked::Eyes(e),
                _ => return,
            };
            // A tracked test hand stands in for the client's hands
            let replaced = matches!(tracked, Tracked::Hands(_)) && crate::test_input::replaces_hands();
            if session.wished(&tracked) && !replaced {
                if let Some(mut tracked) = sanitized(tracked) {
                    raise_to_host_room(&mut tracked, *session.floor.lock().unwrap());
                    shared.emit(Event::Tracked(tracked));
                }
            }
        }
        Incoming::Control(ClientMsg::Focus(focus)) => session.on_focus(shared, focus),
        Incoming::Control(ClientMsg::TrackingOffer(offer)) => {
            // The offer keeps the face's sources, which the game's runtime reports to the game
            let offer = offer.offered();
            *session.offered.lock().unwrap() = offer;
            info!("Native protocol: the headset offers {}", describe(offer));
            shared.emit(Event::TrackingOffer(offer));
            // A game may have asked before the offer came
            session.apply_wish(*shared.wish.lock().unwrap());
        }
        Incoming::Datagram(ClientDatagram::Hello { .. }) | Incoming::Media(_) => {}
        Incoming::Control(ClientMsg::RequestKeyFrame { stream, .. }) if is_panel_stream(stream) => {
            if let Some(displays) = session.displays.get() {
                displays.request_key_frame(stream);
            }
        }
        Incoming::Control(ClientMsg::RequestKeyFrame { .. }) => shared.emit(Event::RequestIdr),
        Incoming::Control(ClientMsg::DisplayWish { stream, wish }) => {
            if let Some(displays) = session.displays.get() {
                displays.on_wish(stream, wish, session);
            }
        }
        Incoming::Control(ClientMsg::Display(request)) => {
            if let Some(displays) = session.displays.get() {
                displays.on_request(request);
            }
        }
        Incoming::Control(ClientMsg::Window(request)) => {
            if let Some(displays) = session.displays.get() {
                displays.on_window_request(request, session);
            }
        }
        Incoming::Control(ClientMsg::ScreenCutout(request)) => {
            if let Some(displays) = session.displays.get() {
                displays.on_cutout_request(request);
            }
        }
        Incoming::Control(ClientMsg::ClientCapture(event)) => {
            session.client_capture.on_event(event);
        }
        Incoming::Datagram(ClientDatagram::Microphone(sound)) => {
            microphone::on_datagram(session, sound)
        }
        Incoming::Datagram(ClientDatagram::DisplayMouse { stream, mouse }) => {
            if let Some(displays) = session.displays.get() {
                displays.on_mouse(stream, mouse);
            }
        }
        Incoming::Control(ClientMsg::Views(v)) => shared.emit(Event::Views(views_config(&v))),
        Incoming::Control(ClientMsg::Bye) => session.stop(),
        Incoming::Control(ClientMsg::Floor(height)) => {
            if let Some(cal) = cranvr_proto::space::FloorCalibration::from_wire(height) {
                let mut floor = session.floor.lock().unwrap();
                if floor.floor_y().is_none_or(|known| (known - height).abs() > 0.005) {
                    info!("Native protocol: the headset's floor lies {:.2} m {} its origin", height.abs(), if height < 0.0 { "below" } else { "above" });
                }
                *floor = cal;
            }
        }
        Incoming::Control(ClientMsg::Console(request)) => shared.emit(Event::Console(request)),
        Incoming::Control(ClientMsg::HeadsetPage(page)) => {
            if !crate::status::headset_page(&page) {
                warn!("Native protocol: the headset sent a page that is no JSON object");
            }
        }
        Incoming::Control(ClientMsg::KeyText(text)) if !session.paused() => {
            crate::keyboard::type_text(&text)
        }
        Incoming::Control(ClientMsg::Key { code, modifiers }) if !session.paused() => {
            crate::keyboard::press_key(code, modifiers)
        }
        Incoming::Control(ClientMsg::KeyText(_) | ClientMsg::Key { .. }) => {}
        Incoming::Control(ClientMsg::Recenter(recenter)) => {
            let ahead_ms = session.clock.lock().unwrap().to_local(recenter.change_time).map(|at| (at as i64 - now as i64) as f64 / 1e6);
            info!(
                "Native protocol: the headset recentered, the new origin takes effect {} from now",
                ahead_ms.map_or("at an unknown time".to_string(), |ms| format!("{ms:.1} ms"))
            );
            shared.emit(Event::Recenter);
        }
        // The proof and the approval belong to the handshake. A later one means nothing.
        Incoming::Control(ClientMsg::Hello(_) | ClientMsg::PairNonce(_)) => {}
    }
}

fn views_config(views: &ProtoViews) -> ViewsConfig {
    let pose = |p: &ProtoPose| RoomPose { orientation: Quat::from_array(p.orientation), position: Vec3::from_array(p.position) };
    let fov = |f: &cranvr_proto::wire::Fov| ViewFov { left: f.left, right: f.right, up: f.up, down: f.down };
    ViewsConfig {
        local_view_transforms: [pose(&views.eye_pose[0]), pose(&views.eye_pose[1])],
        fov: [fov(&views.fov[0]), fov(&views.fov[1])],
    }
}

/// The pose in the headset's room: the host's scene put the room up by `floor` (see `device_motion`),
/// so the pose goes down again.
fn proto_pose(p: &RoomPose, floor: cranvr_proto::space::FloorCalibration) -> ProtoPose {
    floor.lower_pose(ProtoPose {
        orientation: p.orientation.to_array(),
        position: p.position.to_array(),
    })
}

/// A pose is not moved further than this. A wrong clock estimate or a pause of the client would
/// otherwise throw the head far away.
const MAX_HORIZON: f32 = 0.08;

/// The time from `valid_at`, when a sample's poses are valid, to `target`, in seconds. `None` for
/// a sample without a display time, or for a target in the past.
fn horizon_seconds(valid_at: Nanos, target: Nanos) -> Option<f32> {
    if valid_at == 0 || target == 0 {
        return None;
    }
    let seconds = (target as i128 - valid_at as i128) as f64 / 1e9;
    Some((seconds as f32).clamp(0.0, MAX_HORIZON))
}

/// Which of a hand's two poses: the grip pose is where the hand holds the controller, the aim pose is
/// where the controller points. The headset reports both for a tracked controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandPose {
    Grip,
    Aim,
}

fn device_of(t: &Tracking, device: Device, pose: HandPose) -> Option<Motion> {
    match (device, pose) {
        (Device::Head, _) => Some(t.head),
        (Device::LeftHand, HandPose::Grip) => t.left_grip,
        (Device::RightHand, HandPose::Grip) => t.right_grip,
        (Device::LeftHand, HandPose::Aim) => t.left_aim,
        (Device::RightHand, HandPose::Aim) => t.right_aim,
    }
}

/// The motion for the host's scene or game. The poses of the headset lie in its room, whose origin
/// is where the head was when the app started. The host's scenes and games want the floor at
/// height 0, so the room moves up by the height of the floor below its origin. `floor` is 0 until
/// the client says where its floor is. The poses of the controllers are the headset's own: the host
/// adds no offset to them.
fn device_motion(motion: Motion, floor: cranvr_proto::space::FloorCalibration) -> DeviceMotion {
    let raised = floor.raise_motion(motion);
    DeviceMotion {
        pose: RoomPose {
            orientation: Quat::from_array(raised.pose.orientation),
            position: Vec3::from_array(raised.pose.position),
        },
        linear_velocity: Vec3::from_array(raised.linear_velocity),
        angular_velocity: Vec3::from_array(raised.angular_velocity),
    }
}

/// The wish that goes to a client, or `None` when nothing goes. The wish stays within what the client offers. The host asks again only
/// when the answer changes, and the first ask for nothing is no ask.
fn wish_to_send(wish: Features, offered: Features, asked: Option<Features>) -> Option<Features> {
    // The first 70 joints of the full body are the default set: a headset that offers the full body
    // serves a game that asks for the default one
    let wish = if wish.contains(Features::BODY) && !offered.contains(Features::BODY) && offered.contains(Features::FULL_BODY) {
        wish.union(Features::FULL_BODY)
    } else {
        wish
    };
    let effective = wish.known().intersect(offered);
    (asked != Some(effective) && !(asked.is_none() && effective.is_empty())).then_some(effective)
}

/// The names of a set of tracking features, for the log
fn describe(features: Features) -> String {
    if features.is_empty() {
        "no tracking".to_string()
    } else {
        features.names().join(", ")
    }
}

/// Whether a pose is one that the game's runtime takes: finite numbers and a quaternion that is
/// near a unit one. The runtime closes the link to the host at a value that is not, so a zero
/// quaternion from a tracker that lost a hand would end the game's session.
fn sound_pose(pose: &ProtoPose) -> bool {
    let norm: f32 = pose.orientation.iter().map(|c| c * c).sum::<f32>().sqrt();
    pose.orientation.iter().chain(&pose.position).all(|c| c.is_finite()) && (0.5..=1.5).contains(&norm)
}

fn sound_motion(motion: &Motion) -> bool {
    sound_pose(&motion.pose) && motion.linear_velocity.iter().chain(&motion.angular_velocity).all(|c| c.is_finite())
}

/// The data of a tracking datagram without what the runtime would refuse. A hand with an unsound
/// root counts as untracked, and so does a gaze. A body with one is dropped. `None` drops the
/// datagram.
fn sanitized(tracked: Tracked) -> Option<Tracked> {
    Some(match tracked {
        Tracked::Hands(mut hands) => {
            for hand in [&mut hands.left, &mut hands.right] {
                if hand.as_ref().is_some_and(|hand| !sound_motion(&hand.root)) {
                    *hand = None;
                }
            }
            Tracked::Hands(hands)
        }
        Tracked::Body(mut body) => {
            if !sound_motion(&body.root) {
                return None;
            }
            body.confidence = if body.confidence.is_finite() { body.confidence.clamp(0.0, 1.0) } else { 0.0 };
            Tracked::Body(body)
        }
        Tracked::Eyes(mut eyes) => {
            if eyes.gaze.as_ref().is_some_and(|gaze| !sound_pose(gaze)) {
                eyes.gaze = None;
            }
            Tracked::Eyes(eyes)
        }
        face @ Tracked::Face(_) => face,
    })
}

/// The datagram's data with its poses in the host's room: the floor goes to height 0, as for the head
/// and the controllers (see `device_motion`).
fn raise_to_host_room(tracked: &mut Tracked, floor: cranvr_proto::space::FloorCalibration) {
    floor.raise_tracked(tracked);
}

/// The newest tracking samples of a session.
#[derive(Default)]
struct History(VecDeque<Tracking>);

impl History {
    fn push(&mut self, t: Tracking) {
        if self.0.len() >= HISTORY {
            self.0.pop_front();
        }
        self.0.push_back(t);
    }

    /// The sample with this time, or the nearest one when the exact one is gone.
    fn find(&self, sample: Nanos) -> Option<&Tracking> {
        self.0.iter().rev().find(|t| t.sample_time == sample).or_else(|| self.0.iter().min_by_key(|t| t.sample_time.abs_diff(sample)))
    }
}

/// Whether the counts of edges in an input are the client's (see `missed_edges.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Counts {
    Client,
    /// The test hand of `test_input.rs` replaced the right hand. Its buttons change as the host
    /// reads its file, and the client's counts belong to the controller that it replaced.
    Overridden,
}

/// The inputs the host last saw. It turns a new input message into button changes.
#[derive(Default)]
struct InputState {
    /// What the game saw last, after the mask
    last: Option<Input>,
    /// The newest input of the client as it came, with the counts of its edges. `None` before the
    /// first input, after a release and after an input with the test hand: the next input then
    /// plays no press from before.
    heard: Option<Input>,
    /// The hands that the app holds back from the game (see `hand_mask.rs`)
    mask: HandMask,
    /// The hands that were held at the last input
    held: [bool; 2],
}

/// The path ids of one hand: binary inputs by bit, then the analog inputs.
struct HandIds {
    /// For each click: its bit in `HandInput::buttons` and its id
    clicks: [(u32, u64); 6],
    /// For each touch: its bit in `HandInput::touches` and its id
    touches: [(u32, u64); 5],
    trigger: u64,
    grip: u64,
    stick: [u64; 2],
}

fn hand_ids(hand: usize) -> HandIds {
    use buttons::*;
    if hand == 0 {
        HandIds {
            clicks: [
                (PRIMARY, LEFT_X_CLICK_ID),
                (SECONDARY, LEFT_Y_CLICK_ID),
                (MENU, LEFT_MENU_CLICK_ID),
                (STICK_CLICK, LEFT_THUMBSTICK_CLICK_ID),
                (TRIGGER_CLICK, LEFT_TRIGGER_CLICK_ID),
                (GRIP_CLICK, LEFT_SQUEEZE_CLICK_ID),
            ],
            touches: [
                (PRIMARY, LEFT_X_TOUCH_ID),
                (SECONDARY, LEFT_Y_TOUCH_ID),
                (STICK_CLICK, LEFT_THUMBSTICK_TOUCH_ID),
                (TRIGGER_CLICK, LEFT_TRIGGER_TOUCH_ID),
                (THUMB_REST, LEFT_THUMBREST_TOUCH_ID),
            ],
            trigger: LEFT_TRIGGER_VALUE_ID,
            grip: LEFT_SQUEEZE_VALUE_ID,
            stick: [LEFT_THUMBSTICK_X_ID, LEFT_THUMBSTICK_Y_ID],
        }
    } else {
        HandIds {
            clicks: [
                (PRIMARY, RIGHT_A_CLICK_ID),
                (SECONDARY, RIGHT_B_CLICK_ID),
                (MENU, RIGHT_MENU_CLICK_ID),
                (STICK_CLICK, RIGHT_THUMBSTICK_CLICK_ID),
                (TRIGGER_CLICK, RIGHT_TRIGGER_CLICK_ID),
                (GRIP_CLICK, RIGHT_SQUEEZE_CLICK_ID),
            ],
            touches: [
                (PRIMARY, RIGHT_A_TOUCH_ID),
                (SECONDARY, RIGHT_B_TOUCH_ID),
                (STICK_CLICK, RIGHT_THUMBSTICK_TOUCH_ID),
                (TRIGGER_CLICK, RIGHT_TRIGGER_TOUCH_ID),
                (THUMB_REST, RIGHT_THUMBREST_TOUCH_ID),
            ],
            trigger: RIGHT_TRIGGER_VALUE_ID,
            grip: RIGHT_SQUEEZE_VALUE_ID,
            stick: [RIGHT_THUMBSTICK_X_ID, RIGHT_THUMBSTICK_Y_ID],
        }
    }
}

impl InputState {
    /// Lets go of every button that the last input held. Nothing goes out before the first input.
    /// A press that was down stays the user's: the mask forgets it.
    fn release(&mut self) -> Vec<Button> {
        self.mask.reset();
        self.held = [false; 2];
        self.heard = None;
        if self.last.is_none() {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.changes(&Input::default(), &mut out);
        out
    }

    /// The buttons that the game sees change when the client sends `input` with the hands that it
    /// holds back, in their order. A press and its release that fell between this input and the one
    /// before come first (see `missed_edges.rs`). `None` for an input older than the newest one:
    /// UDP may deliver datagrams out of their order. An input whose counts are not the client's
    /// plays only its state.
    fn changes_held(&mut self, input: &Input, held: [bool; 2], counts: Counts) -> Option<Vec<Button>> {
        if self.heard.is_some_and(|heard| input.sample_time < heard.sample_time) {
            return None;
        }
        self.held = held;
        let mut out = Vec::new();
        let heard = std::mem::take(&mut self.heard).filter(|_| counts == Counts::Client);
        if let Some(between) = heard.and_then(|heard| missed_edges::between(&heard, input)) {
            let masked = self.mask.apply(&between, held);
            self.changes(&masked, &mut out);
        }
        let masked = self.mask.apply(input, held);
        self.changes(&masked, &mut out);
        self.heard = (counts == Counts::Client).then_some(*input);
        Some(out)
    }

    /// Adds the buttons whose value differs from the last input to `out`. The first input reports
    /// all of them.
    fn changes(&mut self, now: &Input, out: &mut Vec<Button>) {
        let before = self.last.unwrap_or_default();
        let first = self.last.is_none();
        for (hand, (old, new)) in before.hands.iter().zip(&now.hands).enumerate() {
            let ids = hand_ids(hand);
            let mut binary = |id: u64, was: bool, is: bool| {
                if first || was != is {
                    out.push(Button { path_id: id, scalar: false, value: is as u32 as f32 });
                }
            };
            for (bit, id) in ids.clicks {
                binary(id, old.buttons & bit != 0, new.buttons & bit != 0);
            }
            for (bit, id) in ids.touches {
                binary(id, old.touches & bit != 0, new.touches & bit != 0);
            }
            let mut analog = |id: u64, was: f32, is: f32| {
                if first || was != is {
                    out.push(Button { path_id: id, scalar: true, value: is });
                }
            };
            analog(ids.trigger, old.trigger, new.trigger);
            analog(ids.grip, old.grip, new.grip);
            analog(ids.stick[0], old.stick[0], new.stick[0]);
            analog(ids.stick[1], old.stick[1], new.stick[1]);
        }
        self.last = Some(*now);
    }
}

/// What the display clock knows, from the client's frame timing reports. Times are on the
/// client's clock.
struct Display {
    /// A display time that the client predicted, or 0 before the first report
    next: Nanos,
    /// The negotiated full-rate period from `StreamParams::refresh_hz`
    nominal_period: Nanos,
    /// The current time between two display frames (1x full rate or 2x if the runtime halves cadence)
    period: Nanos,
    /// The average time from the last packet of a frame to the end of its decode, in ns
    decode: f64,
    /// The network times of the last frames, from the start of the send to the last packet, in ns
    network: VecDeque<Nanos>,
    /// Measured spans from the first slice's send start to decode end and display time, in ns.
    /// Constant clock-sync bias cancels out when `target_display` adds a span back to `client_now`.
    spans: VecDeque<UnplannedSpan>,
}

#[derive(Clone, Copy)]
struct UnplannedSpan {
    send_to_decode: Nanos,
    send_to_display: Nanos,
}

/// The network times that the estimate of a frame's arrival takes
const NETWORK_WINDOW: usize = 64;
/// The share of those frames that came within the estimate
const NETWORK_PERCENTILE: f64 = 0.9;
/// Joint percentile of `first_sent -> display_time` for unplanned game frames. One joint quantile
/// avoids summing separate upper tails of frame delivery and compositor lead.
const UNPLANNED_SPAN_PERCENTILE: f64 = 0.8;
/// Ignore implausible single-frame spans (such as after pause or wake).
const MAX_SEND_TO_DECODE_NS: Nanos = 200_000_000;
const MAX_SEND_TO_DISPLAY_NS: Nanos = 300_000_000;

impl Display {
    fn new(period: Nanos) -> Self {
        Self {
            next: 0,
            nominal_period: period,
            period,
            decode: 0.0,
            network: VecDeque::with_capacity(NETWORK_WINDOW),
            spans: VecDeque::with_capacity(NETWORK_WINDOW),
        }
    }

    fn note_network(&mut self, network: Nanos) {
        if self.network.len() == NETWORK_WINDOW {
            self.network.pop_front();
        }
        self.network.push_back(network);
    }

    fn note_span(&mut self, send_to_decode: Nanos, lead: Nanos) {
        let send_to_display = send_to_decode.saturating_add(lead);
        if send_to_decode > MAX_SEND_TO_DECODE_NS || send_to_display > MAX_SEND_TO_DISPLAY_NS {
            return;
        }
        if self.spans.len() == NETWORK_WINDOW {
            self.spans.pop_front();
        }
        self.spans.push_back(UnplannedSpan { send_to_decode, send_to_display });
    }

    fn clear_spans(&mut self) {
        self.spans.clear();
    }

    /// How long a frame takes from the start of its send to its last packet: the 90th percentile of
    /// the last frames. Half the round trip is the estimate before any frame. A frame of the eye
    /// stream moved at about 330 Mbps on a Quest 3's USB network and on a Wi-Fi 6 network (#97), so
    /// a frame of 175 KB took 4.5 ms over the cable and 6.5 ms over Wi-Fi. Half the round trip was
    /// 0.3 and 1.5 ms. A game's frames aimed for points that they could not make: 14 percent of them
    /// came late at 200 Mbps over the cable and 48 percent over Wi-Fi. With this estimate 1.2 percent
    /// came late at 120 Mbps over the cable and none over Wi-Fi.
    fn network_ns(&self, half_round_trip: Nanos) -> Nanos {
        percentile_by(&self.network, NETWORK_PERCENTILE, |&ns| ns).unwrap_or(half_round_trip)
    }

    /// Estimated time from sending the first slice until the headset finishes decoding all slices.
    /// Falls back to `network_ns + decode + DISPLAY_MARGIN` on cold start.
    fn send_to_decode_ns(&self, half_round_trip: Nanos) -> Nanos {
        percentile_by(&self.spans, UNPLANNED_SPAN_PERCENTILE, |s| s.send_to_decode).unwrap_or_else(|| {
            self.network_ns(half_round_trip) + self.decode as Nanos + DISPLAY_MARGIN.as_nanos() as Nanos
        })
    }

    /// Joint span from sending the first slice to the display time, in ns. It combines frame
    /// delivery time with compositor lead in one distribution.
    fn send_to_display_ns(&self) -> Option<Nanos> {
        percentile_by(&self.spans, UNPLANNED_SPAN_PERCENTILE, |s| s.send_to_display)
    }
}

fn percentile_by<T>(window: &VecDeque<T>, share: f64, key: impl Fn(&T) -> Nanos) -> Option<Nanos> {
    let n = window.len().min(NETWORK_WINDOW);
    if n == 0 {
        return None;
    }
    let mut sorted = [0u64; NETWORK_WINDOW];
    for (dst, src) in sorted[..n].iter_mut().zip(window.iter()) {
        *dst = key(src);
    }
    sorted[..n].sort_unstable();
    let index = ((n as f64 * share).ceil() as usize).clamp(1, n) - 1;
    Some(sorted[index])
}

/// The first point of the grid `origin + k * period` at or after `t`, for any whole `k`. The
/// origin is the newest display time that the headset reported. It lies ahead of a frame that is
/// quick, and the display shows frames at the points before it too. Taking the origin for every
/// such frame gave frames that the host sent within one report's interval the same target, a
/// point that the later frames could no longer make.
fn grid_at_or_after(origin: Nanos, period: Nanos, t: Nanos) -> Nanos {
    if period == 0 {
        return origin.max(t);
    }
    let (origin, period, t) = (i128::from(origin), i128::from(period), i128::from(t));
    let steps = (t - origin + period - 1).div_euclid(period);
    (origin + steps * period).max(0) as Nanos
}

/// Sums of what the client reported, since the last stats line.
#[derive(Default)]
struct Stats {
    started: Option<Instant>,
    frames: u32,
    /// From the tracking sample to the display, ms
    total: f64,
    /// From the tracking sample to the start of the send, ms
    pose_to_send: f64,
    network: f64,
    network_frames: u32,
    decode: f64,
    /// From the end of the decode to the take by the headset's frame loop, ms
    decode_queue: f64,
    /// From the take to the display time of the headset frame that shows the frame, ms
    vsync_wait: f64,
    sent_bytes: u64,
    sent_frames: u32,
    peak_frame_bytes: usize,
    data_packets: u64,
    parity_packets: u64,
    loss: LossReport,
    /// How far the host moved the poses of the frames that it sent, in ms. The count follows
    horizon: f64,
    horizon_frames: u32,
}

struct SentFrame {
    frame: u32,
    /// The host's clock when the first slice began sending (when `target_display` was chosen)
    first_sent: Nanos,
    /// The host's clock when the last slice began sending (for per-frame `network_ms`)
    sent: Nanos,
    /// The display time on the headset's clock chosen for this frame so all slices agree
    target_display: Nanos,
    /// Predicted `decode_end` on the headset's clock when `target_display` was chosen (0 for planned frames)
    expected_ready: Nanos,
}

/// The focus of the headset's app and when it began.
struct FocusState {
    focus: Focus,
    since: Instant,
    /// The session's count of sent frames when the focus began
    frames_at: u64,
}

/// The host's end of a connected client.
struct Session {
    link: HostLink,
    /// The authenticated public key of the connected headset
    client_key: [u8; KEY_LEN],
    /// The client reaches the host over a USB cable: `adb reverse` or the headset's USB network
    cable: bool,
    clock: Mutex<ClockSync>,
    history: Mutex<History>,
    input: Mutex<InputState>,
    display: Mutex<Display>,
    parity: Mutex<ParityController>,
    stats: Mutex<Stats>,
    /// What the frames did since the last look of the bitrate's control. The display lock keeps the
    /// counts of late and replaced frames.
    window: Mutex<LinkWindow>,
    /// The UDP sends that the system refused, at the last look of the bitrate's control
    refused_seen: AtomicU64,
    sent: Mutex<VecDeque<SentFrame>>,
    /// The display lock's planner. It learns the display grid in every case. The frame loop follows
    /// its plans only when `lock_on` is set.
    lock: Mutex<DisplayLock>,
    lock_on: bool,
    /// Measured game render-to-display horizon on the headset's clock (`game_pose.rs`)
    game_horizon: Mutex<crate::game_pose::GameHorizon>,
    /// Number of video slices per frame negotiated for this session (1 or 2)
    slices: u8,
    /// Tracks VideoToolbox LTR tokens per slice confirmed by `FrameTiming` (`ltr.rs`)
    ltr: Mutex<[crate::ltr::LtrTracker; 2]>,
    /// Accumulated sent bytes across slices of the current frame `(frame_index, bytes)` for peak reporting
    frame_bytes: Mutex<(u32, usize)>,
    /// The height of the headset's floor in its room, once the client says it
    floor: Mutex<cranvr_proto::space::FloorCalibration>,
    /// How much of the headset the app has. A client that never says is focused.
    focus: Mutex<FocusState>,
    /// The video frames that the session sent, to tell what a pause cost
    frames_sent: AtomicU64,
    /// The tracking features that the headset offered: none until it says so
    offered: Mutex<Features>,
    /// The tracking features that the host asked the headset for last. `None` before the first ask.
    asked: Mutex<Option<Features>>,
    /// The displays that the client shows as panels: their streams and pointers. They start after
    /// the session exists, because their threads share the session.
    displays: std::sync::OnceLock<Arc<displays::Displays>>,
    /// The client records its microphone for games: it can record, and this host keeps the ring.
    /// The ring is one for the process, so the session of a host with no ring stays out of it.
    microphone: bool,
    screen_capture: bool,
    media_sync: bool,
    client_capture: crate::client_capture::ClientCaptureReceiver,
    next_frame: AtomicU32,
    heard: Mutex<Instant>,
    /// Set when returning from `Focus::Hidden` so `ping_loop` runs fast pings to re-sync clocks
    fast_pings: AtomicBool,
    stopped: Mutex<bool>,
    wake: Condvar,
}

impl Session {
    fn new(link: HostLink, client_key: [u8; KEY_LEN], stream: &cranvr_proto::message::StreamParams, lock_on: bool, cable: bool) -> Self {
        let period = (1e9 / stream.refresh_hz.max(1.0) as f64) as Nanos;
        let udp = matches!(link.media, MediaPlan::Udp { .. });
        Self {
            link,
            client_key,
            cable,
            clock: Mutex::new(ClockSync::new()),
            history: Mutex::new(History::default()),
            input: Mutex::new(InputState::default()),
            display: Mutex::new(Display::new(period)),
            parity: Mutex::new(ParityController::new(if udp && !cable { PARITY_MIN } else { 0.0 }, PARITY_MAX)),
            stats: Mutex::new(Stats::default()),
            window: Mutex::new(LinkWindow { first: true, ..LinkWindow::default() }),
            refused_seen: AtomicU64::new(0),
            sent: Mutex::new(VecDeque::new()),
            lock: Mutex::new(DisplayLock::new(period)),
            lock_on,
            game_horizon: Mutex::new(crate::game_pose::GameHorizon::default()),
            slices: stream.slices.clamp(1, 2),
            ltr: Mutex::new([
                crate::ltr::LtrTracker::default(),
                crate::ltr::LtrTracker::default(),
            ]),
            frame_bytes: Mutex::new((u32::MAX, 0)),
            floor: Mutex::new(cranvr_proto::space::FloorCalibration::Uncalibrated),
            focus: Mutex::new(FocusState { focus: Focus::Focused, since: Instant::now(), frames_at: 0 }),
            frames_sent: AtomicU64::new(0),
            offered: Mutex::new(Features::NONE),
            asked: Mutex::new(None),
            displays: std::sync::OnceLock::new(),
            microphone: false,
            screen_capture: false,
            media_sync: false,
            client_capture: crate::client_capture::ClientCaptureReceiver::default(),
            next_frame: AtomicU32::new(0),
            heard: Mutex::new(Instant::now()),
            fast_pings: AtomicBool::new(false),
            stopped: Mutex::new(false),
            wake: Condvar::new(),
        }
    }

    fn is_hidden(&self) -> bool {
        self.focus.lock().unwrap().focus == Focus::Hidden
    }

    fn silent_for(&self) -> Duration {
        self.heard.lock().unwrap().elapsed()
    }

    fn silence_limit(&self) -> Duration {
        if self.is_hidden() { HIDDEN_SILENCE } else { SILENCE }
    }

    fn replaceable_by(&self, incoming_key: &[u8; KEY_LEN]) -> bool {
        if self.client_key == *incoming_key {
            self.is_hidden() || self.silent_for() >= SAME_KEY_SILENCE
        } else {
            self.is_hidden() && self.silent_for() > SILENCE
        }
    }

    /// The controllers' input came, with the hands that the app holds back from the game. The
    /// buttons that the game sees change go to the host's loop. A change of the held hands goes
    /// there too, for the hand that a pinch makes a controller of.
    fn on_input(&self, shared: &Shared, input: &Input, held: [bool; 2], counts: Counts) {
        let (buttons, held_before) = {
            let mut state = self.input.lock().unwrap();
            let before = state.held;
            let Some(buttons) = state.changes_held(input, held, counts) else {
                return;
            };
            (buttons, before)
        };
        if held != held_before {
            info!(
                "Native protocol: the app holds back {} from the game",
                match held {
                    [false, false] => "no hand",
                    [true, false] => "the left hand",
                    [false, true] => "the right hand",
                    [true, true] => "both hands",
                }
            );
            shared.emit(Event::Held(held));
        }
        if !buttons.is_empty() {
            shared.emit(Event::Buttons(buttons));
        }
    }

    /// Ends the session: the read loops return and the ping loop wakes.
    fn stop(&self) {
        *self.stopped.lock().unwrap() = true;
        self.wake.notify_all();
        self.link.duplex.close();
    }

    fn send_decoder_config(&self, config: Vec<u8>) {
        let message = HostMsg::DecoderConfig { stream: 0, codec: self.link.stream.codec, config };
        if let Err(e) = self.link.duplex.send_control(&message) {
            warn!("Native protocol: the decoder config did not go out: {e}");
        }
    }

    /// Whether the app on the headset has no input focus: the host sends no pictures and no sound.
    fn paused(&self) -> bool {
        !self.focus.lock().unwrap().focus.is_focused()
    }

    /// The app on the headset says how much of the headset it has. The client stops its tracking
    /// and input while it is not focused, so a button that the user held would stay down in the
    /// game: the host lets go of every button first. It then tells the frame loop, which stops the
    /// stream. The client keeps its connection and its pings, so the session lives on.
    fn on_focus(&self, shared: &Shared, focus: Focus) {
        let (before, lasted, frames) = {
            let mut state = self.focus.lock().unwrap();
            if state.focus == focus {
                return;
            }
            let sent = self.frames_sent.load(Ordering::Relaxed);
            let before = (state.focus, state.since.elapsed(), sent - state.frames_at);
            *state = FocusState { focus, since: Instant::now(), frames_at: sent };
            before
        };
        info!(
            "Native protocol: the headset's app {}. It was {} for {:.1} s, and the host sent {frames} video frames in that time",
            match focus {
                Focus::Focused => "has the input focus again: the stream goes on",
                Focus::Visible => "is visible without the input focus: the stream pauses",
                Focus::Hidden => "is hidden by the headset: the stream pauses",
            },
            match before {
                Focus::Focused => "focused",
                Focus::Visible => "visible without the input focus",
                Focus::Hidden => "hidden",
            },
            lasted.as_secs_f64(),
        );
        if !focus.is_focused() {
            let released = self.input.lock().unwrap().release();
            if !released.is_empty() {
                shared.emit(Event::Buttons(released));
            }
            // An app without the focus points at no panel
            shared.emit(Event::Held([false; 2]));
        }
        // The headset's decoders may have dropped what came while the app was away, so the next
        // pictures start from key frames
        if focus.is_focused() {
            if let Some(displays) = self.displays.get() {
                displays.request_key_frames();
            }
        }
        if before == Focus::Hidden && focus != Focus::Hidden {
            self.fast_pings.store(true, Ordering::Relaxed);
            self.wake.notify_all();
        }
        shared.emit(Event::Focus(focus));
    }

    /// Asks the headset for the tracking features that a game uses, within what it offers. The host
    /// asks again when the set changes, and sends nothing when the answer stays the same.
    fn apply_wish(&self, wish: Features) {
        let offered = *self.offered.lock().unwrap();
        let mut asked = self.asked.lock().unwrap();
        let Some(effective) = wish_to_send(wish, offered, *asked) else { return };
        *asked = Some(effective);
        match self.link.duplex.send_control(&HostMsg::TrackingWish(effective)) {
            Ok(()) => info!("Native protocol: the headset is asked for {}", describe(effective)),
            Err(e) => warn!("Native protocol: the tracking wish did not go out: {e}"),
        }
    }

    /// Whether the host asked the headset for the feature that `tracked` belongs to. A datagram of a
    /// feature that was not asked for is dropped.
    fn wished(&self, tracked: &Tracked) -> bool {
        let asked = self.asked.lock().unwrap().unwrap_or(Features::NONE);
        match tracked {
            Tracked::Body(_) => !asked.intersect(Features::BODY.union(Features::FULL_BODY)).is_empty(),
            other => asked.contains(other.feature()),
        }
    }

    /// The time on the headset's clock that is `now` on the host's.
    fn client_time(&self, now: Nanos) -> Option<Nanos> {
        self.clock.lock().unwrap().to_peer(now)
    }

    /// The time until the display's next refresh.
    fn until_next_vsync(&self) -> Option<Duration> {
        let now = self.client_time(now_ns())?;
        let display = self.display.lock().unwrap();
        (display.next != 0).then(|| Duration::from_nanos(grid_at_or_after(display.next, display.period, now) - now))
    }

    /// Returns the display target and predicted `decode_end` (`ready`) for an unplanned frame sent
    /// now, on the headset's clock. Uses the joint 80th-percentile `first_sent -> display_time`
    /// span once measured, falling back to `point_for(ready)` on cold start. Returns `(0, 0)` while
    /// clocks or display grid lack sync.
    fn target_display(&self, now: Nanos) -> (Nanos, Nanos) {
        let (Some(client_now), Some(estimate)) = (self.client_time(now), self.clock.lock().unwrap().estimate()) else {
            return (0, 0);
        };
        let (ready, earliest_display) = {
            let display = self.display.lock().unwrap();
            if display.next == 0 {
                return (0, 0);
            }
            let ready = client_now.saturating_add(display.send_to_decode_ns(estimate.rtt_ns / 2));
            let earliest = display.send_to_display_ns().map(|span| client_now.saturating_add(span));
            (ready, earliest)
        };
        let mut lock = self.lock.lock().unwrap();
        let target = match earliest_display {
            Some(earliest) => lock.point_for_earliest(earliest),
            None => lock.point_for(ready),
        };
        (target.unwrap_or(0), ready)
    }

    fn on_timing(&self, t: &FrameTiming) {
        let sent_times = {
            let sent = self.sent.lock().unwrap();
            sent.iter().rev().find(|s| s.frame == t.frame).map(|s| (s.first_sent, s.sent))
        };
        let first_sent_on_client = sent_times.and_then(|(first, _)| self.client_time(first));
        let sent_on_client = sent_times.and_then(|(_, last)| self.client_time(last));
        let gap = t.next_display_time.saturating_sub(t.display_time);
        let decode_ns = t.decode_end.saturating_sub(t.received);
        let network_ns = sent_on_client.map(|sent| t.received.saturating_sub(sent));
        {
            let mut display = self.display.lock().unwrap();
            let nominal = display.nominal_period;
            display.next = t.next_display_time;
            // Accept either full refresh cadence (1x) or half cadence (2x)
            let is_full = gap > nominal * 4 / 5 && gap < nominal * 6 / 5;
            let is_half = gap > nominal * 8 / 5 && gap < nominal * 12 / 5;
            if is_full || is_half {
                display.period = gap;
            }
            let decode = decode_ns as f64;
            display.decode = if display.decode == 0.0 { decode } else { display.decode * 0.9 + decode * 0.1 };
            if let Some(network) = network_ns {
                display.note_network(network);
            }
        }
        let ms = |ns: u64| ns as f64 / 1e6;
        let mut stats = self.stats.lock().unwrap();
        stats.started.get_or_insert_with(Instant::now);
        stats.frames += 1;
        stats.total += ms(t.display_time.saturating_sub(t.tracking_sample));
        stats.decode += ms(decode_ns);
        stats.decode_queue += ms(t.picked.saturating_sub(t.decode_end));
        stats.vsync_wait += ms(t.display_time.saturating_sub(t.picked));
        {
            let mut window = self.window.lock().unwrap();
            window.display_frames += 1;
            window.display_ms += ms(t.display_time.saturating_sub(t.tracking_sample));
        }
        if let Some(sent) = sent_on_client {
            let network = ms(network_ns.unwrap_or(0));
            stats.pose_to_send += ms(sent.saturating_sub(t.tracking_sample));
            stats.network += network;
            stats.network_frames += 1;
            let mut window = self.window.lock().unwrap();
            window.network_frames += 1;
            window.network_ms += network;
            window.network_max_ms = window.network_max_ms.max(network);
        }
        drop(stats);
        let cadence_switched = {
            let mut lock = self.lock.lock().unwrap();
            let switched = lock.on_pace_period(gap);
            if switched {
                info!("Native protocol: headset frame cadence switched to {:.1} Hz (period {:.2} ms)", 1e9 / gap as f64, gap as f64 / 1e6);
            }
            lock.on_report(&Report {
                sample: t.tracking_sample,
                decode_end: t.decode_end,
                picked: t.picked,
                display_time: t.display_time,
                network_ns,
                decode_ns: Some(decode_ns),
            });
            switched
        };
        if cadence_switched || first_sent_on_client.is_some() {
            let mut display = self.display.lock().unwrap();
            if cadence_switched {
                display.clear_spans();
            }
            if let Some(first_sent) = first_sent_on_client {
                if t.decode_end >= first_sent {
                    display.note_span(t.decode_end - first_sent, t.display_time.saturating_sub(t.picked));
                }
            }
        }
        {
            let mut horizon = self.game_horizon.lock().unwrap();
            if cadence_switched {
                horizon.reset_samples();
            }
            horizon.on_shown(t.tracking_sample, t.display_time);
        }
        let mut ltr = self.ltr.lock().unwrap();
        for tracker in ltr.iter_mut().take(self.slices as usize) {
            tracker.on_frame_confirmed(t.frame);
        }
    }

    fn on_loss(&self, report: &LossReport) {
        self.parity.lock().unwrap().on_report(report);
        let mut stats = self.stats.lock().unwrap();
        stats.loss.packets_expected += report.packets_expected;
        stats.loss.packets_received += report.packets_received;
        stats.loss.units_complete += report.units_complete;
        stats.loss.units_recovered += report.units_recovered;
        stats.loss.units_lost += report.units_lost;
        stats.loss.packets_recovered += report.packets_recovered;
    }
}

impl Native {
    /// The pose of a device at a tracking sample. With a `target` display time the pose moves by its
    /// velocities from the sample's display time to the target, as a frame shows it.
    fn pose(&self, device: Device, kind: HandPose, sample_ns: u64, target: Option<u64>) -> Option<DeviceMotion> {
        let session = self.shared.session()?;
        let history = session.history.lock().unwrap();
        let t = history.find(sample_ns)?;
        let mut motion = device_of(t, device, kind)?;
        // The pose is valid at the sample's display time. The frame shows at the target.
        if let Some(seconds) = target.and_then(|target| horizon_seconds(t.display_time, target)) {
            motion.pose = extrapolate(&motion, seconds);
        }
        let floor = *session.floor.lock().unwrap();
        Some(device_motion(motion, floor))
    }
}

impl Headset for Native {
    fn until_next_vsync(&self) -> Option<Duration> {
        self.shared.session()?.until_next_vsync()
    }

    fn display_period(&self) -> Option<Duration> {
        let session = self.shared.session()?;
        let period = session.lock.lock().unwrap().pace_period();
        Some(Duration::from_nanos(period))
    }

    fn motion(&self, device: Device, sample_ns: u64) -> Option<DeviceMotion> {
        self.pose(device, HandPose::Grip, sample_ns, None)
    }

    fn motion_at(&self, device: Device, sample_ns: u64, target: u64) -> Option<DeviceMotion> {
        self.pose(device, HandPose::Grip, sample_ns, Some(target))
    }

    fn aim_motion(&self, device: Device, sample_ns: u64) -> Option<DeviceMotion> {
        self.pose(device, HandPose::Aim, sample_ns, None)
    }

    fn aim_motion_at(&self, device: Device, sample_ns: u64, target: u64) -> Option<DeviceMotion> {
        self.pose(device, HandPose::Aim, sample_ns, Some(target))
    }

    fn sample_display_time(&self, sample_ns: u64) -> Option<u64> {
        let session = self.shared.session()?;
        let display_time = session.history.lock().unwrap().find(sample_ns)?.display_time;
        (display_time != 0).then_some(display_time)
    }

    fn game_horizon_s(&self, sample_ns: u64) -> Option<f32> {
        let session = self.shared.session()?;
        if let Some(measured) = session.game_horizon.lock().unwrap().median_seconds() {
            return Some(measured);
        }
        // Cold start before the first game FrameTiming arrives: estimate one game frame plus
        // network, decode and compositor lead ahead of the sample's display time.
        let sample_display = session.history.lock().unwrap().find(sample_ns)?.display_time;
        if sample_display == 0 {
            return None;
        }
        let client_now = session.client_time(now_ns())?;
        let rtt_half = session.clock.lock().unwrap().estimate().map_or(0, |e| e.rtt_ns / 2);
        let (net_decode, period) = {
            let display = session.display.lock().unwrap();
            (display.network_ns(rtt_half) + display.decode as Nanos, display.period)
        };
        let lead = session.lock.lock().unwrap().lead_ns();
        let expected_display = client_now + period + net_decode + lead + DISPLAY_MARGIN.as_nanos() as Nanos;
        horizon_seconds(sample_display, expected_display)
    }

    fn reset_game_horizon(&self) {
        if let Some(session) = self.shared.session() {
            session.game_horizon.lock().unwrap().clear();
        }
    }

    fn clear_in_flight(&self) {
        if let Some(session) = self.shared.session() {
            session.lock.lock().unwrap().clear_in_flight();
        }
    }

    fn frame_plan(&self) -> Option<FramePlan> {
        let session = self.shared.session()?;
        if !session.lock_on {
            return None;
        }
        let now = session.client_time(now_ns())?;
        let plan = session.lock.lock().unwrap().plan(now)?;
        Some(FramePlan { start_in: Duration::from_nanos(plan.start.saturating_sub(now)), target: plan.target, start: plan.start })
    }

    fn start_early(&self, plan: &FramePlan) -> bool {
        let Some(session) = self.shared.session() else { return false };
        let Some(now) = session.client_time(now_ns()) else { return false };
        let early = session.lock.lock().unwrap().starts_early(now, plan.start);
        early
    }

    fn frame_started(&self, target: u64, late: Duration) {
        if let Some(session) = self.shared.session() {
            session.lock.lock().unwrap().commit(target, late.as_nanos() as u64);
        }
    }

    /// The native client sends one pose per refresh. Its poses jitter by a few milliseconds, and
    /// a pose that comes early would lose its frame with the default share.
    fn pacer_ready(&self) -> f32 {
        0.5
    }

    fn wants_eye_poses(&self) -> bool {
        true
    }

    fn repeats_samples(&self) -> bool {
        true
    }

    fn set_decoder_config(&self, config: Vec<u8>) {
        if let Some(session) = self.shared.session() {
            *self.shared.decoder_config.lock().unwrap() = Some((session.link.stream.codec, config.clone()));
            session.send_decoder_config(config);
        }
    }

    fn next_frame_index(&self) -> u32 {
        self.shared
            .session()
            .map_or(0, |s| s.next_frame.fetch_add(1, Ordering::Relaxed))
    }

    fn send_frame(&self, frame: OutFrame) {
        let Some(session) = self.shared.session() else {
            return;
        };
        let (index, base_slice, rects): (u32, u8, Vec<Rect>) = match &frame.wire_slice {
            Some(ws) => (
                ws.frame,
                ws.slice,
                ws.rects
                    .iter()
                    .map(|r| Rect {
                        x: r[0],
                        y: r[1],
                        w: r[2],
                        h: r[3],
                    })
                    .collect(),
            ),
            None => (
                session.next_frame.fetch_add(1, Ordering::Relaxed),
                0,
                frame
                    .slices
                    .iter()
                    .map(|s| Rect {
                        x: s.rect[0],
                        y: s.rect[1],
                        w: s.rect[2],
                        h: s.rect[3],
                    })
                    .collect(),
            ),
        };
        let now = now_ns();
        // Multi-slice frames send each slice independently as soon as its encoder finishes.
        // Choose `target_display` and record the frame once on the first slice that reaches
        // `send_frame`, then reuse that target for sibling slices so `DisplayLock::point_for` is
        // never advanced twice for one frame.
        // Track the latest slice send time in `SentFrame::sent` so `network_ms = received - sent`
        // matches arrival of the final slice without folding slice 1's encode wait into transit.
        let (target_display, expected_ready, is_new_frame) = {
            let mut sent = session.sent.lock().unwrap();
            if let Some(existing) = sent.iter_mut().rev().find(|s| s.frame == index) {
                existing.sent = existing.sent.max(now);
                (existing.target_display, existing.expected_ready, false)
            } else {
                drop(sent);
                let (target, expected_ready) = frame
                    .plan
                    .map_or_else(|| session.target_display(now), |plan| (plan.target, 0));
                let mut sent = session.sent.lock().unwrap();
                if let Some(existing) = sent.iter_mut().rev().find(|s| s.frame == index) {
                    existing.sent = existing.sent.max(now);
                    (existing.target_display, existing.expected_ready, false)
                } else {
                    if sent.len() >= 64 {
                        sent.pop_front();
                    }
                    sent.push_back(SentFrame {
                        frame: index,
                        first_sent: now,
                        sent: now,
                        target_display: target,
                        expected_ready,
                    });
                    (target, expected_ready, true)
                }
            }
        };
        let parity = session.parity.lock().unwrap().clone();
        let floor = *session.floor.lock().unwrap();
        // A test of the bitrate's control drops the frames that a slower link would drop. Such a frame
        // counts as sent and never reaches the headset, as a lost one.
        let lost = !crate::test_bitrate::passes_cap(frame.slices.iter().map(|s| s.data.len()).sum());
        // A test of a slow link holds the send for the frame's time on it, as a TCP write over such a link waits
        if let Some(wait) = crate::test_bitrate::slow_wait(frame.slices.iter().map(|s| s.data.len()).sum()) {
            thread::sleep(wait);
        }
        let send_started = Instant::now();
        let mut sent_bytes = 0;
        let (mut data_packets, mut parity_packets) = (0u64, 0u64);
        let recovery_key = frame.idr || frame.ltr_refresh;
        for (i, slice) in frame.slices.iter().enumerate().filter(|_| !lost) {
            let meta = FrameMeta {
                stream: 0,
                frame: index,
                slice: base_slice + i as u8,
                key: recovery_key,
                tracking_sample: frame.sample_ns,
                target_display,
                sent: now,
                eye_poses: [proto_pose(&frame.eye_poses[0], floor), proto_pose(&frame.eye_poses[1], floor)],
                slices: rects.clone(),
            };
            match session.link.send_unit(&meta, &slice.data, &parity) {
                Ok(stats) => {
                    sent_bytes += stats.bytes;
                    data_packets += stats.data_packets as u64;
                    parity_packets += stats.parity_packets as u64;
                }
                Err(e) => {
                    error!("Native protocol: a frame did not go out: {e}");
                    session.stop();
                    return;
                }
            }
        }
        if !lost {
            if let Some(token) = frame.ltr_token {
                let slot = usize::from(base_slice).min(1);
                session.ltr.lock().unwrap()[slot].note_sent(index, token, send_started);
            }
        }
        if is_new_frame {
            // The planner counts the frame. A frame without a plan teaches it the lead only: the
            // frame's measured need would start at its send and read shorter than a planned frame's.
            let sample_display = session
                .history
                .lock()
                .unwrap()
                .find(frame.sample_ns)
                .map(|t| t.display_time)
                .unwrap_or(0);
            if frame.plan.is_none() && sample_display != 0 {
                session
                    .game_horizon
                    .lock()
                    .unwrap()
                    .note_sent(frame.sample_ns, sample_display);
            }
            if target_display != 0 {
                match frame.plan {
                    Some(plan) => session.lock.lock().unwrap().sent(
                        frame.sample_ns,
                        target_display,
                        plan.start,
                    ),
                    None => session
                        .lock
                        .lock()
                        .unwrap()
                        .sent_unplanned(frame.sample_ns, target_display, expected_ready),
                }
                if let Some(seconds) = horizon_seconds(sample_display, target_display) {
                    let mut stats = session.stats.lock().unwrap();
                    stats.horizon += f64::from(seconds) * 1e3;
                    stats.horizon_frames += 1;
                }
            }
            session.frames_sent.fetch_add(1, Ordering::Relaxed);
        }
        let combined_frame_bytes = {
            let mut acc = session.frame_bytes.lock().unwrap();
            if acc.0 == index {
                acc.1 += sent_bytes;
            } else {
                *acc = (index, sent_bytes);
            }
            acc.1
        };
        {
            let send_ms = send_started.elapsed().as_secs_f64() * 1e3;
            let mut window = session.window.lock().unwrap();
            if is_new_frame {
                window.sent_frames += 1;
            }
            window.sent_bytes += sent_bytes as u64;
            window.send_ms += send_ms;
            window.send_max_ms = window.send_max_ms.max(send_ms);
        }
        let mut stats = session.stats.lock().unwrap();
        if is_new_frame {
            stats.sent_frames += 1;
        }
        stats.sent_bytes += sent_bytes as u64;
        stats.peak_frame_bytes = stats.peak_frame_bytes.max(combined_frame_bytes);
        stats.data_packets += data_packets;
        stats.parity_packets += parity_packets;
    }

    fn frame_submitted(&self, _sample_ns: u64) {}

    fn take_link_window(&self) -> Option<LinkWindow> {
        let session = self.shared.session()?;
        let mut window = std::mem::take(&mut *session.window.lock().unwrap());
        let counts = session.lock.lock().unwrap().take_counts();
        (window.frames, window.late, window.replaced) = (counts.frames, counts.late, counts.replaced);
        let refused = session.link.duplex.dropped_sends();
        window.refused_sends = refused.saturating_sub(session.refused_seen.swap(refused, Ordering::Relaxed));
        window.cable = session.cable;
        Some(window)
    }

    fn link_is_cable(&self) -> Option<bool> {
        Some(self.shared.session()?.cable)
    }

    fn media_is_udp(&self) -> Option<bool> {
        Some(matches!(self.shared.session()?.link.media, MediaPlan::Udp { .. }))
    }

    fn datagrams_are_udp(&self) -> Option<bool> {
        Some(self.shared.session()?.link.duplex.has_udp())
    }

    fn take_ltr_acks_for(&self, slice: usize) -> Vec<i64> {
        let Some(session) = self.shared.session() else {
            return Vec::new();
        };
        let acks = session.ltr.lock().unwrap()[slice.min(1)].take_acknowledged();
        acks
    }

    fn request_ltr_recovery(&self) -> bool {
        let Some(session) = self.shared.session() else {
            return false;
        };
        let now = Instant::now();
        let mut ltr = session.ltr.lock().unwrap();
        if session.slices <= 1 {
            return ltr[0].request_recovery(now) == crate::ltr::Recovery::LtrRefresh;
        }
        // Both eye encoders must recover via LTR together, or both fall back to full IDR.
        let left_ok = ltr[0].request_recovery(now) == crate::ltr::Recovery::LtrRefresh;
        let right_ok = ltr[1].request_recovery(now) == crate::ltr::Recovery::LtrRefresh;
        if left_ok && right_ok {
            true
        } else {
            ltr[0].reset();
            ltr[1].reset();
            false
        }
    }

    fn reset_ltr(&self) {
        if let Some(session) = self.shared.session() {
            let mut ltr = session.ltr.lock().unwrap();
            ltr[0].reset();
            ltr[1].reset();
        }
    }

    fn send_haptics(&self, haptic: Haptic) {
        if let Some(session) = self.shared.session() {
            let message = cranvr_proto::message::Haptics {
                hand: haptic.hand as u8,
                duration_ns: haptic.duration.as_nanos() as u64,
                frequency: haptic.frequency,
                amplitude: haptic.amplitude,
            };
            session.link.duplex.send_datagram(&HostDatagram::Haptics(message)).ok();
        }
    }

    fn set_recording(&self, state: Recording) {
        *self.shared.recording.lock().unwrap() = state.clone();
        if let Some(session) = self.shared.session() {
            if let Err(e) = session.link.duplex.send_control(&HostMsg::Recording(state)) {
                warn!("Native protocol: the recording's state did not go out: {e}");
            }
        }
    }

    fn set_screenshot(&self, state: Screenshot) {
        *self.shared.screenshot.lock().unwrap() = state.clone();
        if let Some(session) = self.shared.session() {
            if let Err(e) = session.link.duplex.send_control(&HostMsg::Screenshot(state)) {
                warn!("Native protocol: the screenshot's state did not go out: {e}");
            }
        }
    }

    fn send_client_capture(&self, command: ClientCaptureCommand) -> bool {
        if let ClientCaptureCommand::SetAutoSync(on) = command {
            self.shared.auto_sync.store(on, Ordering::Relaxed);
        }
        let Some(session) = self.shared.session() else { return false };
        match session.link.duplex.send_control(&HostMsg::ClientCapture(command)) {
            Ok(()) => true,
            Err(e) => {
                warn!("Native protocol: client capture command did not go out: {e}");
                false
            }
        }
    }

    fn mac_screenshot(&self, out: std::path::PathBuf, crop: Option<crate::mac_capture::CropTarget>) {
        if let Some(cap) = &self.shared.mac_capture {
            cap.take_screenshot(out, crop);
        }
    }

    fn mac_record_start(&self, out: std::path::PathBuf, crop: Option<crate::mac_capture::CropTarget>) {
        if let Some(cap) = &self.shared.mac_capture {
            cap.start_recording(out, crop);
        }
    }

    fn mac_record_stop(&self) {
        if let Some(cap) = &self.shared.mac_capture {
            cap.stop_recording();
        }
    }

    fn set_game_scale(&self, scale: f32) {
        self.shared.emit(Event::GameScale(scale));
    }

    fn set_audio_output(&self, output: AudioOutput) {
        self.shared.emit(Event::AudioOutput(output));
    }

    fn set_game_screen(&self, screen: Option<GameScreen>) {
        *self.shared.game_screen.lock().unwrap() = screen.clone();
        if let Some(session) = self.shared.session() {
            if let Err(e) = session.link.duplex.send_control(&HostMsg::GameScreen(screen)) {
                warn!("Native protocol: the game's screen did not go out: {e}");
            }
        }
    }

    fn set_tracking_wish(&self, wish: Features) {
        *self.shared.wish.lock().unwrap() = wish;
        if let Some(session) = self.shared.session() {
            session.apply_wish(wish);
        }
    }

    fn send_menu(&self, menu: &str) {
        if let Some(session) = self.shared.session() {
            if let Err(e) = session.link.duplex.send_control(&HostMsg::Menu(menu.to_owned())) {
                warn!("Native protocol: the console's menu did not go out: {e}");
            }
        }
    }

    fn send_menu_status(&self, status: &str) {
        if let Some(session) = self.shared.session() {
            if let Err(e) = session.link.duplex.send_control(&HostMsg::MenuStatus(status.to_owned())) {
                warn!("Native protocol: the console's state did not go out: {e}");
            }
        }
    }

    fn send_headset_request(&self, request: &str) -> bool {
        let Some(session) = self.shared.session() else { return false };
        match session.link.duplex.send_control(&HostMsg::HeadsetRequest(request.to_owned())) {
            Ok(()) => true,
            Err(e) => {
                warn!("Native protocol: the app's request to the headset did not go out: {e}");
                false
            }
        }
    }

    fn set_headset_counters(&self, on: bool) {
        if self.shared.counters.swap(on, Ordering::Relaxed) == on {
            return;
        }
        info!("Native protocol: the Mac window {} the headset's counters", if on { "shows" } else { "hides" });
        let request = if on { COUNTERS_ON } else { COUNTERS_OFF };
        if let Some(session) = self.shared.session() {
            if let Err(e) = session.link.duplex.send_control(&HostMsg::HeadsetRequest(request.into())) {
                warn!("Native protocol: the headset counters wish did not go out: {e}");
            }
        }
    }

    fn open_menu(&self) -> bool {
        let Some(session) = self.shared.session() else { return false };
        match session.link.duplex.send_control(&HostMsg::OpenMenu) {
            Ok(()) => true,
            Err(e) => {
                warn!("Native protocol: the request to open the hand menu did not go out: {e}");
                false
            }
        }
    }

    fn disconnect_key(&self, key: &[u8; KEY_LEN]) -> bool {
        let Some(session) = self.shared.session().filter(|session| session.link.client_key == *key) else {
            return false;
        };
        session.link.duplex.send_control(&HostMsg::Bye).ok();
        session.stop();
        true
    }

    fn take_stats(&self) -> Option<Value> {
        let session = self.shared.session()?;
        let stats = std::mem::take(&mut *session.stats.lock().unwrap());
        let seconds = stats.started?.elapsed().as_secs_f64();
        if stats.frames == 0 {
            return None;
        }
        let n = stats.frames as f64;
        let fps = stats.frames as f64 / seconds;
        let rtt_ms = session.clock.lock().unwrap().estimate().map_or(0.0, |e| e.rtt_ns as f64 / 1e6);
        let lost = stats.loss.packets_expected.saturating_sub(stats.loss.packets_received);
        let loss_pct = if stats.loss.packets_expected > 0 { 100.0 * lost as f64 / stats.loss.packets_expected as f64 } else { 0.0 };
        let sent_frames = stats.sent_frames.max(1) as f64;
        let slots = session.lock.lock().unwrap().take_stats();
        let game_horizon_ms = session
            .game_horizon
            .lock()
            .unwrap()
            .median_seconds()
            .map(|s| f64::from(s) * 1e3);
        let (ltr_refreshes, idr_recoveries) = session.ltr.lock().unwrap()[0].take_counts();
        let _ = session.ltr.lock().unwrap()[1].take_counts();
        let share = |n: u32| 100.0 * f64::from(n) / f64::from(slots.frames().max(1));
        Some(json!({
            "lock": session.lock_on,
            "ltr_refreshes": ltr_refreshes,
            "idr_recoveries": idr_recoveries,
            "slot_on_target_pct": share(slots.on_time),
            "slot_late_pct": share(slots.late),
            "slot_early_pct": share(slots.early),
            "slot_replaced_pct": share(slots.replaced),
            "lock_skipped_points": slots.skipped_points,
            "lock_late_start_ms": slots.late_start_ms,
            "lock_late_start_max_ms": slots.late_start_max_ms,
            "lock_need_ms": slots.need_ms,
            "lock_need_p10_ms": slots.need_p10_ms,
            "lock_need_p50_ms": slots.need_p50_ms,
            "lock_lead_ms": slots.lead_ms,
            "lock_margin_ms": slots.margin_ms,
            "horizon_ms": stats.horizon / f64::from(stats.horizon_frames.max(1)),
            "game_horizon_ms": game_horizon_ms,
            "frames": stats.frames,
            "client_fps": fps,
            "video_mbps": stats.sent_bytes as f64 * 8.0 / seconds / 1e6,
            "peak_frame_mbps": stats.peak_frame_bytes as f64 * 8.0 * fps / 1e6,
            "total_ms": stats.total / n,
            "pose_to_send_ms": stats.pose_to_send / stats.network_frames.max(1) as f64,
            "network_ms": stats.network / stats.network_frames.max(1) as f64,
            "decode_ms": stats.decode / n,
            "decode_queue_ms": stats.decode_queue / n,
            "vsync_wait_ms": stats.vsync_wait / n,
            "rtt_ms": rtt_ms,
            "loss_pct": loss_pct,
            "units_lost": stats.loss.units_lost,
            "units_recovered": stats.loss.units_recovered,
            "packets_recovered": stats.loss.packets_recovered,
            "parity_pct": 100.0 * stats.parity_packets as f64 / stats.data_packets.max(1) as f64,
            "frame_kb": stats.sent_bytes as f64 / sent_frames / 1000.0,
        }))
    }
}

#[cfg(test)]
#[path = "../tests/native.rs"]
mod tests;
