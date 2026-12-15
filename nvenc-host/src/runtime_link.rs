//! Cross-platform BasaltVR v9 runtime link over loopback TCP for SteamVR (`driver_cranvr.cpp`).

use cranvr_common::inputs::QUEST_TOUCH_PROFILE_ID;
use cranvr_proto::wire::{Fov, Motion, Pose};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread;
use thiserror::Error;

/// BasaltVR control protocol version shared with `driver_cranvr.cpp`.
pub const PROTOCOL_VERSION: u16 = 9;
const TOKEN_LEN: usize = 32;
const MAX_MESSAGE: usize = 4096;

mod msg {
    pub const HELLO: u16 = 1;
    pub const HELLO_ACK: u16 = 2;
    pub const CREATE_SWAPCHAIN: u16 = 3;
    pub const SWAPCHAIN_ACK: u16 = 4;
    pub const DESTROY_SWAPCHAIN: u16 = 5;
    pub const DESTROY_SWAPCHAIN_ACK: u16 = 6;
    pub const FRAME_READY: u16 = 7;
    pub const TEARDOWN: u16 = 8;
    pub const HEAD_POSE: u16 = 9;
    pub const CONTROLLER_MOTION: u16 = 10;
    pub const BUTTON_STATE: u16 = 11;
    pub const HAPTIC: u16 = 12;
    pub const INTERACTION_PROFILE: u16 = 13;
    pub const VIEW_CONFIG: u16 = 15;
    pub const CONTROLLER_MASK: u16 = 16;
    pub const FRAME_CONSUMED: u16 = 17;
    pub const CONTROLLER_MOTION_AIM: u16 = 18;
}

/// Errors returned by the BasaltVR runtime link server.
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("runtime link I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("runtime link protocol error: {0}")]
    Protocol(&'static str),
}

/// One submitted view inside a [`GameFrame`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameView {
    pub swapchain: u64,
    pub image_index: u32,
    pub pose: Pose,
    pub fov: Fov,
}

/// Frame completion notification sent by the SteamVR or OpenXR runtime.
#[derive(Clone, Debug, PartialEq)]
pub struct GameFrame {
    pub number: u64,
    pub tracking_ns: u64,
    pub views: Vec<FrameView>,
}

impl GameFrame {
    pub(crate) fn slot(&self) -> u32 {
        self.views.first().map_or(0, |v| (v.image_index / 2) % 4)
    }

    pub(crate) fn eye_poses(&self) -> [Pose; 2] {
        let left = self.views.first().map_or(Pose::IDENTITY, |v| v.pose);
        [left, self.views.get(1).map_or(left, |v| v.pose)]
    }
}

/// Haptic pulse requested by the running game.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GameHaptic {
    pub hand: u32,
    pub duration_ns: u64,
    pub frequency_hz: f32,
    pub amplitude: f32,
}

/// Events emitted by the connected VR runtime.
#[derive(Clone, Debug, PartialEq)]
pub enum GameEvent {
    Connected { app_name: String },
    SwapchainCreated { id: u64, width: u32, height: u32, image_count: u32 },
    SwapchainDestroyed { id: u64 },
    Frame(GameFrame),
    Haptic(GameHaptic),
    Disconnected,
}

/// Loopback TCP server speaking BasaltVR v9 with SteamVR or OpenXR runtimes.
pub struct RuntimeLink {
    control_file: PathBuf,
    port: u16,
    token: String,
    writer: Arc<Mutex<Option<TcpStream>>>,
    view_config: Arc<Mutex<Option<[u8; 9 * 4]>>>,
    connected: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
}

