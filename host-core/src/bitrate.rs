//! Adaptive eye-stream bitrate controller shared across macOS, Linux, and bare-metal CranOS hosts.
//!
//! Once a second the frame loop hands [`Control::tick`] what the headset reported in that second:
//! how many frames it showed and how many missed their display grid slot (late, replaced, or lost).
//! The controller lowers the target immediately on congestion bursts, holds briefly so in-flight
//! frames drain, remembers failed levels with exponential backoff, and raises smoothly while calm.

use core::time::Duration;

/// How often the frame loop calls [`Control::tick`].
pub const TICK: Duration = Duration::from_secs(1);

/// Starting target over a wireless/LAN network in bits per frame (100 Mbps at 120 Hz).
pub const NETWORK_START_FRAME_BITS: f64 = 100e6 / 120.0;

/// Starting bitrate target: the user's ceiling over USB cable, or a calm network start otherwise.
pub fn start_for(ceiling: u64, cable: bool, fps: f32) -> u64 {
    if cable {
        ceiling
    } else {
        ceiling.min((NETWORK_START_FRAME_BITS * f64::from(fps)) as u64)
    }
}

/// Default target bitrate for desktop panel streams (20 Mbps).
pub const DEFAULT_DESKTOP_BITRATE_BPS: u64 = 20_000_000;
/// Minimum target bitrate for desktop panel streams (6 Mbps).
pub const MIN_DESKTOP_BITRATE_BPS: u64 = 6_000_000;
/// Maximum target bitrate for desktop panel streams (40 Mbps at 4K 60 fps).
pub const MAX_DESKTOP_BITRATE_BPS: u64 = 40_000_000;
/// Default width requested for headset screen-share capture.
pub const SCREEN_SHARE_WIDTH: u32 = 1920;
/// Default height requested for headset screen-share capture.
pub const SCREEN_SHARE_HEIGHT: u32 = 1080;
/// Default frame rate requested for headset screen-share capture.
pub const SCREEN_SHARE_FPS: u32 = 60;
/// Default bitrate requested for headset screen-share capture (16 Mbps).
pub const SCREEN_SHARE_BITRATE_BPS: u32 = 16_000_000;
/// Default frame rate for host-direct crop recordings.
pub const CROP_RECORD_FPS: u32 = 30;
/// Default bitrate for host-direct crop recordings (16 Mbps).
pub const CROP_RECORD_BITRATE_BPS: u64 = 16_000_000;

/// Computes target bitrate in bps for a desktop or lifted-window stream sized `width x height`
/// at `fps`, scaled linearly from 4K 60 fps (`MAX_DESKTOP_BITRATE_BPS`).
pub const fn desktop_bitrate_bps(width: u32, height: u32, fps: u32) -> u64 {
    let eff_fps = if fps == 0 { 1 } else { fps };
    let pixels_per_sec = (width as u128) * (height as u128) * (eff_fps as u128);
    let ref_pps: u128 = 3840 * 2160 * 60;
    let scaled = (MAX_DESKTOP_BITRATE_BPS as u128 * pixels_per_sec / ref_pps) as u64;
    if scaled < MIN_DESKTOP_BITRATE_BPS {
        MIN_DESKTOP_BITRATE_BPS
    } else if scaled > MAX_DESKTOP_BITRATE_BPS {
        MAX_DESKTOP_BITRATE_BPS
    } else {
        scaled
    }
}

/// Lowest adaptive target bitrate (10 Mbps).
pub const FLOOR_BPS: u64 = 10_000_000;
const MIN_FRAMES_SHARE: f64 = 0.25;
const SILENT_TICKS: u32 = 2;
const CALM_SHARE: f64 = 0.042;
const BURST_SHARE: f64 = 0.125;
const SPAN_TICKS: usize = 5;
const SPAN_SHARE: f64 = 0.06;
const UNREPORTED_SLACK: f64 = 0.05;
const QUEUE_PERIODS: f64 = 1.5;
const CALM_TICKS: u32 = 3;
const RAISE: f64 = 1.1;
const RAISE_MIN_BPS: u64 = 1_000_000;
const CUT_MOST: f64 = 0.5;
const CUT_LEAST: f64 = 0.8;
const HOLD_TICKS: u32 = 1;
const START_TICKS: u32 = 2;
const SAFE_SHARE: f64 = 0.9;
const PROBE_WAIT_TICKS: u32 = 30;
const PROBE_WAIT_MOST: u32 = 240;
const SAME_LEVEL: f64 = 0.95;

