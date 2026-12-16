//! Streams NVENC-encoded stereo frames to a Quest headset over `cranvr-proto`.

use crate::annex_b::{inspect_access_unit, CodecKind, ParameterSets};
use crate::audio_receiver::{AUDIO_BYTES_PER_FRAME, AUDIO_FRAMES_PER_DATAGRAM, AUDIO_SAMPLE_RATE};
use crate::capture_controller::{CaptureController, EncodedVideoUnit};
use crate::console_menu::{handle_console_request, send_menu, send_menu_status, ConsoleStatus};
use crate::desktop_backend::{DesktopBackend, MicrophoneSink};
use crate::desktop_stream::DesktopSession;
use crate::nvenc_client::{
    EncodeOutput, NvencCodec, NvencError, NvencFormat, NvencInit, NvencSession,
};
use crate::runtime_link::{GameEvent, GameHaptic, RuntimeLink};
use crate::slot_receiver::{SlotReceiver, MAX_SLOTS};
use cranvr_common::inputs::*;
use cranvr_proto::{
    clock::{now_ns, ClockSync},
    discovery,
    fec::ParityController,
    identity::{fingerprint, Identity},
    link::{HostLink, HostListener, Incoming, MediaMode, Pending},
    media::{FrameMeta, DEFAULT_SHARD_LEN, MAX_SHARD_LEN},
    message::{
        buttons, negotiate, Audio, AudioFormat, ClientDatagram, ClientMsg, Focus, HandInput,
        Haptics, HostDatagram, HostMsg, HostWishes, Input, Pong, RejectReason, Tracking,
        MAX_AUDIO_BYTES,
    },
    space::{FloorCalibration, RoomTracker},
    wire::{Codec, Error as ProtoError, Nanos, Pose, Rect},
    PROTOCOL_VERSION,
};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;

const PARITY_MIN: f32 = 0.05;
const PARITY_MAX: f32 = 0.50;
/// Delay before announcing `HostMsg::GameRuns(false)` after a runtime TCP disconnect so SteamVR's
/// brief `HostLink::Reconnect()` when a game attaches (~500 ms) does not flash the headset into
/// passthrough or tear down its swapchains.
const GAME_EXIT_GRACE: Duration = Duration::from_secs(2);

/// Configuration for [`StreamServer`].
#[derive(Clone, Debug)]
pub struct HostConfig {
    pub bind_addr: SocketAddr,
    pub host_name: String,
    pub discovery_port: Option<u16>,
    pub fps: f32,
    pub eye_width: u32,
    pub bitrate_bps: u64,
    pub codec: NvencCodec,
    pub tcp_media: bool,
    pub audio: bool,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            bind_addr: ([0, 0, 0, 0], 9950).into(),
            host_name: String::from("CranOS VR"),
            discovery_port: None,
            fps: 90.0,
            eye_width: 1024,
            bitrate_bps: 80_000_000,
            codec: NvencCodec::Hevc,
            tcp_media: false,
            audio: false,
        }
    }
}

/// Counters and headset-reported latency stats captured for one active streaming session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionStats {
    /// Encoded frames submitted to the link. UDP can refuse individual packets.
    pub frames_sent: u64,
    /// Data and parity packets for those frames, including refused sends.
    pub media_packets: u64,
    /// Local UDP send refusals across the session, including audio and control.
    pub udp_refused: u64,
    pub keyframes_sent: u64,
    pub decoder_configs_sent: u64,
    pub tracking_samples: u64,
    pub input_events: u64,
    pub haptics_sent: u64,
    pub last_encode_us: u32,
    pub timing_samples: u64,
    pub last_decode_us: u32,
    pub last_pose_to_display_us: u32,
    pub mean_pose_to_display_us: u32,
    pub min_pose_to_display_us: u32,
    pub max_pose_to_display_us: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct TimingStats {
    samples: u64,
    last_decode_us: u32,
    last_pose_to_display_us: u32,
    sum_pose_to_display_us: u64,
    min_pose_to_display_us: u32,
    max_pose_to_display_us: u32,
}

impl TimingStats {
    fn record(&mut self, decode_us: u32, pose_to_display_us: u32) {
        if self.samples == 0 {
            self.min_pose_to_display_us = pose_to_display_us;
            self.max_pose_to_display_us = pose_to_display_us;
        } else {
            self.min_pose_to_display_us = self.min_pose_to_display_us.min(pose_to_display_us);
            self.max_pose_to_display_us = self.max_pose_to_display_us.max(pose_to_display_us);
        }
        self.samples = self.samples.saturating_add(1);
        self.last_decode_us = decode_us;
        self.last_pose_to_display_us = pose_to_display_us;
        self.sum_pose_to_display_us = self
            .sum_pose_to_display_us
            .saturating_add(u64::from(pose_to_display_us));
    }

    fn mean_pose_to_display_us(&self) -> u32 {
        self.sum_pose_to_display_us
            .checked_div(self.samples)
            .unwrap_or(0)
            .min(u64::from(u32::MAX)) as u32
    }
}

/// Errors produced by [`StreamServer`].
#[derive(Debug, Error)]
pub enum StreamError {
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),
    #[error("NVENC worker error: {0}")]
    Nvenc(#[from] NvencError),
    #[error("client rejected: {0:?}")]
    Rejected(RejectReason),
    #[error("no active headset session")]
    NoSession,
}

struct SessionState {
    link: Arc<HostLink>,
    parity: Mutex<ParityController>,
    clock: Mutex<ClockSync>,
    room: Mutex<RoomTracker<64>>,
    latest_tracking: Mutex<Option<Tracking>>,
    force_idr: AtomicBool,
    focused: AtomicBool,
    game_runs: AtomicBool,
    frame_index: AtomicU32,
    audio_sequence: AtomicU32,
    frames_sent: AtomicU64,
    media_packets: AtomicU64,
    keyframes_sent: AtomicU64,
    decoder_configs_sent: AtomicU64,
    tracking_samples: AtomicU64,
    input_events: AtomicU64,
    haptics_sent: AtomicU64,
    last_encode_us: AtomicU32,
    timing: Mutex<TimingStats>,
    capture: Arc<CaptureController>,
    desktop: Mutex<Option<DesktopSession>>,
    backend: Option<Arc<dyn DesktopBackend>>,
    mic_sink: Option<Arc<dyn MicrophoneSink>>,
    mic_wanted: AtomicBool,
    client_mic_capable: bool,
}

const _: () = assert!(AUDIO_FRAMES_PER_DATAGRAM * AUDIO_BYTES_PER_FRAME <= MAX_AUDIO_BYTES);

