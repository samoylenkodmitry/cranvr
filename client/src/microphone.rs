//! The headset's microphone for the host's games (issue #94).
//!
//! The host asks with `HostMsg::Microphone(true)` while a game records from the device "cranvr
//! microphone" under Wine, and with `false` after it stops. The client records only in between, so
//! the microphone costs nothing while no game records.
//!
//! Cranpose's `backend::open_microphone` opens an AAudio input stream in low-latency mode on a
//! Quest (negotiating the HAL's native format at 48 kHz with `InputPreset::VoiceCommunication` by
//! default; `microphone_preset=voice_performance|recognition|generic` selects another preset). On
//! Quest 3, `VoiceCommunication` routes to the primary input's `FastCapture` track (240-frame /
//! 5 ms bursts, `PERFORMANCE_MODE_LOW_LATENCY`), whereas the other presets route to the raw input
//! profile that lacks `FastCapture` and fall back to 960-frame non-fast capture. The recorder runs
//! on the input thread, mixes down to mono 48 kHz and wakes the sender thread lock-freely via
//! `Thread::unpark`. The sender transmits 10 ms datagrams (`ClientDatagram::Microphone`, 16 bits)
//! carrying the capture timestamp of the first frame.
//!
//! Test launch arguments (accepted only through `AdbStart`):
//! - `microphone_test=tone` sends a continuous 1 kHz sine wave (0.5 amplitude) without opening
//!   the hardware microphone, proving the client -> host -> Wine ring path silently.
//! - `microphone_test=bursts` sends 20 ms 1 kHz bursts every 500 ms with onset logging.
//! - `microphone_speaker_clicks=true` opens an output click generator on the headset's own
//!   speaker during real microphone capture and logs `(round_trip - output_latency)` alongside
//!   AAudio's reported `input_latency`.

use cranpose_audio::{
    backend::{self, AudioSink, InputFormat, InputPreset, Recorder, Renderer},
    ring, RenderStatus,
};
use cranpose::{microphone_permission, request_microphone_permission, MicrophonePermission};
use cranvr_proto::{
    clock::now_ns,
    link::ClientLink,
    message::{ClientDatagram, Microphone, MICROPHONE_FORMAT, MICROPHONE_FRAMES},
};
use std::{
    f32::consts::TAU,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const RATE: f64 = MICROPHONE_FORMAT.sample_rate as f64;
/// 200 ms: the sender drains on wake, so the queue never fills
const QUEUE_FRAMES: usize = 9600;
/// Fallback wakeup interval while waiting for samples or shutdown
const PARK_TIMEOUT: Duration = Duration::from_millis(50);
/// How long the app waits for the person's answer to the permission
const PERMISSION_WAIT: Duration = Duration::from_secs(60);
const LOG_EVERY: Duration = Duration::from_secs(5);

/// Synthetic test signal for silent end-to-end verification (`microphone_test=tone|bursts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestSignal {
    Tone,
    Bursts,
}

impl TestSignal {
    pub(crate) fn from_arg(arg: Option<&str>) -> Option<Self> {
        match arg {
            Some("tone") => Some(Self::Tone),
            Some("bursts") => Some(Self::Bursts),
            _ => None,
        }
    }

    pub(crate) const BURST_PERIOD_FRAMES: u64 = 24_000;
    pub(crate) const BURST_LEN_FRAMES: u64 = 960;
    pub(crate) const TONE_HZ: f64 = 1000.0;

    /// One 48 kHz mono 16-bit sample at `frame`.
    pub(crate) fn sample(self, frame: u64) -> i16 {
        let active = match self {
            Self::Tone => true,
            Self::Bursts => frame % Self::BURST_PERIOD_FRAMES < Self::BURST_LEN_FRAMES,
        };
        if !active {
            return 0;
        }
        let phase = (frame as f64 * Self::TONE_HZ / RATE) as f32 * TAU;
        (phase.sin() * 0.5 * 32767.0) as i16
    }
}