/// What the headset reported in one second, and what the host sent in it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Second {
    /// Frames that showed or that the headset replaced.
    pub frames: u32,
    /// Frames that missed their point: late, replaced, or lost.
    pub missed: u32,
    /// Frames that the host handed to the encoder.
    pub sent: u32,
    /// Frames dropped before send because the link queue backed up.
    pub dropped: u32,
    /// Average time of a frame from send start to last packet, in ms.
    pub network_ms: f64,
}

impl Second {
    fn misses(&self) -> (u32, u32) {
        let slack = (f64::from(self.sent) * UNREPORTED_SLACK).ceil() as u32;
        let unreported = self.sent.saturating_sub(self.frames + slack);
        (self.missed + unreported, self.frames.max(self.sent))
    }

    fn share(&self) -> f64 {
        let (missed, frames) = self.misses();
        f64::from(missed) / f64::from(frames.max(1))
    }
}

/// Why the adaptive bitrate target changed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    /// Congestion or misses triggered a cut; `share` is the missed-frame share.
    Cut { from: u64, to: u64, share: f64 },
    /// Link stayed calm across `CALM_TICKS` consecutive seconds.
    Raise { from: u64, to: u64 },
    /// Headset reported no eye frames for `SILENT_TICKS` seconds (unseen / passthrough).
    Unseen { from: u64, to: u64 },
    /// Headset resumed reporting eye frames.
    Seen { from: u64, to: u64 },
}

pub struct Control {
    ceiling: u64,
    floor: u64,
    start: u64,
    fps: f32,
    target: u64,
    silent: u32,
    span: Vec<Second>,
    calm: u32,
    hold: u32,
    failed: Option<u64>,
    probe_in: u32,
    probe_wait: u32,
    min_frames: u32,
    queue_ms: f64,
}

enum Visibility {
    Changed(Change),
    Active(Second),
    Quiet,
}

impl Control {
    /// Creates an adaptive controller for `fps` with user bitrate `ceiling` starting at `start`.
    pub fn new(ceiling: u64, start: u64, fps: f32) -> Self {
        let floor = FLOOR_BPS.min(ceiling);
        let start = start.clamp(floor, ceiling);
        Self {
            ceiling,
            floor,
            start,
            fps,
            target: start,
            silent: 0,
            span: Vec::with_capacity(SPAN_TICKS),
            calm: 0,
            hold: START_TICKS,
            failed: None,
            probe_in: 0,
            probe_wait: PROBE_WAIT_TICKS,
            min_frames: (f64::from(fps) * MIN_FRAMES_SHARE).round() as u32,
            queue_ms: QUEUE_PERIODS * 1000.0 / f64::from(fps.max(1.0)),
        }
    }

    pub fn target(&self) -> u64 {
        self.target
    }

    pub fn ceiling(&self) -> u64 {
        self.ceiling
    }

    pub fn is_unseen(&self) -> bool {
        self.silent >= SILENT_TICKS
    }

    pub fn wake_if_unseen(&mut self) -> Option<Change> {
        if !self.is_unseen() {
            return None;
        }
        let from = self.target;
        *self = Self::new(self.ceiling, self.start, self.fps);
        Some(Change::Seen { from, to: self.target })
    }

    pub fn enter_unseen(&mut self) -> Option<Change> {
        let was_unseen = self.is_unseen();
        self.silent = SILENT_TICKS;
        self.span.clear();
        self.calm = 0;
        if was_unseen {
            return None;
        }
        let from = self.target;
        self.target = self.floor;
        Some(Change::Unseen { from, to: self.floor })
    }