impl SessionState {
    fn set_game_runs(&self, running: bool) -> Result<(), StreamError> {
        if self.game_runs.load(Ordering::Acquire) != running {
            self.link
                .duplex
                .send_control(&HostMsg::GameRuns(running))?;
            self.game_runs.store(running, Ordering::Release);
        }
        Ok(())
    }

    fn send_audio_pcm(&self, pcm: &[u8]) -> usize {
        self.capture.on_audio_pcm(pcm);
        if self.link.duplex.is_closed() || !self.focused.load(Ordering::Relaxed) {
            return 0;
        }
        let total_frames = pcm.len() / AUDIO_BYTES_PER_FRAME;
        if total_frames == 0 {
            return 0;
        }
        let arrived = now_ns();
        let chunk_bytes = if total_frames * AUDIO_BYTES_PER_FRAME <= MAX_AUDIO_BYTES {
            total_frames * AUDIO_BYTES_PER_FRAME
        } else {
            AUDIO_FRAMES_PER_DATAGRAM * AUDIO_BYTES_PER_FRAME
        };
        let mut first_frame = 0usize;
        let mut sent_frames = 0usize;
        for chunk in pcm[..total_frames * AUDIO_BYTES_PER_FRAME].chunks(chunk_bytes) {
            let frames = chunk.len() / AUDIO_BYTES_PER_FRAME;
            if frames == 0 {
                break;
            }
            let behind =
                ((total_frames - first_frame) as f64 / f64::from(AUDIO_SAMPLE_RATE) * 1e9) as u64;
            let msg = Audio {
                sequence: self.audio_sequence.fetch_add(1, Ordering::Relaxed),
                host_time: arrived.saturating_sub(behind),
                pcm: chunk.to_vec(),
            };
            if self
                .link
                .duplex
                .send_datagram(&HostDatagram::Audio(msg))
                .is_err()
            {
                break;
            }
            sent_frames += frames;
            first_frame += frames;
        }
        sent_frames
    }
}

/// Shared handle letting an out-of-band audio capture thread forward PCM to the current headset.
#[derive(Clone, Default)]
pub struct AudioSlot {
    current: Arc<Mutex<Option<Arc<SessionState>>>>,
}

impl AudioSlot {
    /// Sends interleaved 48 kHz 16-bit stereo PCM frames to the currently focused headset session.
    /// Returns the number of stereo frames forwarded (`0` when no focused headset is connected).
    pub fn send_pcm(&self, pcm: &[u8]) -> usize {
        let Some(state) = self.current.lock().unwrap().clone() else {
            return 0;
        };
        state.send_audio_pcm(pcm)
    }

    fn set(&self, state: Option<Arc<SessionState>>) {
        *self.current.lock().unwrap() = state;
    }
}

/// Reason [`run_session_loop`] exited for the current headset session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionOutcome {
    /// The game runtime disconnected or the event channel closed cleanly.
    Disconnected,
    /// Synchronizing swapchain slots with the NVENC backend failed before submission.
    SlotSyncFailed,
    /// The NVENC backend synchronously rejected an encode request; the frame was safely retired.
    EncodeRejected,
    /// The encoder may still read the slot. Only a confirmed shutdown permits reuse.
    AmbiguousEncodeError { frame_number: u64, retired: bool },
    /// Network transmission to the headset failed AFTER NVENC finished encoding; the frame was
    /// already safely retired.
    NetworkFailed,
}

