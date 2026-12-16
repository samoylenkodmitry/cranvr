//! What the host's frame loop needs from a headset's link. cranvr's own protocol (`native.rs`)
//! stands behind it. The frame loop, the encoder and the pacer see only this interface, so tests
//! can put a fake link behind it.
//!
//! The interface has four parts:
//! - events from the headset: a connection, a tracking sample, buttons (`EventSource`);
//! - poses for a frame and the headset's display clock;
//! - what goes to the headset: encoded frames, the decoder configuration, haptics;
//! - numbers about the link, for the stats line.

use crate::{
    pose::{DeviceMotion, Pose, Quat, Vec3, ViewsConfig},
    runtime_link::Haptic,
    session::Negotiated,
};
use cranvr_proto::{
    message::Focus,
    tracking::{Features, Tracked},
};
use serde_json::Value;
use std::{net::IpAddr, sync::mpsc::RecvTimeoutError, time::Duration};

pub mod display_lock;
pub mod native;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    Head,
    LeftHand,
    RightHand,
}

/// A button or an analog input of a controller, under its path id (`cranvr_common::inputs`). The
/// runtime in Wine reads these ids, so the link maps its inputs to them.
#[derive(Clone, Copy, Debug)]
pub struct Button {
    pub path_id: u64,
    /// The value is an analog one, not 0 or 1
    pub scalar: bool,
    pub value: f32,
}

/// Link and headset capabilities reported when a client connects, forwarded to the Mac app for
/// hardware- and link-aware stream recommendations.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkCaps {
    /// Reported wired USB downstream link speed in kbps, when known.
    pub link_kbps: Option<u32>,
    /// True when the headset advertises 11-bit direct GPU EAC decoding.
    pub supports_eac: bool,
    /// True when the headset can unwarp foveated frames.
    pub supports_foveation: bool,
    /// Refresh rates the headset display supports, in Hz.
    pub refresh_rates: Vec<f32>,
}

pub enum Event {
    /// A headset connected. `stream` is what the two sides agreed on. `cable` says that the link
    /// runs over a USB cable: `adb reverse` or the headset's USB network.
    Connected { stream: Negotiated, ip: IpAddr, cable: bool, screen_capture: bool, media_sync: bool, caps: LinkCaps },
    Disconnected,
    /// The headset sent a new tracking sample. The sample time is on the headset's clock. Frames
    /// carry it back.
    Tracking { sample_ns: u64 },
    Views(ViewsConfig),
    Buttons(Vec<Button>),
    /// The client lost video and wants a frame that it can start from
    RequestIdr,
    /// The headset's origin moved, because the user recentered. The poses that follow are relative
    /// to the new origin.
    Recenter,
    /// A press on a button of the headset's console, as a JSON text (see `status::console_request`).
    Console(String),
    /// The tracking features that the headset offers (see `cranvr_proto::tracking`). The set is
    /// empty while no headset is connected.
    TrackingOffer(Features),
    /// Hands, body, face or eyes of one headset frame, for a feature that the host wished. Poses lie
    /// in the room of the host's scenes: the floor of the headset is at height 0.
    Tracked(Tracked),
    /// The app on the headset lost or regained the input focus, or the headset hides it (see
    /// `cranvr_proto::message::Focus`). The link has released the inputs already. The host stops
    /// the stream while the app is not focused.
    Focus(Focus),
    /// The hands that the headset's app holds back from the game, left then right: each points at
    /// a panel of the app (see `cranvr_proto::message::InputHold`). The link gives the game rest
    /// values for the buttons of a held hand already. This event is for the hand that a pinch
    /// makes a controller of: its pinch counts for the panel only.
    Held([bool; 2]),
    /// Updates the game render scale (`0.3..=1.0`) and rewrites `runtime-control.txt` without
    /// restarting the host.
    GameScale(f32),
    /// Updates how Mac and headset sound routes live without restarting the host.
    AudioOutput(cranvr_common::audio::AudioOutput),
}

/// Where the events of a link come from. The host's event loop owns it.
pub trait EventSource: Send {
    fn next(&mut self, timeout: Duration) -> Result<Event, RecvTimeoutError>;
}