pub(crate) fn preset_from_arg(arg: Option<&str>) -> InputPreset {
    match arg {
        Some("voice_performance") => InputPreset::VoicePerformance,
        Some("recognition") => InputPreset::VoiceRecognition,
        Some("generic") => InputPreset::Generic,
        _ => InputPreset::VoiceCommunication,
    }
}

/// The recording of this session, while the host asks for it
static RECORDING: Mutex<Option<Recording>> = Mutex::new(None);

struct Recording {
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}

/// The host's wish of `HostMsg::Microphone`.
pub fn on_wish(link: &Arc<ClientLink>, record: bool) {
    let mut recording = RECORDING.lock().unwrap();
    match (record, recording.is_some()) {
        (true, false) => {
            log::info!("microphone: the host asks to record");
            let stop = Arc::new(AtomicBool::new(false));
            let (link, flag) = (Arc::clone(link), Arc::clone(&stop));
            match thread::Builder::new().name("cranvr-microphone".into()).spawn(move || record_until(&link, &flag)) {
                Ok(thread) => *recording = Some(Recording { stop, thread }),
                Err(e) => log::warn!("microphone: no thread: {e}"),
            }
        }
        (false, true) => {
            log::info!("microphone: the host asks to stop");
            drop(recording);
            close();
        }
        _ => {}
    }
}

/// Ends the recording, at the end of a session or when the host asks.
pub fn close() {
    let recording = RECORDING.lock().unwrap().take();
    if let Some(recording) = recording {
        recording.stop.store(true, Ordering::Relaxed);
        recording.thread.thread().unpark();
        recording.thread.join().ok();
    }
}

/// Stream frame-zero time on the protocol clock so any sample index resolves to a timestamp.
struct Origin(AtomicU64);

impl Origin {
    fn at(&self, frame: u64) -> u64 {
        self.0.load(Ordering::Relaxed) + (frame as f64 * 1e9 / RATE) as u64
    }
}

/// Runs on the real-time input thread: downmixes/resamples to mono 48 kHz and unparks the sender.
struct Capture {
    queue: ring::Producer<i16>,
    /// Capture time of frame 0 (hardware timestamp when available)
    origin: Arc<Origin>,
    /// Callback arrival time of frame 0 (for speaker-to-mic round-trip measurement)
    received: Arc<Origin>,
    sender: thread::Thread,
    written: u64,
    since_wake: usize,
    phase: f64,
    last: f32,
    dropped: Arc<AtomicU64>,
}

impl Recorder for Capture {
    fn record(&mut self, input: &[f32], format: InputFormat, captured: Option<Instant>) {
        let channels = format.channels.max(1);
        let now = now_ns();
        let frame_offset = (self.written as f64 * 1e9 / RATE) as u64;
        self.received.0.store(now.saturating_sub(frame_offset), Ordering::Relaxed);
        let at = captured.map_or(now, |captured| now.saturating_sub(captured.elapsed().as_nanos() as u64));
        self.origin.0.store(at.saturating_sub(frame_offset), Ordering::Relaxed);
        let step = f64::from(format.sample_rate) / RATE;
        for frame in input.chunks_exact(channels) {
            let value = frame.iter().sum::<f32>() / channels as f32;
            if step == 1.0 {
                self.put(value);
                continue;
            }
            while self.phase < 1.0 {
                let t = self.phase as f32;
                self.put(self.last + (value - self.last) * t);
                self.phase += step;
            }
            self.phase -= 1.0;
            self.last = value;
        }
    }
}

impl Capture {
    fn put(&mut self, value: f32) {
        let sample = (value.clamp(-1.0, 1.0) * 32767.0) as i16;
        if self.queue.push(sample).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.written += 1;
        self.since_wake += 1;
        if self.since_wake >= MICROPHONE_FRAMES {
            self.since_wake -= MICROPHONE_FRAMES;
            self.sender.unpark();
        }
    }
}