/// Waits for a headset connection while continuing to retire incoming runtime frames so SteamVR /
/// VR games never stall on their finite swapchain slots while waiting for initial connect or
/// headset reconnect.
///
/// Logical `SwapchainDestroyed` events are intentionally not allowed to clear `slots`: SteamVR's
/// `driver_cranvr` sends `DESTROY_SWAPCHAIN` + `CREATE_SWAPCHAIN` after `HostLink::Reconnect()`
/// while keeping the same underlying Vulkan output textures alive, and `libcranvr_vk_layer.so`
/// already unregisters individual slots on actual `vkDestroyImage` / `vkFreeMemory` / device teardown.
pub fn accept_one_draining_runtime(
    server: &mut StreamServer,
    runtime: &Arc<RuntimeLink>,
    rx: &mut Receiver<GameEvent>,
    _slots: &SlotReceiver,
) -> Result<NvencInit, StreamError> {
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let stop_ref = &stop;
        scope.spawn(move || {
            while !stop_ref.load(Ordering::Acquire) {
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(GameEvent::Frame(frame)) => {
                        runtime.frame_consumed(frame.number);
                    }
                    Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        let res = server.accept_one(Some(Arc::clone(runtime)));
        stop.store(true, Ordering::Release);
        res
    })
}

fn log_session_stats(tag: &str, stats: SessionStats, elapsed: Duration) {
    let secs = elapsed.as_secs_f64().max(0.001);
    let fps = stats.frames_sent as f64 / secs;
    eprintln!(
        "nvenc-host {tag}: frames={} fps={:.1} encode_us={} media_packets={} udp_refused={} tracking={} inputs={} haptics={} timing_n={} decode_ms={:.2} pose_to_display_ms={:.2}/{:.2}/{:.2}",
        stats.frames_sent,
        fps,
        stats.last_encode_us,
        stats.media_packets,
        stats.udp_refused,
        stats.tracking_samples,
        stats.input_events,
        stats.haptics_sent,
        stats.timing_samples,
        f64::from(stats.last_decode_us) / 1000.0,
        f64::from(stats.mean_pose_to_display_us) / 1000.0,
        f64::from(stats.min_pose_to_display_us) / 1000.0,
        f64::from(stats.max_pose_to_display_us) / 1000.0,
    );
}

/// Drives one active headset streaming session from BasaltVR [`GameEvent`]s while enforcing
/// swapchain frame-retirement safety across slot sync failures, stale slots, synchronous encoder
/// rejections, network errors, and ambiguous NVENC timeouts.
///
/// - Frames rejected before NVENC submission or synchronously rejected by the encoder are retired
///   immediately via [`RuntimeLink::frame_consumed`].
/// - Frames that complete NVENC encoding are retired immediately after the encoder finishes,
///   before network I/O, so a failed headset send still releases the swapchain slot once.
/// - On `STALE_SLOT` (`status == 4`), any direct `virtio-gpu` resource handle for that slot is
///   evicted from `slots` (requiring fresh producer registration), the frame is retired, and the
///   session continues cleanly.
/// - Transport errors and unconfirmed encode replies require a successful
///   `confirm_teardown(nvenc)` before the runtime can reuse the slot.
pub fn run_session_loop<N: NvencSession>(
    server: &mut StreamServer,
    runtime: &RuntimeLink,
    rx: &Receiver<GameEvent>,
    slots: &SlotReceiver,
    nvenc: &mut N,
    mut sync_slots: impl FnMut(&mut N, &mut [u64; MAX_SLOTS]) -> Result<(), NvencError>,
    mut confirm_teardown: impl FnMut(&mut N) -> bool,
) -> SessionOutcome {
    let mut synced = [0u64; MAX_SLOTS];
    if let Err(err) = sync_slots(nvenc, &mut synced) {
        eprintln!("NVENC slot sync failed: {err}");
        return SessionOutcome::SlotSyncFailed;
    }
    if runtime.is_connected() {
        let _ = server.set_game_runs(true);
    }
    let session_start = Instant::now();
    let mut last_log = session_start;
    let mut runtime_disconnected_at: Option<Instant> = None;
    let outcome = loop {
        if last_log.elapsed() >= Duration::from_secs(5) {
            let stats = server.stats();
            log_session_stats("stats", stats, session_start.elapsed());
            let secs = session_start.elapsed().as_secs_f64().max(0.001) as f32;
            let fps = stats.frames_sent as f32 / secs;
            server.send_menu_status(&ConsoleStatus {
                refresh: server.config.fps,
                fps,
                game_fps: fps,
                latency_ms: (stats.timing_samples > 0)
                    .then_some(stats.last_pose_to_display_us as f32 / 1000.0),
                mbps: None,
                mbps_set: Some(server.config.bitrate_bps as f32 / 1_000_000.0),
                game: None,
            });
            last_log = Instant::now();
        }
        server.poll_microphone_wish();
        if runtime_disconnected_at.is_some_and(|at| at.elapsed() >= GAME_EXIT_GRACE) {
            runtime_disconnected_at = None;
            let _ = server.set_game_runs(false);
        }
        let event = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => {
                if server.is_session_closed() {
                    break SessionOutcome::NetworkFailed;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = server.set_game_runs(false);
                break SessionOutcome::Disconnected;
            }
        };
        match event {
            GameEvent::Frame(frame) => {
                runtime_disconnected_at = None;
                let mut retired = false;
                let mut retire_once = || {
                    if !retired {
                        retired = true;
                        runtime.frame_consumed(frame.number);
                    }
                };
                if let Err(err) = sync_slots(nvenc, &mut synced) {
                    eprintln!("NVENC slot sync failed: {err}");
                    retire_once();
                    break SessionOutcome::SlotSyncFailed;
                }
                let slot = frame.slot();
                if !slots.has_slot(slot) {
                    retire_once();
                    continue;
                }
                let poses = server.lower_frame_eye_poses(frame.tracking_ns, frame.submitted_eye_poses());
                match server.encode_and_send_slot_with_release(
                    nvenc,
                    slot,
                    poses,
                    frame.tracking_ns,
                    &mut retire_once,
                ) {
                    Ok(_) => {
                        retire_once();
                    }
                    Err(StreamError::Nvenc(NvencError::InvalidSlot(_))) => {
                        retire_once();
                    }
                    Err(StreamError::Nvenc(NvencError::StaleSlot(stale_slot))) => {
                        if let Some(&gen_id) = synced.get(stale_slot as usize) {
                            let _ = slots.invalidate_resource_slot(stale_slot, gen_id);
                        }
                        retire_once();
                    }
                    Err(StreamError::Nvenc(NvencError::WorkerStatus { .. })) => {
                        retire_once();
                        break SessionOutcome::EncodeRejected;
                    }
                    Err(StreamError::Nvenc(err)) => {
                        eprintln!("ambiguous NVENC failure for frame {}: {err}", frame.number);
                        if confirm_teardown(nvenc) {
                            retire_once();
                        }
                        break SessionOutcome::AmbiguousEncodeError {
                            frame_number: frame.number,
                            retired,
                        };
                    }
                    Err(StreamError::Proto(err)) => {
                        eprintln!("headset network send failed: {err}");
                        // Encode already completed before network I/O; ensure slot was retired.
                        retire_once();
                        break SessionOutcome::NetworkFailed;
                    }
                    Err(StreamError::NoSession | StreamError::Rejected(_)) => {
                        retire_once();
                        break SessionOutcome::NetworkFailed;
                    }
                }
            }
            GameEvent::Connected { .. } => {
                runtime_disconnected_at = None;
                let _ = server.set_game_runs(true);
                server.request_keyframe();
            }
            GameEvent::SwapchainDestroyed { .. } => {
                // Keep live VRAM slots intact: SteamVR's driver_cranvr re-announces its logical
                // swapchain ID via DESTROY_SWAPCHAIN + CREATE_SWAPCHAIN after HostLink::Reconnect()
                // without recreating the underlying Vulkan textures. Only sync real layer unregisters.
                let _ = sync_slots(nvenc, &mut synced);
            }
            GameEvent::Haptic(haptic) => {
                let _ = server.send_haptic(haptic);
            }
            GameEvent::Disconnected => {
                // Keep the headset session and NVENC alive across runtime reconnects (for example
                // SteamVR's HostLink::Reconnect() when a game attaches). Announce GameRuns(false)
                // only after GAME_EXIT_GRACE elapses without a reconnect.
                runtime_disconnected_at = Some(Instant::now());
            }
            _ => {}
        }
    };
    log_session_stats("session_end", server.stats(), session_start.elapsed());
    outcome
}

/// Runs one connected headset session without a VR game runtime (virtual desktop, lifted windows,
/// cutouts, recording, screenshots and microphone only) until the headset disconnects.
pub fn run_desktop_only_loop(server: &mut StreamServer) {
    let mut last_status = Instant::now();
    while !server.is_session_closed() {
        server.poll_microphone_wish();
        if last_status.elapsed() >= Duration::from_secs(1) {
            server.send_menu_status(&ConsoleStatus {
                refresh: server.config.fps,
                fps: 0.0,
                game_fps: 0.0,
                latency_ms: None,
                mbps: None,
                mbps_set: Some(server.config.bitrate_bps as f32 / 1_000_000.0),
                game: None,
            });
            last_status = Instant::now();
        }
        thread::sleep(Duration::from_millis(50));
    }
    server.close_session();
}

enum Acceptor {
    Direct(HostListener),
    Dual {
        local_v4: SocketAddr,
        local_v6: SocketAddr,
        public_key: [u8; 32],
        rx: Option<Receiver<Result<Pending, ProtoError>>>,
        stop: Arc<AtomicBool>,
        handles: Vec<thread::JoinHandle<()>>,
    },
}

fn spawn_accept_thread(
    name: &str,
    listener: HostListener,
    tx: mpsc::SyncSender<Result<Pending, ProtoError>>,
    stop: Arc<AtomicBool>,
) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let conn = match listener.connecting() {
                    Ok(c) => c,
                    Err(err) => {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        if tx.send(Err(err)).is_err() {
                            break;
                        }
                        continue;
                    }
                };
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if tx.send(listener.handshake(conn)).is_err() {
                    break;
                }
            }
        })
        .ok()
}