/// A part of an encoded frame. Today the encoder makes one slice per frame, which covers all of it.
pub struct FrameSlice {
    /// x, y, width, height in the encoded frame's pixels
    pub rect: [u32; 4],
    /// The encoded bytes, Annex B
    pub data: Vec<u8>,
}

/// When the next frame should start and which display time it aims for (see `display_lock.rs`).
#[derive(Clone, Copy, Debug)]
pub struct FramePlan {
    /// The time until the frame should start. Zero when it is due.
    pub start_in: Duration,
    /// The headset's display time that the frame aims for, on the headset's clock
    pub target: u64,
    /// The planned start, on the headset's clock
    pub start: u64,
}

/// Identifies one slice of a multi-slice frame when slices go on the wire independently as each
/// slice encoder finishes, sharing one wire `frame` index and the full frame's slice layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireSlice {
    pub frame: u32,
    pub slice: u8,
    pub rects: Vec<[u32; 4]>,
}

/// An encoded frame and what the headset needs to show it.
pub struct OutFrame {
    /// The plan that the frame followed, when the link locks its frames to the display
    pub plan: Option<FramePlan>,
    /// The tracking sample that the frame was rendered for
    pub sample_ns: u64,
    pub idr: bool,
    /// True when the frame is a VideoToolbox LTR refresh P-frame recovering from packet loss
    pub ltr_refresh: bool,
    /// VideoToolbox LTR acknowledgement token attached to this frame, if any
    pub ltr_token: Option<i64>,
    /// The pose that each eye was rendered from. Only links that `wants_eye_poses` read them.
    pub eye_poses: [Pose; 2],
    pub slices: Vec<FrameSlice>,
    /// Present when one slice of a multi-slice frame is sent on its own as soon as it finishes.
    pub wire_slice: Option<WireSlice>,
}

/// What the headset reported about the eye stream since the last look (`Headset::take_link_window`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LinkWindow {
    /// Frames that the headset showed, early, on time or late, and frames that it replaced or that
    /// never came (see `display_lock::Stats`)
    pub frames: u32,
    /// Frames that showed one or more points after their target
    pub late: u32,
    /// Frames that the headset replaced with a newer one, or that never came
    pub replaced: u32,
    /// Frames with a network time, and the sum and the largest of those times, in ms: from the
    /// start of the host's send to the last packet at the headset
    pub network_frames: u32,
    pub network_ms: f64,
    pub network_max_ms: f64,
    /// Frames that the host sent, their bytes on the wire, and the time that the host's send of a
    /// frame took (sum and largest, in ms)
    pub sent_frames: u32,
    pub sent_bytes: u64,
    pub send_ms: f64,
    pub send_max_ms: f64,
    /// UDP packets that the system refused for lack of buffer space
    pub refused_sends: u64,
    /// Frames with a display time, and the sum of their times from the pose to the display, in ms
    pub display_frames: u32,
    pub display_ms: f64,
    /// This is the first look at a new session
    pub first: bool,
    /// The session runs over a USB cable
    pub cable: bool,
}

impl LinkWindow {
    /// The frames that missed their point: late or replaced
    pub fn missed(&self) -> u32 {
        self.late + self.replaced
    }
}

pub trait Headset: Send + Sync {
    /// The time until the headset's display shows its next frame, when the link knows it.
    fn until_next_vsync(&self) -> Option<Duration>;

    /// The headset's live measured display cadence period (`1x` at full rate or `2x` at half
    /// cadence), when the link tracks the display clock.
    fn display_period(&self) -> Option<Duration> {
        None
    }

    /// The pose of a device at a tracking sample.
    fn motion(&self, device: Device, sample_ns: u64) -> Option<DeviceMotion>;

    /// The pose of a device at a tracking sample, moved by its velocities to the headset's display
    /// time `target`. A link without a display clock gives the pose of the sample.
    fn motion_at(&self, device: Device, sample_ns: u64, _target: u64) -> Option<DeviceMotion> {
        self.motion(device, sample_ns)
    }