impl RuntimeLink {
    /// Starts the loopback TCP server and writes the `BASALT_CONTROL` file.
    pub fn start(
        control_file: impl AsRef<Path>,
        eye_size: (u32, u32),
        fps: u32,
    ) -> Result<(Self, mpsc::Receiver<GameEvent>), RuntimeError> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let token = generate_token();
        let control_path = control_file.as_ref().to_path_buf();
        if let Some(parent) = control_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            &control_path,
            format!("{port} {token} {} {} {fps}\n", eye_size.0, eye_size.1),
        )?;

        let writer: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
        let view_config: Arc<Mutex<Option<[u8; 9 * 4]>>> = Arc::new(Mutex::new(None));
        let connected = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();

        let accept_writer = Arc::clone(&writer);
        let accept_view_config = Arc::clone(&view_config);
        let accept_connected = Arc::clone(&connected);
        let accept_stopped = Arc::clone(&stopped);
        let accept_token = token.clone();

        thread::Builder::new()
            .name("cranvr-runtime-link".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if accept_stopped.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = incoming else { continue };
                    handle_client(
                        stream,
                        &accept_token,
                        &accept_writer,
                        &accept_view_config,
                        &accept_connected,
                        &tx,
                    );
                }
            })?;

        Ok((
            Self {
                control_file: control_path,
                port,
                token,
                writer,
                view_config,
                connected,
                stopped,
            },
            rx,
        ))
    }

    /// Returns the path of the `BASALT_CONTROL` file written for the runtime.
    pub fn control_file(&self) -> &Path {
        &self.control_file
    }

    /// Returns the loopback TCP port bound by this link.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Returns the session token written into the control file.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Atomically updates the `BASALT_CONTROL` file with a newly negotiated eye size and refresh
    /// rate while keeping the same loopback TCP port and session token.
    pub fn set_view_size(&self, eye_size: (u32, u32), fps: u32) -> io::Result<()> {
        let tmp = self.control_file.with_extension("tmp");
        fs::write(
            &tmp,
            format!("{} {} {} {} {fps}\n", self.port, self.token, eye_size.0, eye_size.1),
        )?;
        fs::rename(&tmp, &self.control_file)
    }

    /// Reports whether a runtime is currently connected.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// Sends one tracking sample's head pose, tracked controllers, and mask in one write.
    pub fn send_tracking_batch(
        &self,
        timestamp_ns: u64,
        head: Option<&Motion>,
        controllers: [Option<(&Motion, Option<&Motion>)>; 2],
        mask: u32,
    ) {
        let mut buf = Vec::with_capacity(320);
        if let Some(h) = head {
            let mut p = [0u8; 8 + 7 * 4];
            p[0..8].copy_from_slice(&timestamp_ns.to_le_bytes());
            write_pose(&mut p[8..], &h.pose);
            append_message(&mut buf, msg::HEAD_POSE, &p);
        }
        for (hand, entry) in controllers.into_iter().enumerate() {
            if let Some((grip, aim)) = entry {
                let mut p = Vec::with_capacity(16 + if aim.is_some() { 26 * 4 } else { 13 * 4 });
                p.extend_from_slice(&timestamp_ns.to_le_bytes());
                p.extend_from_slice(&(hand as u32).to_le_bytes());
                p.extend_from_slice(&0u32.to_le_bytes());
                append_motion(&mut p, grip);
                if let Some(aim_motion) = aim {
                    append_motion(&mut p, aim_motion);
                    append_message(&mut buf, msg::CONTROLLER_MOTION_AIM, &p);
                } else {
                    append_message(&mut buf, msg::CONTROLLER_MOTION, &p);
                }
            }
        }
        let mut mask_payload = [0u8; 16];
        mask_payload[0..8].copy_from_slice(&timestamp_ns.to_le_bytes());
        mask_payload[8..12].copy_from_slice(&mask.to_le_bytes());
        append_message(&mut buf, msg::CONTROLLER_MASK, &mask_payload);
        self.send_raw(&buf);
    }

    /// Sends one button or analog axis update by OpenXR path hash id.
    pub fn send_button(&self, path_id: u64, scalar: bool, value: f32) {
        let mut p = [0u8; 16];
        p[0..8].copy_from_slice(&path_id.to_le_bytes());
        p[8..12].copy_from_slice(&(u32::from(scalar)).to_le_bytes());
        p[12..16].copy_from_slice(&value.to_le_bytes());
        self.send(msg::BUTTON_STATE, &p);
    }

    /// Updates the runtime's interpupillary distance and eye fields of view (in radians).
    pub fn send_view_config(&self, fovs: [Fov; 2], eye_poses: [Pose; 2]) {
        let ipd = (eye_poses[1].position[0] - eye_poses[0].position[0]).abs();
        let vals = [
            ipd,
            fovs[0].left,
            fovs[0].right,
            fovs[0].up,
            fovs[0].down,
            fovs[1].left,
            fovs[1].right,
            fovs[1].up,
            fovs[1].down,
        ];
        let mut p = [0u8; 9 * 4];
        for (i, v) in vals.into_iter().enumerate() {
            p[i * 4..(i + 1) * 4].copy_from_slice(&v.to_le_bytes());
        }
        *self.view_config.lock().unwrap() = Some(p);
        self.send(msg::VIEW_CONFIG, &p);
    }

    /// Tells the runtime that the encoder finished reading frame `number`.
    pub fn frame_consumed(&self, number: u64) {
        self.send(msg::FRAME_CONSUMED, &number.to_le_bytes());
    }

    fn send(&self, kind: u16, payload: &[u8]) {
        let mut buf = Vec::with_capacity(6 + payload.len());
        append_message(&mut buf, kind, payload);
        self.send_raw(&buf);
    }

    fn send_raw(&self, buf: &[u8]) {
        if buf.is_empty() {
            return;
        }
        let mut guard = self.writer.lock().unwrap();
        let Some(stream) = guard.as_mut() else { return };
        if stream.write_all(buf).is_err() {
            *guard = None;
            self.connected.store(false, Ordering::Relaxed);
        }
    }
}