/// Real-time speaker click renderer for measuring physical speaker-to-mic round-trip latency on a
/// headset without a person speaking (`microphone_speaker_clicks=true`).
pub(crate) struct ClickRenderer {
    rate: f32,
    channels: usize,
    frame: u64,
    click_seq: u64,
    last_write_ns: Arc<AtomicU64>,
    published_seq: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

impl ClickRenderer {
    pub(crate) fn new(last_write_ns: Arc<AtomicU64>, published_seq: Arc<AtomicU64>, stop: Arc<AtomicBool>) -> Self {
        Self { rate: 48_000.0, channels: 2, frame: 0, click_seq: 0, last_write_ns, published_seq, stop }
    }
}

impl Renderer for ClickRenderer {
    fn set_device_format(&mut self, sample_rate: f32, channels: usize) {
        self.rate = sample_rate.max(1.0);
        self.channels = channels.max(1);
    }

    fn render(&mut self, output: &mut [f32]) -> RenderStatus {
        if self.stop.load(Ordering::Relaxed) {
            output.fill(0.0);
            return RenderStatus::Idle;
        }
        let channels = self.channels.max(1);
        let frames = output.len() / channels;
        let rate = self.rate as u64;
        // Initial 600 ms settle lets output/input timestamps and mic noise floor initialize.
        let settle = rate * 6 / 10;
        let period = rate;
        let burst = (rate / 200).max(1); // 5 ms quiet 2 kHz click
        let callback_now = now_ns();
        for i in 0..frames {
            let f = self.frame + i as u64;
            let sample = if f >= settle {
                let in_period = (f - settle) % period;
                if in_period == 0 {
                    self.click_seq += 1;
                    let offset_ns = (i as f64 * 1e9 / f64::from(self.rate)) as u64;
                    self.last_write_ns.store(callback_now + offset_ns, Ordering::Release);
                    self.published_seq.store(self.click_seq, Ordering::Release);
                }
                if in_period < burst {
                    let phase = (in_period as f32 * 2000.0 / self.rate) * TAU;
                    phase.sin() * 0.15
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let base = i * channels;
            for ch in 0..channels {
                output[base + ch] = sample;
            }
        }
        self.frame += frames as u64;
        RenderStatus::Continue
    }
}

struct SpeakerClicks {
    sink: Box<dyn AudioSink>,
    last_write_ns: Arc<AtomicU64>,
    published_seq: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

impl SpeakerClicks {
    fn start() -> Option<Self> {
        let last_write_ns = Arc::new(AtomicU64::new(0));
        let published_seq = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let renderer = ClickRenderer::new(Arc::clone(&last_write_ns), Arc::clone(&published_seq), Arc::clone(&stop));
        match backend::open(Box::new(renderer)) {
            Ok(sink) => {
                log::info!("microphone: speaker click generator started for round-trip measurement");
                Some(Self { sink, last_write_ns, published_seq, stop })
            }
            Err(e) => {
                log::warn!("microphone: speaker click generator did not open: {e}");
                None
            }
        }
    }
}

impl Drop for SpeakerClicks {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ClickMeasurement {
    pub(crate) seq: u64,
    pub(crate) round_trip_ms: f64,
    pub(crate) output_latency_ms: Option<f64>,
    pub(crate) net_capture_ms: Option<f64>,
    pub(crate) peak: f32,
}

#[derive(Clone, Copy)]
struct PendingClick {
    seq: u64,
    write_ns: u64,
    output_latency_ns: Option<u64>,
}

/// Tracks headset speaker clicks against incoming real microphone samples to report
/// `(round_trip - output_latency)` on one clock with zero clock-sync error. Uses both a
/// broadband peak trigger and a 5 ms 2 kHz quadrature matched filter so quiet clicks at low
/// headset volume are measured accurately without raising speaker level.
pub(crate) struct AcousticRoundTrip {
    seen_seq: u64,
    calibrating_frames: u64,
    ambient_peak: f32,
    ambient_tone_peak: f32,
    ring: [f32; Self::TONE_WINDOW],
    ring_pos: usize,
    pending: Option<PendingClick>,
    tone_peak: Option<(f32, u64, u64)>,
}

impl AcousticRoundTrip {
    pub(crate) const CALIBRATE_FRAMES: u64 = 19_200; // 400 ms ambient baseline
    const MIN_THRESHOLD: f32 = 0.015;
    const TONE_WINDOW: usize = 240; // 5 ms at 48 kHz (10 cycles of 2 kHz)
    const TONE_STEP: usize = 24; // 0.5 ms (1 cycle of 2 kHz)
    const PEAK_HOLD_FRAMES: u64 = 384; // 8 ms after crossing threshold to locate peak
    const CLICK_DURATION_NS: u64 = 5_000_000;
    const MIN_TONE_THRESHOLD: f32 = 0.00012;

    pub(crate) fn new() -> Self {
        Self {
            seen_seq: 0,
            calibrating_frames: 0,
            ambient_peak: 0.0,
            ambient_tone_peak: 0.0,
            ring: [0.0; Self::TONE_WINDOW],
            ring_pos: 0,
            pending: None,
            tone_peak: None,
        }
    }

    pub(crate) fn note_click(&mut self, seq: u64, write_ns: u64, output_latency: Option<Duration>) -> bool {
        if seq == 0 || seq <= self.seen_seq {
            return false;
        }
        self.seen_seq = seq;
        self.tone_peak = None;
        self.pending = Some(PendingClick {
            seq,
            write_ns,
            output_latency_ns: output_latency.map(|d| d.as_nanos() as u64),
        });
        true
    }

    pub(crate) fn threshold(&self) -> f32 {
        (self.ambient_peak * 4.0).max(Self::MIN_THRESHOLD)
    }

    pub(crate) fn tone_threshold(&self) -> f32 {
        (self.ambient_tone_peak * 6.0).max(Self::MIN_TONE_THRESHOLD)
    }

    fn tone_magnitude(&self) -> f32 {
        // 2 kHz at 48 kHz has period 24, and TONE_WINDOW (240) is an exact multiple of 24, so
        // slot `i` always has the same 2 kHz phase regardless of ring wrap.
        let (mut re, mut im) = (0.0f32, 0.0f32);
        for (i, &sample) in self.ring.iter().enumerate() {
            let angle = (i % Self::TONE_STEP) as f32 * (TAU / Self::TONE_STEP as f32);
            re += sample * angle.cos();
            im += sample * angle.sin();
        }
        re.hypot(im) * (2.0 / Self::TONE_WINDOW as f32)
    }

    fn finish_click(&mut self, click: PendingClick, onset_ns: u64, peak: f32) -> ClickMeasurement {
        self.pending = None;
        self.tone_peak = None;
        let round_trip_ms = onset_ns.saturating_sub(click.write_ns) as f64 / 1e6;
        let output_latency_ms = click.output_latency_ns.map(|ns| ns as f64 / 1e6);
        let net_capture_ms = output_latency_ms.map(|out| round_trip_ms - out);
        ClickMeasurement { seq: click.seq, round_trip_ms, output_latency_ms, net_capture_ms, peak }
    }

    pub(crate) fn observe(&mut self, sample: i16, recv_ns: u64) -> Option<ClickMeasurement> {
        let signed = f32::from(sample) / 32768.0;
        let level = signed.abs();
        self.ring[self.ring_pos] = signed;
        self.ring_pos = (self.ring_pos + 1) % Self::TONE_WINDOW;
        let at_step = self.ring_pos.is_multiple_of(Self::TONE_STEP);

        if self.calibrating_frames < Self::CALIBRATE_FRAMES {
            self.calibrating_frames += 1;
            if level > self.ambient_peak {
                self.ambient_peak = level;
            }
            if at_step && self.calibrating_frames >= Self::TONE_WINDOW as u64 {
                let mag = self.tone_magnitude();
                if mag > self.ambient_tone_peak {
                    self.ambient_tone_peak = mag;
                }
            }
            return None;
        }
        let click = self.pending?;
        if recv_ns < click.write_ns {
            return None;
        }
        if self.tone_peak.is_none() && level >= self.threshold() {
            return Some(self.finish_click(click, recv_ns, level));
        }
        if !at_step {
            return None;
        }
        let mag = self.tone_magnitude();
        if let Some((best_mag, best_ns, elapsed)) = self.tone_peak {
            let (best_mag, best_ns) = if mag > best_mag { (mag, recv_ns) } else { (best_mag, best_ns) };
            let elapsed = elapsed + Self::TONE_STEP as u64;
            if elapsed >= Self::PEAK_HOLD_FRAMES {
                let onset_ns = best_ns.saturating_sub(Self::CLICK_DURATION_NS).max(click.write_ns);
                return Some(self.finish_click(click, onset_ns, best_mag));
            }
            self.tone_peak = Some((best_mag, best_ns, elapsed));
        } else if mag >= self.tone_threshold() {
            self.tone_peak = Some((mag, recv_ns, 0));
        }
        None
    }
}

/// Sends a deterministic synthetic 48 kHz mono tone or burst train while `HostMsg::Microphone(true)`
/// holds, proving the headset -> host -> `microphone.pcm` -> Wine path without anyone speaking.
fn send_test_signal(link: &ClientLink, stop: &AtomicBool, signal: TestSignal) {
    log::info!("microphone: test signal started ({signal:?})");
    let started = Instant::now();
    let mut datagram = ClientDatagram::Microphone(Microphone { sequence: 0, captured: 0, pcm: Vec::with_capacity(MICROPHONE_FRAMES * 2) });
    let (mut frame, mut sent, mut bursts) = (0u64, 0u64, 0u64);
    while !stop.load(Ordering::Relaxed) {
        let due = (started.elapsed().as_secs_f64() * RATE) as u64;
        while frame + MICROPHONE_FRAMES as u64 <= due && !stop.load(Ordering::Relaxed) {
            let captured = now_ns();
            let ClientDatagram::Microphone(message) = &mut datagram else { unreachable!("the datagram is the microphone's") };
            message.captured = captured;
            message.pcm.clear();
            for k in frame..frame + MICROPHONE_FRAMES as u64 {
                if signal == TestSignal::Bursts && k % TestSignal::BURST_PERIOD_FRAMES == 0 {
                    bursts += 1;
                    log::info!("microphone: test burst #{bursts} at {captured} ns");
                }
                message.pcm.extend_from_slice(&signal.sample(k).to_le_bytes());
            }
            link.duplex.send_datagram(&datagram).ok();
            let ClientDatagram::Microphone(message) = &mut datagram else { unreachable!("the datagram is the microphone's") };
            message.sequence = message.sequence.wrapping_add(1);
            frame += MICROPHONE_FRAMES as u64;
            sent += 1;
        }
        thread::park_timeout(Duration::from_millis(2));
    }
    log::info!("microphone: test signal stopped ({sent} datagrams)");
}

/// Waits for the permission, records and sends until `stop`.
fn record_until(link: &ClientLink, stop: &AtomicBool) {
    if let Some(signal) = TestSignal::from_arg(crate::launch::args().string("microphone_test")) {
        send_test_signal(link, stop, signal);
        return;
    }
    let asked = Instant::now();
    while microphone_permission() != MicrophonePermission::Granted {
        if asked.elapsed() >= PERMISSION_WAIT || stop.load(Ordering::Relaxed) {
            log::warn!("microphone: no permission to record ({:?})", microphone_permission());
            return;
        }
        if asked.elapsed() < Duration::from_millis(10) {
            log::info!("microphone: asking for the permission to record");
            request_microphone_permission();
        }
        thread::park_timeout(Duration::from_millis(200));
    }
    let (producer, mut consumer) = ring::channel::<i16>(QUEUE_FRAMES);
    let origin = Arc::new(Origin(AtomicU64::new(now_ns())));
    let received = Arc::new(Origin(AtomicU64::new(now_ns())));
    let dropped = Arc::new(AtomicU64::new(0));
    let capture = Capture {
        queue: producer,
        origin: Arc::clone(&origin),
        received: Arc::clone(&received),
        sender: thread::current(),
        written: 0,
        since_wake: 0,
        phase: 0.0,
        last: 0.0,
        dropped: Arc::clone(&dropped),
    };
    let preset = preset_from_arg(crate::launch::args().string("microphone_preset"));
    let source = match backend::open_microphone(Box::new(capture), preset) {
        Ok(source) => source,
        Err(e) => {
            log::warn!("microphone: the microphone did not open: {e}");
            return;
        }
    };
    let speaker_clicks = if crate::launch::args().boolean("microphone_speaker_clicks").unwrap_or(false) {
        SpeakerClicks::start()
    } else {
        None
    };
    let mut round_trip = AcousticRoundTrip::new();
    log::info!("microphone: recording ({preset:?}, burst {:?})", source.frames_per_burst());
    // One datagram that the loop fills again each time
    let mut datagram = ClientDatagram::Microphone(Microphone { sequence: 0, captured: 0, pcm: Vec::with_capacity(MICROPHONE_FRAMES * 2) });
    let (mut taken, mut sent, mut since) = (0u64, 0u64, Instant::now());
    while !stop.load(Ordering::Relaxed) && source.is_running() {
        if let Some(clicks) = &speaker_clicks {
            let seq = clicks.published_seq.load(Ordering::Acquire);
            let write_ns = clicks.last_write_ns.load(Ordering::Acquire);
            let out_lat = clicks.sink.output_latency();
            if round_trip.note_click(seq, write_ns, out_lat) {
                let out_str = out_lat.map_or("unknown".to_string(), |d| format!("{:.1} ms", d.as_secs_f64() * 1e3));
                log::info!(
                    "microphone: speaker click #{seq} played (output_latency {out_str}, ambient_threshold {:.3}, tone_threshold {:.5})",
                    round_trip.threshold(),
                    round_trip.tone_threshold()
                );
            }
        }
        while let Some(sample) = consumer.pop() {
            if speaker_clicks.is_some() {
                if let Some(m) = round_trip.observe(sample, received.at(taken)) {
                    let out = m.output_latency_ms.map_or("unknown".to_string(), |v| format!("{v:.1} ms"));
                    let net = m.net_capture_ms.map_or("unknown".to_string(), |v| format!("{v:.1} ms"));
                    let aaudio = source.input_latency().map_or("unknown".to_string(), |d| format!("{:.1} ms", d.as_secs_f64() * 1e3));
                    log::info!(
                        "microphone: speaker click #{} heard: round_trip {:.1} ms, output_latency {out}, net_capture {net}, aaudio_input_latency {aaudio}, peak {:.5}",
                        m.seq,
                        m.round_trip_ms,
                        m.peak
                    );
                }
            }
            let ClientDatagram::Microphone(message) = &mut datagram else { unreachable!("the datagram is the microphone's") };
            if message.pcm.is_empty() {
                message.captured = origin.at(taken);
            }
            message.pcm.extend_from_slice(&sample.to_le_bytes());
            taken += 1;
            if message.pcm.len() == MICROPHONE_FRAMES * 2 {
                link.duplex.send_datagram(&datagram).ok();
                let ClientDatagram::Microphone(message) = &mut datagram else { unreachable!("the datagram is the microphone's") };
                message.sequence = message.sequence.wrapping_add(1);
                message.pcm.clear();
                sent += 1;
            }
        }
        if since.elapsed() >= LOG_EVERY {
            let age = source.input_latency().map_or("unknown".to_string(), |age| format!("{:.1} ms", age.as_secs_f64() * 1e3));
            log::info!(
                "microphone: {:.1} datagrams a second, input latency {age}, {} overruns, {} frames lost in the queue",
                sent as f64 / since.elapsed().as_secs_f64(),
                source.overrun_count().unwrap_or(0),
                dropped.swap(0, Ordering::Relaxed)
            );
            (sent, since) = (0, Instant::now());
        }
        thread::park_timeout(PARK_TIMEOUT);
    }
    drop(speaker_clicks);
    log::info!("microphone: stopped");
}

#[cfg(test)]
#[path = "tests/microphone.rs"]
mod tests;
