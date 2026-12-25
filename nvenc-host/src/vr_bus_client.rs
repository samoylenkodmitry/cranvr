//! Guest-only VR transport. The runtime talks to the local game on loopback.
//! The bare-metal host owns the headset connection and all encoded video.

use crate::{
    stream_server::{forward_input, forward_tracking},
    AudioReceiver, CranosNvencClient, GameEvent, GameFrame, NvencCodec, NvencError, NvencFormat,
    NvencInit, NvencSession, RawDeviceIo, RuntimeError, RuntimeLink, SlotReceiver,
    AUDIO_BYTES_PER_FRAME, MAX_SLOTS,
};
use cranos_runtime::{
    nvenc_bridge::GUEST_STATUS_BUSY,
    vr_bus::{
        frame_len, AudioFormat, BusError, Codec, GameAttach, Message, SessionState, HEADER_BYTES,
        MAX_AUDIO_BYTES, MAX_PAYLOAD,
    },
};
use cranvr_proto::{
    message::{Input, InputHold, Tracking, Views},
    space::RoomTracker,
    wire::{self, Pose},
};
use std::{
    io::{self, Read, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    #[error(transparent)]
    Encoder(#[from] NvencError),
    #[error(transparent)]
    Bus(#[from] BusError),
    #[error(transparent)]
    Packet(#[from] wire::Error),
}

pub struct VrBusClient<'a> {
    pub bus: &'a Path,
    pub nvenc: &'a Path,
    pub drm: &'a Path,
    pub control: &'a Path,
    pub slots: &'a Path,
    pub audio: Option<&'a Path>,
}

struct Writer {
    io: RawDeviceIo,
    bytes: Vec<u8>,
    audio_sequence: u32,
    active: bool,
    failed: bool,
}

impl Writer {
    fn send(&mut self, msg: Message<'_>) -> Result<(), Error> {
        if self.failed {
            return Err(BusError::InvalidState.into());
        }
        msg.encode(&mut self.bytes)?;
        self.io
            .write_all(&self.bytes)
            .inspect_err(|_| self.failed = true)?;
        Ok(())
    }

    fn audio(&mut self, pcm: &[u8]) -> usize {
        if !self.active {
            return 0;
        }
        let mut sent = 0;
        for data in pcm.chunks(MAX_AUDIO_BYTES) {
            let sequence = self.audio_sequence;
            if self
                .send(Message::GameAudio {
                    format: AudioFormat::Pcm16,
                    sequence,
                    data,
                })
                .is_err()
            {
                break;
            }
            self.audio_sequence = sequence.wrapping_add(1);
            sent += data.len() / AUDIO_BYTES_PER_FRAME;
        }
        sent
    }
}

struct FrameWireMeta {
    target: u64,
    eye_poses: [Pose; 2],
}

// An encoder can be several tracking samples behind the headset. A missed
// match leaves the frame unscheduled on the headset's clock. Each sample also
// records its floor calibration so late frames invert across recentering.
struct Headset {
    session: SessionState,
    revision: u64,
    epoch: u64,
    room: RoomTracker<64>,
}
impl Headset {
    fn frame_wire_meta(&self, sample: u64, standing_eyes: Option<[Pose; 2]>) -> FrameWireMeta {
        FrameWireMeta {
            target: self.room.target_display(sample),
            eye_poses: self.room.lower_frame_eye_poses(sample, standing_eyes),
        }
    }
}

struct Reader {
    io: RawDeviceIo,
    bytes: [u8; HEADER_BYTES + MAX_PAYLOAD],
}

impl Reader {
    fn read(&mut self) -> Result<Message<'_>, Error> {
        self.io.read_exact(&mut self.bytes[..1])?;
        // Only a timeout before the first byte means an idle stream.
        let partial = |e: io::Error| {
            if e.kind() == io::ErrorKind::TimedOut {
                io::Error::new(io::ErrorKind::UnexpectedEof, "partial CVRB message")
            } else {
                e
            }
        };
        self.io
            .read_exact(&mut self.bytes[1..HEADER_BYTES])
            .map_err(partial)?;
        let n = frame_len(&self.bytes[..HEADER_BYTES])?;
        self.io
            .read_exact(&mut self.bytes[HEADER_BYTES..n])
            .map_err(partial)?;
        Ok(Message::decode_host(&self.bytes[..n])?)
    }

    fn track(
        &mut self,
        runtime: &RuntimeLink,
        headset: &Mutex<Headset>,
        idr: &AtomicBool,
        stop: &AtomicBool,
    ) -> Result<(), Error> {
        let mut focused = {
            let h = headset.lock().unwrap();
            h.session.connected && h.session.focus
        };
        while !stop.load(Ordering::Acquire) {
            let msg = match self.read() {
                Err(Error::Io(e)) if e.kind() == io::ErrorKind::TimedOut => continue,
                result => result?,
            };
            match msg {
                Message::SessionState(s) => {
                    let next = s.connected && s.focus;
                    if focused && !next {
                        forward_input(runtime, &Input::default(), [true; 2]);
                    }
                    if !focused && next {
                        idr.store(true, Ordering::Release);
                    }
                    focused = next;
                    let mut h = headset.lock().unwrap();
                    let was_connected = h.session.connected;
                    if !s.connected || (!was_connected && s.connected) {
                        h.room.reset();
                    }
                    // Bitrate-only updates keep the active NVENC session attached and tracking
                    // history intact so adaptive bitrate control never causes a blackout flash.
                    if session_geometry_changed(h.session, s) {
                        h.epoch = h.epoch.wrapping_add(1);
                        h.room.clear_samples();
                    }
                    h.session = s;
                    h.revision = h.revision.wrapping_add(1);
                }
                Message::Floor(y) => {
                    headset.lock().unwrap().room.set_floor(y);
                }
                Message::RequestIdr => idr.store(true, Ordering::Release),
                Message::Tracking(data) if focused => {
                    let t: Tracking = wire::decode(data)?;
                    let standing = headset.lock().unwrap().room.on_tracking(&t);
                    forward_tracking(runtime, &standing);
                }
                Message::InputHold(data) if focused => {
                    let hold: InputHold = wire::decode(data)?;
                    forward_input(runtime, &hold.input, hold.held);
                }
                Message::Views(data) => {
                    let v: Views = wire::decode(data)?;
                    runtime.send_view_config(v.fov, v.eye_pose);
                }
                Message::HelloAck => return Err(BusError::InvalidState.into()),
                // BasaltVR v9 has no recenter or microphone sink.
                _ => {}
            }
        }
        Ok(())
    }
}

/// Returns true when `next` requires tearing down and reattaching the VR encoder session.
///
/// Focus changes and bitrate-only updates stay on the active session.
/// Note: `cranos-runtime::nvenc_bridge` v1 has no guest `OP_RECONFIGURE` opcode, so live
/// bitrate enforcement stays on the host side without calling `detach()`.
fn session_geometry_changed(prev: SessionState, next: SessionState) -> bool {
    next != SessionState {
        focus: next.focus,
        max_bitrate_mbps: next.max_bitrate_mbps,
        ..prev
    }
}

fn force_idr_on_submit_error(err: &NvencError, was_idr: bool) -> bool {
    match err {
        NvencError::StaleSlot(_) | NvencError::InvalidSlot(_) => true,
        // `GUEST_STATUS_BUSY` rejects the frame before NVENC touches its DPB, so P-frame drops
        // preserve GOP continuity; only restore an unconsumed IDR request if one was attempted.
        NvencError::WorkerStatus {
            status: GUEST_STATUS_BUSY,
            ..
        } => was_idr,
        _ => false,
    }
}

struct Encoder {
    client: CranosNvencClient,
    synced: [u64; MAX_SLOTS],
}
impl Encoder {
    fn open(path: &Path, state: SessionState) -> Result<Self, Error> {
        let mut client = CranosNvencClient::open_device(path, Duration::from_secs(5))?;
        let bitrate = state.max_bitrate_mbps * 1_000_000;
        client.init(NvencInit {
            width: state.eye_w * 2,
            height: state.eye_h,
            fps_num: state.fps,
            fps_den: 1,
            bitrate_bps: bitrate,
            max_bitrate_bps: bitrate,
            codec: match state.codec {
                Codec::Hevc => NvencCodec::Hevc,
                Codec::H264 => NvencCodec::H264,
            },
            format: NvencFormat::Bgra8,
        })?;
        Ok(Self {
            client,
            synced: [0; MAX_SLOTS],
        })
    }

    fn submit(
        &mut self,
        runtime: &RuntimeLink,
        slots: &SlotReceiver,
        drm: &Path,
        frame: &GameFrame,
        meta: FrameWireMeta,
        idr: &AtomicBool,
    ) -> Result<(), Error> {
        if let Err(e) = slots.sync_to_cranos_nvenc(&mut self.client, drm, &mut self.synced) {
            runtime.frame_consumed(frame.number);
            return Err(e.into());
        }
        if !slots.has_slot(frame.slot()) {
            runtime.frame_consumed(frame.number);
            return Ok(());
        }
        let want_idr = idr.swap(false, Ordering::AcqRel);
        match self.client.encode_to_vr_bus(
            frame,
            meta.eye_poses,
            meta.target,
            want_idr,
        ) {
            Ok(_) => {}
            Err(err @ (NvencError::StaleSlot(_) | NvencError::InvalidSlot(_))) => {
                if let NvencError::StaleSlot(slot) = err {
                    slots.invalidate_resource_slot(slot, self.synced[slot as usize]);
                }
                if force_idr_on_submit_error(&err, want_idr) {
                    idr.store(true, Ordering::Release);
                }
            }
            Err(
                ref err @ NvencError::WorkerStatus {
                    status: GUEST_STATUS_BUSY,
                    ..
                },
            ) => {
                if force_idr_on_submit_error(err, want_idr) {
                    idr.store(true, Ordering::Release);
                }
            }
            Err(e) => {
                // A timeout can leave the GPU reading this slot. Require a
                // teardown fence before allowing the producer to overwrite it.
                if matches!(e, NvencError::WorkerStatus { .. }) || self.client.shutdown().is_ok() {
                    runtime.frame_consumed(frame.number);
                }
                return Err(e.into());
            }
        }
        runtime.frame_consumed(frame.number);
        Ok(())
    }
}

enum Attachment {
    Waiting {
        revision: u64,
        sent: std::time::Instant,
    },
    Streaming(Encoder),
}

struct Game<'a> {
    runtime: &'a RuntimeLink,
    slots: SlotReceiver,
    output: Arc<Mutex<Writer>>,
    headset: &'a Mutex<Headset>,
    idr: &'a AtomicBool,
    app: Option<String>,
    swapchain: Option<(u32, u32)>,
    epoch: u64,
    attachment: Option<Attachment>,
    devices: &'a VrBusClient<'a>,
}

impl Game<'_> {
    fn detach(&mut self) -> Result<(), Error> {
        if let Some(old) = self.attachment.take() {
            let signal = {
                let mut writer = self.output.lock().unwrap();
                writer.active = false;
                writer.send(Message::GameDetach)
            };
            if let Attachment::Streaming(mut encoder) = old {
                encoder.client.shutdown()?;
            }
            signal?;
        }
        Ok(())
    }

    fn update(&mut self) -> Result<(), Error> {
        let (state, epoch, revision) = {
            let h = self.headset.lock().unwrap();
            (h.session, h.epoch, h.revision)
        };
        if epoch != self.epoch {
            self.detach()?;
            self.epoch = epoch;
            if state.connected {
                self.runtime
                    .set_view_size((state.eye_w, state.eye_h), state.fps)?;
            }
        }
        let Some(app) = self.app.as_ref().filter(|_| state.connected) else {
            return Ok(());
        };
        // A running driver keeps its textures across headset reconnects. Its
        // swapchain determines the surface extent, even for a new headset.
        let (eye_w, eye_h) = self.swapchain.unwrap_or((state.eye_w, state.eye_h));
        let state = SessionState {
            eye_w,
            eye_h,
            ..state
        };
        match &self.attachment {
            None => {
                let attach = GameAttach {
                    name: app.clone(),
                    eye_w: state.eye_w,
                    eye_h: state.eye_h,
                    fps: state.fps,
                    codec: state.codec,
                };
                let mut writer = self.output.lock().unwrap();
                writer.audio_sequence = 0;
                writer.send(Message::GameAttach(&attach))?;
                self.attachment = Some(Attachment::Waiting {
                    revision,
                    sent: std::time::Instant::now(),
                });
            }
            Some(Attachment::Waiting {
                revision: before,
                sent,
            }) => {
                // CNVG and CVRB have independent queues. The host echoes the
                // session state only after enabling delivery for this grant.
                if revision != *before {
                    let encoder = Encoder::open(self.devices.nvenc, state)?;
                    self.attachment = Some(Attachment::Streaming(encoder));
                    self.idr.store(true, Ordering::Release);
                    self.output.lock().unwrap().active = state.focus;
                } else if sent.elapsed() >= Duration::from_secs(5) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "CranOS game attachment timed out",
                    )
                    .into());
                }
            }
            Some(Attachment::Streaming(_)) => {
                let mut writer = self.output.lock().unwrap();
                if writer.failed {
                    return Err(BusError::InvalidState.into());
                }
                writer.active = state.focus;
            }
        }
        Ok(())
    }

    fn event(&mut self, event: GameEvent) -> Result<(), Error> {
        match event {
            GameEvent::Connected { app_name } => {
                self.detach()?;
                self.swapchain = None;
                self.app = Some(
                    if app_name.is_empty()
                        || app_name.len() > 128
                        || app_name.chars().any(char::is_control)
                    {
                        String::from("OpenVR")
                    } else {
                        app_name
                    },
                );
            }
            GameEvent::Disconnected => {
                self.app = None;
                self.detach()?;
            }
            GameEvent::SwapchainCreated { width, height, .. } => {
                let requested = self.headset.lock().unwrap().session;
                let previous = self
                    .swapchain
                    .replace((width, height))
                    .unwrap_or((requested.eye_w, requested.eye_h));
                if previous != (width, height) {
                    self.detach()?;
                }
            }
            GameEvent::Frame(frame) => {
                let wire_meta = {
                    let h = self.headset.lock().unwrap();
                    (h.epoch == self.epoch && h.session.focus && h.session.connected)
                        .then(|| h.frame_wire_meta(frame.tracking_ns, frame.submitted_eye_poses()))
                };
                if let (Some(Attachment::Streaming(encoder)), Some(meta)) =
                    (&mut self.attachment, wire_meta)
                {
                    encoder.submit(
                        self.runtime,
                        &self.slots,
                        self.devices.drm,
                        &frame,
                        meta,
                        self.idr,
                    )?;
                } else {
                    self.runtime.frame_consumed(frame.number);
                }
            }
            GameEvent::Haptic(pulse) => {
                let mut w = self.output.lock().unwrap();
                if w.active
                    && pulse.hand < 2
                    && pulse.frequency_hz.is_finite()
                    && pulse.amplitude.is_finite()
                {
                    w.send(Message::Haptic {
                        hand: pulse.hand as u8,
                        duration_s: Duration::from_nanos(pulse.duration_ns)
                            .as_secs_f32()
                            .min(10.),
                        freq: pulse.frequency_hz.clamp(0., 20000.),
                        amplitude: pulse.amplitude.clamp(0., 1.),
                    })?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn run(&mut self, events: Receiver<GameEvent>, reader: &mut Reader) -> Result<(), Error> {
        let stop = AtomicBool::new(false);
        // Keep tracking live while CNVG waits for an encode or teardown fence.
        // The reader owns only the headset state and the runtime's output.
        let headset = self.headset;
        let runtime = self.runtime;
        let idr = self.idr;
        thread::scope(|scope| {
            let input = scope.spawn(|| reader.track(runtime, headset, idr, &stop));
            let outcome = (|| {
                while !input.is_finished() {
                    self.update()?;
                    match events.recv_timeout(Duration::from_millis(10)) {
                        Ok(mut event) => {
                            // If bursty Beat Saber frames already queued up in the channel behind an
                            // earlier frame, retire the superseded frame pre-encode rather than
                            // flooding NVENC with stale work.
                            while matches!(event, GameEvent::Frame(_)) {
                                match events.try_recv() {
                                    Ok(next) => {
                                        if let GameEvent::Frame(stale) = event {
                                            self.runtime.frame_consumed(stale.number);
                                        }
                                        event = next;
                                    }
                                    Err(_) => break,
                                }
                            }
                            self.event(event)?;
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                Ok::<_, Error>(())
            })();
            stop.store(true, Ordering::Release);
            let result = input.join().unwrap();
            let detached = self.detach();
            outcome.and(result).and(detached)
        })
    }
}

impl VrBusClient<'_> {
    /// Negotiates the host state before the launcher observes the runtime
    /// control file. An offline headset uses the launcher's fallback size.
    pub fn run(self, initial_eye: (u32, u32), initial_fps: u32) -> Result<(), Error> {
        let io = RawDeviceIo::open(self.bus, Duration::from_secs(3))?;
        let mut reader = Reader {
            io: io.try_clone()?,
            bytes: [0; HEADER_BYTES + MAX_PAYLOAD],
        };
        let mut writer = Writer {
            io,
            bytes: Vec::with_capacity(HEADER_BYTES + 5 + MAX_AUDIO_BYTES),
            active: false,
            failed: false,
            audio_sequence: 0,
        };
        writer.send(Message::Hello)?;
        if reader.read()? != Message::HelloAck {
            return Err(BusError::InvalidState.into());
        }
        let Message::SessionState(session) = reader.read()? else {
            return Err(BusError::InvalidState.into());
        };
        let (eye, fps) = if session.connected {
            ((session.eye_w, session.eye_h), session.fps)
        } else {
            (initial_eye, initial_fps)
        };
        let output = Arc::new(Mutex::new(writer));
        let _audio = self
            .audio
            .map(|path| {
                let sink = Arc::clone(&output);
                AudioReceiver::forward(path, move |pcm| sink.lock().unwrap().audio(pcm))
            })
            .transpose()?;
        let (runtime, events) = RuntimeLink::start(self.control, eye, fps)?;
        let mut game = Game {
            runtime: &runtime,
            slots: SlotReceiver::bind(self.slots)?,
            output,
            headset: &Mutex::new(Headset {
                session,
                epoch: 0,
                revision: 0,
                room: RoomTracker::new(),
            }),
            idr: &AtomicBool::new(true),
            app: None,
            swapchain: None,
            epoch: 0,
            attachment: None,
            devices: &self,
        };
        game.run(events, &mut reader)
    }
}

#[cfg(test)]
#[path = "tests/vr_bus_client.rs"]
mod tests;