struct DiscoveryService {
    v4_addr: Option<SocketAddr>,
    v6_addr: Option<SocketAddr>,
    stop: Arc<AtomicBool>,
    handles: Vec<thread::JoinHandle<()>>,
}

impl DiscoveryService {
    fn start(port: u16, tcp_port: u16, public_key: &[u8; 32], host_name: &str) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let answer = discovery::Answer {
            version: PROTOCOL_VERSION,
            port: tcp_port,
            fingerprint: fingerprint(public_key),
            nonce: 0,
            name: host_name.to_owned(),
        };
        let mut handles = Vec::new();
        let v4_addr = match discovery::Responder::bind(port) {
            Ok(responder) => {
                let addr = responder.local_addr().ok();
                let stop_c = Arc::clone(&stop);
                let ans_c = answer.clone();
                if let Ok(h) = thread::Builder::new()
                    .name("nvenc-discovery-v4".into())
                    .spawn(move || responder.run(&stop_c, &ans_c))
                {
                    handles.push(h);
                    addr
                } else {
                    None
                }
            }
            Err(err) => {
                eprintln!("cranvr-nvenc-host: IPv4 discovery unavailable on UDP port {port}: {err}");
                None
            }
        };
        let v6_addr = match discovery::Responder::bind_ipv6(port) {
            Ok(responder) => {
                let addr = responder.local_addr().ok();
                let stop_c = Arc::clone(&stop);
                let ans_c = answer;
                if let Ok(h) = thread::Builder::new()
                    .name("nvenc-discovery-v6".into())
                    .spawn(move || responder.run(&stop_c, &ans_c))
                {
                    handles.push(h);
                    addr
                } else {
                    None
                }
            }
            Err(err) => {
                eprintln!("cranvr-nvenc-host: IPv6 discovery unavailable on UDP port {port}: {err}");
                None
            }
        };
        Self {
            v4_addr,
            v6_addr,
            stop,
            handles,
        }
    }
}

impl Drop for DiscoveryService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Hosts one authenticated Quest headset connection and encodes frames through [`NvencSession`].
pub struct StreamServer {
    acceptor: Acceptor,
    discovery: Option<DiscoveryService>,
    config: HostConfig,
    session: Option<Arc<SessionState>>,
    audio_slot: AudioSlot,
    desktop_backend: Option<Arc<dyn DesktopBackend>>,
    mic_sink: Option<Arc<dyn MicrophoneSink>>,
    params: ParameterSets,
    param_scratch: Vec<u8>,
    bitstream_buf: Vec<u8>,
}

impl StreamServer {
    /// Binds the TCP listener(s) (and optional LAN/USB UDP discovery responders) with `identity`
    /// and `config`.
    ///
    /// When `config.bind_addr` is unspecified IPv4 (`0.0.0.0:port`), an IPv6-only listener on
    /// `[::]:port` is also bound automatically so headsets on a USB CDC-NCM link-local network
    /// reach the same server alongside Wi-Fi IPv4 clients.
    pub fn bind(config: HostConfig, identity: Identity) -> Result<Self, StreamError> {
        let listener = HostListener::bind(config.bind_addr, identity.clone())?;
        let local_addr = listener.local_addr()?;
        let public_key = listener.public_key();
        let acceptor = if config.bind_addr.ip().is_unspecified() && config.bind_addr.is_ipv4() {
            match HostListener::bind_ipv6(local_addr.port(), identity) {
                Ok(v6_listener) => match v6_listener.local_addr() {
                    Ok(local_v6) => {
                        let (tx, rx) = mpsc::sync_channel(1);
                        let stop = Arc::new(AtomicBool::new(false));
                        let mut handles = Vec::with_capacity(2);
                        if let Some(h) = spawn_accept_thread(
                            "nvenc-accept-v4",
                            listener,
                            tx.clone(),
                            Arc::clone(&stop),
                        ) {
                            handles.push(h);
                        }
                        if let Some(h) = spawn_accept_thread(
                            "nvenc-accept-v6",
                            v6_listener,
                            tx,
                            Arc::clone(&stop),
                        ) {
                            handles.push(h);
                        }
                        Acceptor::Dual {
                            local_v4: local_addr,
                            local_v6,
                            public_key,
                            rx: Some(rx),
                            stop,
                            handles,
                        }
                    }
                    Err(err) => {
                        eprintln!(
                            "cranvr-nvenc-host: IPv6 listener local_addr failed on port {}: {err}",
                            local_addr.port()
                        );
                        Acceptor::Direct(listener)
                    }
                },
                Err(err) => {
                    eprintln!(
                        "cranvr-nvenc-host: IPv6 listener unavailable on port {}: {err}",
                        local_addr.port()
                    );
                    Acceptor::Direct(listener)
                }
            }
        } else {
            Acceptor::Direct(listener)
        };
        let discovery = config.discovery_port.map(|dport| {
            DiscoveryService::start(dport, local_addr.port(), &public_key, &config.host_name)
        });
        Ok(Self {
            acceptor,
            discovery,
            config,
            session: None,
            audio_slot: AudioSlot::default(),
            desktop_backend: None,
            mic_sink: None,
            params: ParameterSets::default(),
            param_scratch: Vec::with_capacity(256),
            bitstream_buf: Vec::with_capacity(256 * 1024),
        })
    }

    /// Attaches a host desktop backend serving virtual desktop panels, lifted windows, cutouts,
    /// pointer/keyboard injection, hand menu catalog pages and media directories.
    pub fn set_desktop_backend(&mut self, backend: Arc<dyn DesktopBackend>) {
        self.desktop_backend = Some(backend);
    }

    /// Attaches a sink for 48 kHz mono Quest microphone PCM datagrams.
    pub fn set_microphone_sink(&mut self, sink: Arc<dyn MicrophoneSink>) {
        self.mic_sink = Some(sink);
    }

    /// Returns the capture controller of the active headset session, if connected.
    pub fn capture_controller(&self) -> Option<Arc<CaptureController>> {
        self.session.as_ref().map(|s| Arc::clone(&s.capture))
    }

    /// Syncs the headset microphone recording wish (`HostMsg::Microphone`) with the attached sink.
    pub fn poll_microphone_wish(&self) {
        let Some(state) = self.session.as_ref() else {
            return;
        };
        if !state.client_mic_capable {
            return;
        }
        let Some(sink) = state.mic_sink.as_ref() else {
            return;
        };
        let wanted = sink.is_wanted();
        if state.mic_wanted.swap(wanted, Ordering::AcqRel) != wanted {
            let _ = state.link.duplex.send_control(&HostMsg::Microphone(wanted));
        }
    }