    pub fn tick(&mut self, second: Option<Second>) -> Option<Change> {
        self.probe_in = self.probe_in.saturating_sub(1);
        let second = match self.update_visibility(second) {
            Visibility::Changed(change) => return Some(change),
            Visibility::Quiet => return None,
            Visibility::Active(second) => second,
        };
        if self.hold > 0 {
            self.hold -= 1;
            return None;
        }
        if self.span.len() == SPAN_TICKS {
            self.span.remove(0);
        }
        self.span.push(second);
        if second.share() >= BURST_SHARE || second.network_ms > self.queue_ms {
            return self.cut(second.share().max(BURST_SHARE));
        }
        let (missed, frames) = self
            .span
            .iter()
            .map(Second::misses)
            .fold((0, 0), |(m, f), (sm, sf)| (m + sm, f + sf));
        let span_share = f64::from(missed) / f64::from(frames.max(1));
        if self.span.len() == SPAN_TICKS && span_share >= SPAN_SHARE {
            return self.cut(span_share);
        }
        self.calm = if second.share() <= CALM_SHARE { self.calm + 1 } else { 0 };
        if self.calm < CALM_TICKS {
            return None;
        }
        self.calm = 0;
        self.raise()
    }

    pub fn tick_visibility(&mut self, second: Option<Second>) -> Option<Change> {
        match self.update_visibility(second) {
            Visibility::Changed(change) => Some(change),
            Visibility::Active(_) | Visibility::Quiet => None,
        }
    }

    fn update_visibility(&mut self, second: Option<Second>) -> Visibility {
        if self.is_unseen()
            && second.is_some_and(|s| s.frames > 0 && s.sent > 0 && s.sent < self.min_frames)
        {
            return self.wake_if_unseen().map_or(Visibility::Quiet, Visibility::Changed);
        }
        let full_link =
            |s: &Second| s.dropped > 0 && s.sent.saturating_sub(s.dropped) < self.min_frames;
        let Some(second) = second.filter(|s| s.frames >= self.min_frames || full_link(s)) else {
            return match second {
                Some(s) if s.sent >= self.min_frames => {
                    self.silence().map_or(Visibility::Quiet, Visibility::Changed)
                }
                _ => Visibility::Quiet,
            };
        };
        if let Some(change) = self.wake_if_unseen() {
            return Visibility::Changed(change);
        }
        self.silent = 0;
        Visibility::Active(second)
    }

    pub fn hold(&mut self) {
        self.hold = self.hold.max(START_TICKS);
        self.span.clear();
        self.calm = 0;
    }

    fn silence(&mut self) -> Option<Change> {
        self.silent = self.silent.saturating_add(1);
        if self.silent != SILENT_TICKS {
            return None;
        }
        let from = self.target;
        self.target = self.floor;
        Some(Change::Unseen { from, to: self.floor })
    }

    fn raise(&mut self) -> Option<Change> {
        let most = match self.failed {
            Some(failed) if self.probe_in > 0 => {
                self.ceiling.min((failed as f64 * SAFE_SHARE) as u64)
            }
            _ => self.ceiling,
        };
        let raised = whole_mbps((self.target as f64 * RAISE) as u64)
            .max(self.target + RAISE_MIN_BPS)
            .min(most);
        if raised <= self.target {
            return None;
        }
        let from = self.target;
        self.target = raised;
        if self.failed.is_some_and(|failed| from > failed) {
            self.failed = None;
            self.probe_wait = PROBE_WAIT_TICKS;
        }
        Some(Change::Raise { from, to: raised })
    }

    fn cut(&mut self, share: f64) -> Option<Change> {
        let from = self.target;
        self.span.clear();
        self.calm = 0;
        self.hold = HOLD_TICKS;
        let again = self.failed.is_some_and(|failed| from as f64 >= failed as f64 * SAME_LEVEL);
        self.probe_wait =
            if again { (self.probe_wait * 2).min(PROBE_WAIT_MOST) } else { PROBE_WAIT_TICKS };
        self.probe_in = self.probe_wait;
        self.failed = Some(from);
        let to = whole_mbps((from as f64 * (1.0 - 2.0 * share).clamp(CUT_MOST, CUT_LEAST)) as u64)
            .max(self.floor);
        if to >= from {
            return None;
        }
        self.target = to;
        Some(Change::Cut { from, to, share })
    }
}

fn whole_mbps(bps: u64) -> u64 {
    bps / 1_000_000 * 1_000_000
}