    /// The aim pose of a controller at a tracking sample: where it points. `motion` gives the grip
    /// pose, the place of the hand that holds the controller. A link whose headset reports one
    /// pose per hand has no separate aim pose and returns `None`.
    fn aim_motion(&self, _device: Device, _sample_ns: u64) -> Option<DeviceMotion> {
        None
    }

    /// The aim pose of a controller at a tracking sample, moved to the display time `target` like
    /// `motion_at`.
    fn aim_motion_at(&self, device: Device, sample_ns: u64, _target: u64) -> Option<DeviceMotion> {
        self.aim_motion(device, sample_ns)
    }

    /// The headset display time at which `sample_ns`'s poses are valid, on the headset's clock.
    fn sample_display_time(&self, _sample_ns: u64) -> Option<u64> {
        None
    }

    /// How far ahead of `sample_ns`'s display time a game's poses should be predicted, in seconds.
    fn game_horizon_s(&self, _sample_ns: u64) -> Option<f32> {
        None
    }

    /// Clears learned game display horizons when a game session ends.
    fn reset_game_horizon(&self) {}

    /// Drops pending display-lock frames across an unseen or paused gap.
    fn clear_in_flight(&self) {}

    /// Where the next frame of the host's own scene should start so that it reaches the headset's
    /// display on its grid. `None` when the link does not lock its frames to the display, or does
    /// not know the display yet. The frame loop then renders at the arrival of a pose.
    fn frame_plan(&self) -> Option<FramePlan> {
        None
    }

    /// Whether the frame loop should start the planned frame now, at the arrival of a pose, and not
    /// wait for the plan's start (see `DisplayLock::starts_early`).
    fn start_early(&self, _plan: &FramePlan) -> bool {
        false
    }

    /// The frame loop takes the plan with this target and renders. `late` is how long after the
    /// planned start it began.
    fn frame_started(&self, _target: u64, _late: Duration) {}

    /// The share of a frame's budget that the pacer needs before it draws a frame for a new pose
    /// (see `Pacer::with_ready`). A client that sends several poses per refresh keeps the default.
    fn pacer_ready(&self) -> f32 {
        crate::pacer::READY
    }

    /// Whether `send_frame` reads `OutFrame::eye_poses`. The frame loop computes them only then.
    fn wants_eye_poses(&self) -> bool {
        false
    }

    /// Whether the link takes a second frame for the same tracking sample, which the frame loop
    /// numbers with the sample's time plus a few nanoseconds.
    fn repeats_samples(&self) -> bool {
        false
    }

    /// The parameter sets of the HEVC stream (VPS, SPS and PPS in Annex B).
    fn set_decoder_config(&self, config: Vec<u8>);

    /// Allocates the next wire frame index so multi-slice frames share one index across slices.
    fn next_frame_index(&self) -> u32 {
        0
    }

    /// Sends an encoded frame.
    fn send_frame(&self, frame: OutFrame);

    /// The frame loop handed the frame for this sample to the encoder.
    fn frame_submitted(&self, sample_ns: u64);

    /// What the headset reported about the eye stream's frames since the last call, for the
    /// bitrate's control (`bitrate.rs`). `None` while no headset is connected. The counts are
    /// apart from those of `take_stats`, so each reader empties only its own.
    fn take_link_window(&self) -> Option<LinkWindow>;

    /// Whether the session runs over a USB cable, while a headset is connected. The bitrate's
    /// control starts lower over a network (`bitrate::start_for`).
    fn link_is_cable(&self) -> Option<bool>;

    /// Whether the active session carries video over UDP (where packet loss can happen).
    fn media_is_udp(&self) -> Option<bool> {
        None
    }

    /// Whether the active session sends low-latency datagrams over UDP (true for UDP and hybrid USB).
    fn datagrams_are_udp(&self) -> Option<bool> {
        None
    }

    /// Drains newly confirmed VideoToolbox LTR tokens reported by the headset for `slice`.
    fn take_ltr_acks_for(&self, _slice: usize) -> Vec<i64> {
        Vec::new()
    }

    /// Decides whether a client keyframe request can recover via LTR refresh (`true`) or needs a
    /// full IDR (`false`).
    fn request_ltr_recovery(&self) -> bool {
        false
    }