impl Drop for RuntimeLink {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(stream) = self.writer.lock().unwrap().take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn handle_client(
    mut reader: TcpStream,
    expected_token: &str,
    writer_slot: &Arc<Mutex<Option<TcpStream>>>,
    view_config: &Arc<Mutex<Option<[u8; 9 * 4]>>>,
    connected: &Arc<AtomicBool>,
    events: &mpsc::Sender<GameEvent>,
) {
    let _ = reader.set_nodelay(true);
    let Ok((kind, payload)) = read_message(&mut reader) else { return };
    if kind != msg::HELLO || payload.len() < 2 + TOKEN_LEN + 8 + 2 {
        return;
    }
    let version = u16::from_le_bytes([payload[0], payload[1]]);
    if version != PROTOCOL_VERSION || &payload[2..2 + TOKEN_LEN] != expected_token.as_bytes() {
        return;
    }
    let name_len = u16::from_le_bytes([payload[42], payload[43]]) as usize;
    if 44 + name_len > payload.len() {
        return;
    }
    let app_name = String::from_utf8_lossy(&payload[44..44 + name_len]).into_owned();

    let Ok(mut writer) = reader.try_clone() else { return };
    let mut init_buf = Vec::with_capacity(108);
    append_message(&mut init_buf, msg::HELLO_ACK, &PROTOCOL_VERSION.to_le_bytes());
    if let Some(vc) = *view_config.lock().unwrap() {
        append_message(&mut init_buf, msg::VIEW_CONFIG, &vc);
    }
    for hand in 0..2u32 {
        let mut p = [0u8; 12];
        p[0..4].copy_from_slice(&hand.to_le_bytes());
        p[4..12].copy_from_slice(&QUEST_TOUCH_PROFILE_ID.to_le_bytes());
        append_message(&mut init_buf, msg::INTERACTION_PROFILE, &p);
    }
    if writer.write_all(&init_buf).is_err() {
        return;
    }

    *writer_slot.lock().unwrap() = Some(writer);
    connected.store(true, Ordering::Relaxed);
    let _ = events.send(GameEvent::Connected { app_name });

    let mut generation = 0u32;
    let mut haptic_quiet = [true; 2];
    while let Ok((kind, payload)) = read_message(&mut reader) {
        match kind {
            msg::CREATE_SWAPCHAIN if payload.len() >= 24 => {
                let id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                let width = u32::from_le_bytes(payload[8..12].try_into().unwrap());
                let height = u32::from_le_bytes(payload[12..16].try_into().unwrap());
                let image_count = u32::from_le_bytes(payload[20..24].try_into().unwrap());
                generation = generation.wrapping_add(1);
                let mut ack = [0u8; 12];
                ack[0..8].copy_from_slice(&id.to_le_bytes());
                ack[8..12].copy_from_slice(&generation.to_le_bytes());
                send_on(writer_slot, msg::SWAPCHAIN_ACK, &ack);
                let _ = events.send(GameEvent::SwapchainCreated { id, width, height, image_count });
            }
            msg::DESTROY_SWAPCHAIN if payload.len() >= 8 => {
                let id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                send_on(writer_slot, msg::DESTROY_SWAPCHAIN_ACK, &id.to_le_bytes());
                let _ = events.send(GameEvent::SwapchainDestroyed { id });
            }
            msg::FRAME_READY => {
                if let Some(frame) = parse_frame(&payload) {
                    let _ = events.send(GameEvent::Frame(frame));
                }
            }
            msg::HAPTIC if payload.len() >= 20 => {
                let hand = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                let duration_ns = u64::from_le_bytes(payload[4..12].try_into().unwrap());
                let frequency_hz = f32::from_le_bytes(payload[12..16].try_into().unwrap());
                let amplitude = f32::from_le_bytes(payload[16..20].try_into().unwrap());
                if forwards_haptic(&mut haptic_quiet, hand, amplitude) {
                    let _ = events.send(GameEvent::Haptic(GameHaptic {
                        hand,
                        duration_ns,
                        frequency_hz,
                        amplitude,
                    }));
                }
            }
            msg::TEARDOWN => break,
            _ => {}
        }
    }

    *writer_slot.lock().unwrap() = None;
    connected.store(false, Ordering::Relaxed);
    let _ = events.send(GameEvent::Disconnected);
}

fn forwards_haptic(quiet: &mut [bool; 2], hand: u32, amplitude: f32) -> bool {
    let Some(was_quiet) = quiet.get_mut(hand as usize) else {
        return false;
    };
    let silent = amplitude.is_nan() || amplitude <= 0.0;
    let forward = !(silent && *was_quiet);
    *was_quiet = silent;
    forward
}

fn send_on(writer_slot: &Arc<Mutex<Option<TcpStream>>>, kind: u16, payload: &[u8]) {
    let mut buf = Vec::with_capacity(6 + payload.len());
    append_message(&mut buf, kind, payload);
    if let Some(stream) = writer_slot.lock().unwrap().as_mut() {
        let _ = stream.write_all(&buf);
    }
}

fn parse_frame(payload: &[u8]) -> Option<GameFrame> {
    if payload.len() < 28 {
        return None;
    }
    let number = u64::from_le_bytes(payload[0..8].try_into().ok()?);
    let tracking_ns = u64::from_le_bytes(payload[16..24].try_into().ok()?);
    let view_count = u32::from_le_bytes(payload[24..28].try_into().ok()?) as usize;
    if view_count > 4 {
        return None;
    }
    let view_bytes = 8 + 4 + 4 + 4 * 4 + 11 * 4;
    if payload.len() < 28 + view_count * view_bytes {
        return None;
    }
    let mut views = Vec::with_capacity(view_count);
    let mut off = 28;
    for _ in 0..view_count {
        let swapchain = u64::from_le_bytes(payload[off..off + 8].try_into().ok()?);
        let image_index = u32::from_le_bytes(payload[off + 8..off + 12].try_into().ok()?);
        let f_off = off + 32;
        let f = |i: usize| {
            f32::from_le_bytes(payload[f_off + i * 4..f_off + (i + 1) * 4].try_into().unwrap())
        };
        let pose = Pose {
            orientation: [f(0), f(1), f(2), f(3)],
            position: [f(4), f(5), f(6)],
        };
        let fov = Fov { left: f(7), right: f(8), up: f(9), down: f(10) };
        views.push(FrameView { swapchain, image_index, pose, fov });
        off += view_bytes;
    }
    Some(GameFrame { number, tracking_ns, views })
}

fn write_pose(dst: &mut [u8], pose: &Pose) {
    let vals = [
        pose.orientation[0],
        pose.orientation[1],
        pose.orientation[2],
        pose.orientation[3],
        pose.position[0],
        pose.position[1],
        pose.position[2],
    ];
    for (i, v) in vals.into_iter().enumerate() {
        dst[i * 4..(i + 1) * 4].copy_from_slice(&v.to_le_bytes());
    }
}

fn append_motion(out: &mut Vec<u8>, m: &Motion) {
    let vals = [
        m.pose.orientation[0],
        m.pose.orientation[1],
        m.pose.orientation[2],
        m.pose.orientation[3],
        m.pose.position[0],
        m.pose.position[1],
        m.pose.position[2],
        m.linear_velocity[0],
        m.linear_velocity[1],
        m.linear_velocity[2],
        m.angular_velocity[0],
        m.angular_velocity[1],
        m.angular_velocity[2],
    ];
    for v in vals {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

/// Appends one length-prefixed BasaltVR v9 frame (`[u32 (2 + payload.len())][u16 kind][payload]`).
pub fn append_message(out: &mut Vec<u8>, kind: u16, payload: &[u8]) {
    let total_len = 2u32.saturating_add(payload.len() as u32);
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(payload);
}

/// Reads one length-prefixed BasaltVR v9 frame (`[u32 len][u16 kind][payload]`).
pub fn read_message(reader: &mut impl Read) -> Result<(u16, Vec<u8>), RuntimeError> {
    let mut len_bytes = [0u8; 4];
    reader.read_exact(&mut len_bytes)?;
    let total_len = u32::from_le_bytes(len_bytes) as usize;
    if !(2..=MAX_MESSAGE).contains(&total_len) {
        return Err(RuntimeError::Protocol("runtime message length out of bounds"));
    }
    let mut kind_bytes = [0u8; 2];
    reader.read_exact(&mut kind_bytes)?;
    let kind = u16::from_le_bytes(kind_bytes);
    let payload_len = total_len - 2;
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload)?;
    }
    Ok((kind, payload))
}

fn generate_token() -> String {
    let bytes = cranvr_proto::identity::random_bytes().unwrap_or([0x5A; 32]);
    let mut out = String::with_capacity(TOKEN_LEN);
    for b in &bytes[..TOKEN_LEN / 2] {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}