    /// Sends an updated `HostMsg::MenuStatus` snapshot for the headset console.
    pub fn send_menu_status(&self, status: &ConsoleStatus) {
        if let Some(state) = self.session.as_ref() {
            send_menu_status(&state.link, status);
        }
    }

    /// Returns the shared audio slot kept synchronized with the active headset session.
    pub fn audio_slot(&self) -> AudioSlot {
        self.audio_slot.clone()
    }

    /// Returns the primary local TCP socket address of the host listener.
    pub fn local_addr(&self) -> Result<SocketAddr, StreamError> {
        match &self.acceptor {
            Acceptor::Direct(l) => Ok(l.local_addr()?),
            Acceptor::Dual { local_v4, .. } => Ok(*local_v4),
        }
    }

    /// Returns the companion IPv6 TCP listener address when dual-stack mode is active.
    pub fn local_ipv6_addr(&self) -> Option<SocketAddr> {
        match &self.acceptor {
            Acceptor::Direct(l) => l.local_addr().ok().filter(SocketAddr::is_ipv6),
            Acceptor::Dual { local_v6, .. } => Some(*local_v6),
        }
    }

    /// Returns the bound IPv4 and IPv6 UDP discovery responder socket addresses, if enabled.
    pub fn discovery_addrs(&self) -> (Option<SocketAddr>, Option<SocketAddr>) {
        self.discovery
            .as_ref()
            .map_or((None, None), |d| (d.v4_addr, d.v6_addr))
    }

    /// Returns the host's Ed25519 public key.
    pub fn public_key(&self) -> [u8; 32] {
        match &self.acceptor {
            Acceptor::Direct(l) => l.public_key(),
            Acceptor::Dual { public_key, .. } => *public_key,
        }
    }

    /// Accepts one headset connection, negotiates stream parameters, and spawns reader threads.
    ///
    /// When `runtime` is provided, incoming Quest tracking and controller inputs forward directly
    /// to the BasaltVR v9 runtime link.
    pub fn accept_one(
        &mut self,
        runtime: Option<Arc<RuntimeLink>>,
    ) -> Result<NvencInit, StreamError> {
        let pending = match &self.acceptor {
            Acceptor::Direct(l) => l.accept()?,
            Acceptor::Dual { rx, .. } => match rx.as_ref() {
                Some(rx) => rx.recv().map_err(|_| StreamError::NoSession)??,
                None => return Err(StreamError::NoSession),
            },
        };
        let wishes = HostWishes {
            eye_width: self.config.eye_width,
            eye_width_unfoveated: self.config.eye_width,
            refresh_hz: self.config.fps,
            bitrate_bps: self.config.bitrate_bps,
            codecs: match self.config.codec {
                NvencCodec::Hevc => vec![Codec::Hevc, Codec::H264],
                NvencCodec::H264 => vec![Codec::H264, Codec::Hevc],
            },
            foveation: None,
            full_range: true,
            slices: 1,
        };
        let mut stream = match negotiate(&wishes, &pending.caps) {
            Ok(s) => s,
            Err(reason) => {
                pending.reject(reason.clone());
                return Err(StreamError::Rejected(reason));
            }
        };
        if self.config.audio {
            stream.audio = Some(AudioFormat::HOST_CAPTURE);
        }
        let mode = if self.config.tcp_media || pending.caps.tcp_only {
            MediaMode::Tcp
        } else {
            MediaMode::Udp
        };
        let shard = if mode == MediaMode::Tcp {
            MAX_SHARD_LEN
        } else {
            DEFAULT_SHARD_LEN
        };
        let initial_views = pending.caps.views;
        let screen_capture_cap = pending.caps.screen_capture;
        let media_sync_cap = pending.caps.media_sync;
        let client_mic_capable = pending.caps.microphone;
        let link = Arc::new(pending.accept(stream.clone(), mode, shard)?);
        let capture = Arc::new(CaptureController::new(
            Arc::clone(&link),
            self.desktop_backend.clone(),
            screen_capture_cap,
            media_sync_cap,
        ));
        capture.send_initial_state();
        let desktop = self.desktop_backend.as_ref().map(|backend| {
            DesktopSession::start(
                Arc::clone(&link),
                Arc::clone(backend),
                Arc::clone(&capture),
                self.config.codec,
            )
        });
        send_menu(&link, self.desktop_backend.as_deref(), &capture, None);
        send_menu_status(
            &link,
            &ConsoleStatus {
                refresh: stream.refresh_hz,
                fps: 0.0,
                game_fps: 0.0,
                latency_ms: None,
                mbps: None,
                mbps_set: Some(stream.bitrate_bps as f32 / 1_000_000.0),
                game: None,
            },
        );
        let initial_mic_wanted = client_mic_capable
            && self
                .mic_sink
                .as_ref()
                .is_some_and(|sink| sink.is_wanted());
        if initial_mic_wanted {
            let _ = link.duplex.send_control(&HostMsg::Microphone(true));
        }
        let state = Arc::new(SessionState {
            link: Arc::clone(&link),
            parity: Mutex::new(ParityController::new(PARITY_MIN, PARITY_MAX)),
            clock: Mutex::new(ClockSync::new()),
            room: Mutex::new(RoomTracker::new()),
            latest_tracking: Mutex::new(None),
            force_idr: AtomicBool::new(true),
            focused: AtomicBool::new(true),
            game_runs: AtomicBool::new(false),
            frame_index: AtomicU32::new(0),
            audio_sequence: AtomicU32::new(0),
            frames_sent: AtomicU64::new(0),
            media_packets: AtomicU64::new(0),
            keyframes_sent: AtomicU64::new(0),
            decoder_configs_sent: AtomicU64::new(0),
            tracking_samples: AtomicU64::new(0),
            input_events: AtomicU64::new(0),
            haptics_sent: AtomicU64::new(0),
            last_encode_us: AtomicU32::new(0),
            timing: Mutex::new(TimingStats::default()),
            capture,
            desktop: Mutex::new(desktop),
            backend: self.desktop_backend.clone(),
            mic_sink: self.mic_sink.clone(),
            mic_wanted: AtomicBool::new(initial_mic_wanted),
            client_mic_capable,
        });

        if let Some(rt) = &runtime {
            rt.send_view_config(initial_views.fov, initial_views.eye_pose);
            if rt.is_connected() {
                state.set_game_runs(true)?;
            }
        }
        spawn_readers(Arc::clone(&state), runtime);
        self.params = ParameterSets::default();
        self.audio_slot.set(Some(Arc::clone(&state)));
        self.session = Some(state);

        let stereo_width = stream.eye_size[0].saturating_mul(2);
        let stereo_height = stream.eye_size[1];
        let codec = match stream.codec {
            Codec::H264 => NvencCodec::H264,
            _ => NvencCodec::Hevc,
        };
        Ok(NvencInit {
            width: stereo_width,
            height: stereo_height,
            fps_num: stream.refresh_hz.round().max(1.0) as u32,
            fps_den: 1,
            bitrate_bps: stream.bitrate_bps.min(u32::MAX as u64) as u32,
            max_bitrate_bps: stream
                .bitrate_bps
                .saturating_mul(5)
                .saturating_div(4)
                .min(u32::MAX as u64) as u32,
            codec,
            format: NvencFormat::Bgra8,
        })
    }