    /// Clears tracked LTR tokens when the decoder state resets (connect, resume, full IDR).
    fn reset_ltr(&self) {}

    fn send_haptics(&self, haptic: Haptic);

    /// Sends the console's menu as a JSON text, when the link has a console.
    fn send_menu(&self, _menu: &str) {}

    /// Sends the stream's state for the console as a JSON text, when the link has a console.
    fn send_menu_status(&self, _status: &str) {}

    /// Hands a press of the app on the headset's own page to the headset, when one is connected.
    /// Returns whether a headset took the request.
    fn send_headset_request(&self, _request: &str) -> bool {
        false
    }

    /// Whether the Mac's window shows the Headset card and wants the headset's counters. The link
    /// tells the headset on changes and on each new connection while on.
    fn set_headset_counters(&self, _on: bool) {}

    /// Asks the headset to open its hand menu, when a headset is connected and its link has one.
    /// Returns whether a headset took the request.
    fn open_menu(&self) -> bool {
        false
    }

    /// Ends the running link when the connected headset has `key`. Returns whether a link ended.
    fn disconnect_key(&self, _key: &[u8; cranvr_proto::identity::KEY_LEN]) -> bool {
        false
    }

    /// The state of the app's recording of what the headset shows. The link sends it to the headset
    /// now and at each new connection.
    fn set_recording(&self, _state: cranvr_proto::message::Recording) {}

    /// The state of the app's headset screenshoter. The link sends it to the headset now and at
    /// each new connection.
    fn set_screenshot(&self, _state: cranvr_proto::message::Screenshot) {}

    /// Sends a non-ADB client capture or native media sync command to the connected headset.
    /// Returns whether a connected headset accepted the command.
    fn send_client_capture(&self, _command: cranvr_proto::message::ClientCaptureCommand) -> bool {
        false
    }

    /// Takes a direct Mac-side PNG screenshot (game eye, display, or display crop).
    fn mac_screenshot(&self, _out: std::path::PathBuf, _crop: Option<crate::mac_capture::CropTarget>) {}

    /// Starts a direct Mac-side HEVC MP4 video recording (game eye, display, or display crop).
    fn mac_record_start(&self, _out: std::path::PathBuf, _crop: Option<crate::mac_capture::CropTarget>) {}

    /// Stops an active direct Mac-side video recording.
    fn mac_record_stop(&self) {}

    /// Updates the game render scale (`0.3..=1.0`) and rewrites `runtime-control.txt` live.
    fn set_game_scale(&self, _scale: f32) {}

    /// Updates how Mac and headset sound routes live without restarting the host.
    fn set_audio_output(&self, _output: cranvr_common::audio::AudioOutput) {}

    /// What the game shows between its scenes (`game_screen.rs`), or `None` while it shows nothing.
    /// The link sends it to the headset now and at a new connection while a screen shows.
    fn set_game_screen(&self, _screen: Option<cranvr_proto::message::GameScreen>) {}

    /// The tracking features that a game uses now. The link asks the headset for these, within what
    /// the headset offers, and for nothing else. It asks again at each new connection.
    fn set_tracking_wish(&self, _wish: Features) {}

    /// The averages since the last call: the time of each stage from the pose to the display, and
    /// the link's own counters. `None` when no report came.
    fn take_stats(&self) -> Option<Value>;
}

/// The pose of each eye in the tracking space, from the head's pose and the eyes' poses in the
/// head's space (rotation as x, y, z, w; position as x, y, z and an unused fourth number).
pub fn eye_poses(head: &Pose, eye_q: [[f32; 4]; 2], eye_p: [[f32; 4]; 2]) -> [Pose; 2] {
    std::array::from_fn(|e| {
        let q = Quat::from_array(eye_q[e]);
        let p = Vec3::new(eye_p[e][0], eye_p[e][1], eye_p[e][2]);
        Pose { orientation: head.orientation * q, position: head.position + head.orientation * p }
    })
}

#[cfg(test)]
#[path = "tests/headset.rs"]
mod tests;