    /// Encodes cached VRAM swapchain `slot_id` through `nvenc` and transmits it to the headset.
    ///
    /// Sends `HostMsg::DecoderConfig` automatically whenever parameter sets appear or change.
    pub fn encode_and_send_slot<N: NvencSession>(
        &mut self,
        nvenc: &mut N,
        slot_id: u32,
        eye_poses: [Pose; 2],
        tracking_sample: Nanos,
    ) -> Result<Option<EncodeOutput>, StreamError> {
        self.encode_and_send_slot_with_release(nvenc, slot_id, eye_poses, tracking_sample, || {})
    }

    /// Like [`Self::encode_and_send_slot`], invoking `on_slot_released` immediately once the
    /// encoder has finished reading `slot_id` (or when skipped because unfocused), before network
    /// transmission begins.
    pub fn encode_and_send_slot_with_release<N: NvencSession>(
        &mut self,
        nvenc: &mut N,
        slot_id: u32,
        eye_poses: [Pose; 2],
        tracking_sample: Nanos,
        on_slot_released: impl FnOnce(),
    ) -> Result<Option<EncodeOutput>, StreamError> {
        let Some(state) = self.session.as_ref() else {
            return Err(StreamError::NoSession);
        };
        if state.link.duplex.is_closed() {
            on_slot_released();
            return Err(StreamError::Proto(ProtoError::Closed));
        }
        if !state.focused.load(Ordering::Relaxed) {
            on_slot_released();
            return Ok(None);
        }
        let frame_num = state.frame_index.fetch_add(1, Ordering::Relaxed);
        let force_idr = state.force_idr.swap(false, Ordering::AcqRel);
        let out = nvenc.encode_slot(
            slot_id,
            u64::from(frame_num),
            force_idr,
            &mut self.bitstream_buf,
        )?;
        // Hardware encode has copied the compressed bitstream out of the VRAM slot; release the
        // swapchain buffer before network I/O so slow or failed sends never stall the producer.
        on_slot_released();
        state.last_encode_us.store(out.encode_us, Ordering::Relaxed);
        if state.link.duplex.is_closed() {
            return Err(StreamError::Proto(ProtoError::Closed));
        }

        let codec_kind = match state.link.stream.codec {
            Codec::H264 => CodecKind::H264,
            _ => CodecKind::Hevc,
        };
        let split = inspect_access_unit(
            codec_kind,
            &self.bitstream_buf,
            &mut self.params,
            &mut self.param_scratch,
        );
        if split.params_changed {
            state.link.duplex.send_control(&HostMsg::DecoderConfig {
                stream: 0,
                codec: codec_kind.into_wire(),
                config: self.params.as_bytes().to_vec(),
            })?;
            state.decoder_configs_sent.fetch_add(1, Ordering::Relaxed);
        }
        state.set_game_runs(true)?;

        let [eye_w, eye_h] = state.link.stream.eye_size;
        let sent = now_ns();
        state.capture.on_encoded_video(EncodedVideoUnit {
            stream: 0,
            pts_ns: sent,
            width: eye_w * 2,
            height: eye_h,
            fps: state.link.stream.refresh_hz.round().max(1.0) as u32,
            codec: codec_kind,
            keyframe: split.keyframe,
            annex_b: &self.bitstream_buf,
        });
        let meta = FrameMeta {
            stream: 0,
            frame: frame_num,
            slice: 0,
            key: split.keyframe,
            tracking_sample,
            // Game-paced frames are not scheduled by DisplayLock; setting target_display to a past
            // tracking_sample would cause the headset compositor to treat every frame as late.
            target_display: 0,
            sent,
            eye_poses,
            slices: vec![Rect {
                x: 0,
                y: 0,
                w: eye_w * 2,
                h: eye_h,
            }],
        };
        let parity = state.parity.lock().unwrap().clone();
        let sent = state.link.send_unit(&meta, &self.bitstream_buf, &parity)?;
        let packets = u64::from(sent.data_packets) + u64::from(sent.parity_packets);
        state.media_packets.fetch_add(packets, Ordering::Relaxed);
        state.frames_sent.fetch_add(1, Ordering::Relaxed);
        if split.keyframe {
            state.keyframes_sent.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Some(out))
    }

    /// Returns the most recent tracking sample received from the connected headset (wire space).
    pub fn latest_tracking(&self) -> Option<Tracking> {
        let state = self.session.as_ref()?;
        *state.latest_tracking.lock().unwrap()
    }

    /// Returns the active session's floor calibration state.
    pub fn floor_calibration(&self) -> FloorCalibration {
        self.session
            .as_ref()
            .map_or(FloorCalibration::Uncalibrated, |state| {
                state.room.lock().unwrap().calibration()
            })
    }

    /// Lowers a submitted standing-room frame's eye poses back into headset wire space using the
    /// calibration bound to `tracking_sample` (leaving missing views unshifted).
    pub fn lower_frame_eye_poses(
        &self,
        tracking_sample: Nanos,
        standing_eyes: Option<[Pose; 2]>,
    ) -> [Pose; 2] {
        let Some(state) = self.session.as_ref() else {
            return standing_eyes.unwrap_or([Pose::IDENTITY, Pose::IDENTITY]);
        };
        state
            .room
            .lock()
            .unwrap()
            .lower_frame_eye_poses(tracking_sample, standing_eyes)
    }

    /// Returns session counters and headset-reported latency stats for the active connection.
    pub fn stats(&self) -> SessionStats {
        let Some(state) = self.session.as_ref() else {
            return SessionStats::default();
        };
        let timing = *state.timing.lock().unwrap();
        SessionStats {
            frames_sent: state.frames_sent.load(Ordering::Relaxed),
            media_packets: state.media_packets.load(Ordering::Relaxed),
            udp_refused: state.link.duplex.dropped_sends(),
            keyframes_sent: state.keyframes_sent.load(Ordering::Relaxed),
            decoder_configs_sent: state.decoder_configs_sent.load(Ordering::Relaxed),
            tracking_samples: state.tracking_samples.load(Ordering::Relaxed),
            input_events: state.input_events.load(Ordering::Relaxed),
            haptics_sent: state.haptics_sent.load(Ordering::Relaxed),
            last_encode_us: state.last_encode_us.load(Ordering::Relaxed),
            timing_samples: timing.samples,
            last_decode_us: timing.last_decode_us,
            last_pose_to_display_us: timing.last_pose_to_display_us,
            mean_pose_to_display_us: timing.mean_pose_to_display_us(),
            min_pose_to_display_us: timing.min_pose_to_display_us,
            max_pose_to_display_us: timing.max_pose_to_display_us,
        }
    }

    /// Forwards a game haptic pulse to the connected headset.
    pub fn send_haptic(&self, haptic: GameHaptic) -> Result<(), StreamError> {
        let Some(state) = self.session.as_ref() else {
            return Err(StreamError::NoSession);
        };
        state
            .link
            .duplex
            .send_datagram(&HostDatagram::Haptics(Haptics {
                hand: haptic.hand.min(1) as u8,
                duration_ns: haptic.duration_ns,
                frequency: haptic.frequency_hz,
                amplitude: haptic.amplitude,
            }))?;
        state.haptics_sent.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Reports whether the active headset link has closed or no session is active.
    pub fn is_session_closed(&self) -> bool {
        self.session
            .as_ref()
            .is_none_or(|state| state.link.duplex.is_closed())
    }

    /// Notifies the connected headset whether a VR game is actively running so it switches out of
    /// passthrough and composes the streamed eye scene (or returns to passthrough when stopped).
    /// Duplicate calls with the current state are ignored.
    pub fn set_game_runs(&self, running: bool) -> Result<(), StreamError> {
        self.session
            .as_ref()
            .ok_or(StreamError::NoSession)?
            .set_game_runs(running)
    }

    /// Requests an IDR keyframe on the next encoded frame.
    pub fn request_keyframe(&self) {
        if let Some(state) = self.session.as_ref() {
            state.force_idr.store(true, Ordering::Release);
        }
    }

    /// Closes the active headset session, releasing held desktop inputs and finalizing any active
    /// recording cleanly.
    pub fn close_session(&mut self) {
        self.audio_slot.set(None);
        if let Some(state) = self.session.take() {
            if let Some(mut desktop) = state.desktop.lock().unwrap().take() {
                desktop.stop();
            }
            state.capture.shutdown();
            let _ = state.link.duplex.send_control(&HostMsg::Bye);
            state.link.duplex.close();
        }
    }
}

impl Drop for StreamServer {
    fn drop(&mut self) {
        self.close_session();
        if let Acceptor::Dual {
            local_v4,
            local_v6,
            rx,
            stop,
            handles,
            ..
        } = &mut self.acceptor
        {
            stop.store(true, Ordering::Release);
            drop(rx.take());
            let _ = TcpStream::connect_timeout(
                &SocketAddr::from((Ipv4Addr::LOCALHOST, local_v4.port())),
                Duration::from_millis(50),
            );
            let _ = TcpStream::connect_timeout(
                &SocketAddr::from((Ipv6Addr::LOCALHOST, local_v6.port())),
                Duration::from_millis(50),
            );
            for handle in handles.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

fn spawn_readers(state: Arc<SessionState>, runtime: Option<Arc<RuntimeLink>>) {
    let tcp_state = Arc::clone(&state);
    let tcp_rt = runtime.clone();
    let _ = thread::Builder::new()
        .name("cranvr-nvenc-tcp-rx".into())
        .spawn(move || {
            let _ = tcp_state.link.duplex.read_tcp(|incoming| {
                handle_incoming(&tcp_state, tcp_rt.as_deref(), incoming);
            });
            tcp_state.link.duplex.close();
        });

    if state.link.duplex.has_udp() {
        let udp_state = Arc::clone(&state);
        let udp_rt = runtime;
        let _ = thread::Builder::new()
            .name("cranvr-nvenc-udp-rx".into())
            .spawn(move || {
                let _ = udp_state.link.duplex.read_udp(|incoming| {
                    handle_incoming(&udp_state, udp_rt.as_deref(), incoming);
                });
            });
    }
}

fn handle_incoming(
    state: &SessionState,
    runtime: Option<&RuntimeLink>,
    incoming: Incoming<'_, cranvr_proto::link::HostSide>,
) {
    match incoming {
        Incoming::Control(msg) => match msg {
            ClientMsg::RequestKeyFrame { stream: 0, .. } => {
                state.force_idr.store(true, Ordering::Release);
            }
            ClientMsg::RequestKeyFrame { stream, .. } => {
                if let Some(desktop) = state.desktop.lock().unwrap().as_ref() {
                    desktop.request_keyframe(stream);
                }
            }
            ClientMsg::Focus(focus) => {
                let is_focused = focus == Focus::Focused;
                state.focused.store(is_focused, Ordering::Relaxed);
                if is_focused {
                    state.force_idr.store(true, Ordering::Release);
                } else if let Some(backend) = state.backend.as_ref() {
                    backend.release_inputs();
                }
            }
            ClientMsg::Views(views) => {
                if let Some(rt) = runtime {
                    rt.send_view_config(views.fov, views.eye_pose);
                }
            }
            ClientMsg::Floor(y) => {
                state.room.lock().unwrap().set_floor(y);
            }
            ClientMsg::DisplayWish { stream, wish } => {
                if let Some(desktop) = state.desktop.lock().unwrap().as_ref() {
                    desktop.on_display_wish(stream, wish);
                }
            }
            ClientMsg::Window(req) => {
                if let Some(desktop) = state.desktop.lock().unwrap().as_ref() {
                    desktop.on_window_request(req);
                }
            }
            ClientMsg::ScreenCutout(req) => {
                if let Some(desktop) = state.desktop.lock().unwrap().as_ref() {
                    desktop.on_screen_cutout(req);
                }
            }
            ClientMsg::KeyText(text) => {
                if let Some(desktop) = state.desktop.lock().unwrap().as_ref() {
                    desktop.on_key_text(&text);
                }
            }
            ClientMsg::Key { code, modifiers } => {
                if let Some(desktop) = state.desktop.lock().unwrap().as_ref() {
                    desktop.on_key(code, modifiers);
                }
            }
            ClientMsg::Console(raw) => {
                let game_runs = state.game_runs.load(Ordering::Acquire);
                let desktop_guard = state.desktop.lock().unwrap();
                let kf_stream = handle_console_request(
                    &state.link,
                    &raw,
                    state.backend.as_deref(),
                    desktop_guard.as_ref(),
                    &state.capture,
                    game_runs,
                );
                if let Some(stream) = kf_stream {
                    if stream == 0 {
                        state.force_idr.store(true, Ordering::Release);
                    } else if let Some(desktop) = desktop_guard.as_ref() {
                        desktop.request_keyframe(stream);
                    }
                }
            }
            ClientMsg::ClientCapture(event) => {
                state.capture.on_client_capture(event);
            }
            ClientMsg::Bye => {
                if let Some(backend) = state.backend.as_ref() {
                    backend.release_inputs();
                }
                state.link.duplex.close();
            }
            _ => {}
        },
        Incoming::Datagram(dg) => match dg {
            ClientDatagram::Tracking(t) => {
                *state.latest_tracking.lock().unwrap() = Some(t);
                let standing = state.room.lock().unwrap().on_tracking(&t);
                state.tracking_samples.fetch_add(1, Ordering::Relaxed);
                if let Some(rt) = runtime {
                    forward_tracking(rt, &standing);
                }
            }
            ClientDatagram::InputHold(hold) => {
                state.input_events.fetch_add(1, Ordering::Relaxed);
                if let Some(rt) = runtime {
                    forward_input(rt, &hold.input, hold.held);
                }
            }
            ClientDatagram::DisplayMouse { stream, mouse } => {
                if let Some(desktop) = state.desktop.lock().unwrap().as_ref() {
                    desktop.on_mouse(stream, mouse);
                }
            }
            ClientDatagram::Microphone(mic) => {
                if let Some(sink) = state.mic_sink.as_ref() {
                    sink.push_pcm(mic.captured, mic.sequence, &mic.pcm);
                }
            }
            ClientDatagram::FrameTiming(ft) => {
                if ft.stream == 0
                    && ft.tracking_sample != 0
                    && ft.display_time >= ft.tracking_sample
                {
                    let decode_us = (ft.decode_end.saturating_sub(ft.received) / 1000)
                        .min(u64::from(u32::MAX)) as u32;
                    let pose_to_display_us = ((ft.display_time - ft.tracking_sample) / 1000)
                        .min(u64::from(u32::MAX)) as u32;
                    state
                        .timing
                        .lock()
                        .unwrap()
                        .record(decode_us, pose_to_display_us);
                }
            }
            ClientDatagram::Loss(report) => {
                state.parity.lock().unwrap().on_report(&report);
            }
            ClientDatagram::Ping(ping) => {
                let recv = now_ns();
                let _ = state.link.duplex.send_datagram(&HostDatagram::Pong(Pong {
                    id: ping.id,
                    ping_sent: ping.sent,
                    received: recv,
                    sent: now_ns(),
                }));
            }
            ClientDatagram::Pong(pong) => {
                state
                    .clock
                    .lock()
                    .unwrap()
                    .add(pong.ping_sent, pong.received, pong.sent, now_ns());
            }
            _ => {}
        },
        Incoming::Media(_) => {}
    }
}

pub(crate) fn forward_tracking(rt: &RuntimeLink, t: &Tracking) {
    let mask =
        u32::from(t.left_grip.is_some()) | (u32::from(t.right_grip.is_some()) << 1);
    rt.send_tracking_batch(
        t.sample_time,
        Some(&t.head),
        [
            t.left_grip.as_ref().map(|g| (g, t.left_aim.as_ref())),
            t.right_grip.as_ref().map(|g| (g, t.right_aim.as_ref())),
        ],
        mask,
    );
}

pub(crate) fn forward_input(rt: &RuntimeLink, input: &Input, held: [bool; 2]) {
    let rest = HandInput::default();
    let left = if held[0] { &rest } else { &input.hands[0] };
    let right = if held[1] { &rest } else { &input.hands[1] };

    let send_bool = |id: u64, on: bool| rt.send_button(id, false, if on { 1.0 } else { 0.0 });
    send_bool(LEFT_X_CLICK_ID, left.buttons & buttons::PRIMARY != 0);
    send_bool(LEFT_Y_CLICK_ID, left.buttons & buttons::SECONDARY != 0);
    send_bool(LEFT_MENU_CLICK_ID, left.buttons & buttons::MENU != 0);
    send_bool(
        LEFT_THUMBSTICK_CLICK_ID,
        left.buttons & buttons::STICK_CLICK != 0,
    );
    send_bool(LEFT_X_TOUCH_ID, left.touches & buttons::PRIMARY != 0);
    send_bool(LEFT_Y_TOUCH_ID, left.touches & buttons::SECONDARY != 0);
    send_bool(
        LEFT_THUMBSTICK_TOUCH_ID,
        left.touches & buttons::STICK_CLICK != 0,
    );
    send_bool(
        LEFT_TRIGGER_TOUCH_ID,
        left.touches & buttons::TRIGGER_CLICK != 0,
    );
    send_bool(
        LEFT_THUMBREST_TOUCH_ID,
        left.touches & buttons::THUMB_REST != 0,
    );
    rt.send_button(LEFT_TRIGGER_VALUE_ID, true, left.trigger);
    rt.send_button(LEFT_SQUEEZE_VALUE_ID, true, left.grip);
    rt.send_button(LEFT_THUMBSTICK_X_ID, true, left.stick[0]);
    rt.send_button(LEFT_THUMBSTICK_Y_ID, true, left.stick[1]);

    send_bool(RIGHT_A_CLICK_ID, right.buttons & buttons::PRIMARY != 0);
    send_bool(RIGHT_B_CLICK_ID, right.buttons & buttons::SECONDARY != 0);
    send_bool(
        RIGHT_THUMBSTICK_CLICK_ID,
        right.buttons & buttons::STICK_CLICK != 0,
    );
    send_bool(RIGHT_A_TOUCH_ID, right.touches & buttons::PRIMARY != 0);
    send_bool(RIGHT_B_TOUCH_ID, right.touches & buttons::SECONDARY != 0);
    send_bool(
        RIGHT_THUMBSTICK_TOUCH_ID,
        right.touches & buttons::STICK_CLICK != 0,
    );
    send_bool(
        RIGHT_TRIGGER_TOUCH_ID,
        right.touches & buttons::TRIGGER_CLICK != 0,
    );
    send_bool(
        RIGHT_THUMBREST_TOUCH_ID,
        right.touches & buttons::THUMB_REST != 0,
    );
    rt.send_button(RIGHT_TRIGGER_VALUE_ID, true, right.trigger);
    rt.send_button(RIGHT_SQUEEZE_VALUE_ID, true, right.grip);
    rt.send_button(RIGHT_THUMBSTICK_X_ID, true, right.stick[0]);
    rt.send_button(RIGHT_THUMBSTICK_Y_ID, true, right.stick[1]);
}
