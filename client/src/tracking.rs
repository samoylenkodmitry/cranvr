//! The headset's per-frame data: tracking, input and the display clock.
//!
//! Cranpose's `SpatialFrameEffect` calls the app once for each headset frame with an `XrFrame`.
//! [`FrameReader::read`] turns that into what the host needs:
//! - the head pose and the controllers' grip and aim poses and buttons, sampled at the start of the
//!   frame;
//! - the time at which the compositor will show the frame, as a prediction;
//! - the eye views with their field of view, which the host renders with;
//! - the recenter event, when the user recentered the headset.
//!
//! The hands, body, face and eyes come from the same frames (`tracked.rs`). The reader copies only
//! the features that the host wished, into a buffer that the feed trades with the sender's.
//!
//! [`Feed`] carries each frame with its hands, body, face and eyes from the frame loop to the sender
//! thread. One lock holds the pair on the way in and on the way out, so the sender never pairs a
//! frame with the data of another frame. Each frame wakes the sender, so the host gets one tracking
//! sample for each headset frame and no placeholder between them. A newer frame replaces a frame that
//! the sender has not taken yet, together with its data: the host gets the newest poses. The sender
//! decides a hand's loss from the hands that it sent before, so a loss in a replaced frame goes out
//! with the newer frame. The feed counts the changes of each button from frame to frame, so a press
//! and its release in replaced frames reach the host as counts of the newer frame. The sender sends placeholder values only when no headset exists, as in a
//! flat window on a desktop. There they keep the host's frame loop running with a still head.
//!
//! All poses are in the app's room, the LOCAL space of OpenXR. Its origin lies where the head was
//! when the app started, so the head's height above that point is about 0 and not the height above
//! the floor. The poses go to the host as they are. Cranpose reports no floor height. The
//! controllers' poses go as they are too: the grip pose and the aim pose, each with its own
//! velocities and with no offset. The host hands both to a game, which picks the one that it needs.

use crate::tracked::{TrackedFrame, TrackedReader};
use cranpose_xr::{Controller, Hand as XrHand, InputSource, InteractionProfile, Pose as XrPose, Recenter as XrRecenter, RenderViewpoint, TrackedPose, XrFrame};
use cranvr_proto::{
    clock::now_ns,
    link::ClientLink,
    message::{buttons as bit, ClientDatagram, ClientMsg, Edges, Focus, HandInput, Input, InputHold, Recenter, Tracking, Views},
    motion::velocities,
    tracking::{Body, Eyes, Face, Features, Hand, Hands, Joint},
    wire::{Fov, Motion, Nanos, Pose},
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Condvar, Mutex,
    },
    time::{Duration, Instant},
};

/// What the headset reports for one frame. Times are on the client clock of
/// [`cranvr_proto::clock::now_ns`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeadsetFrame {
    /// When the poses were sampled. The host returns this time with the frame that it renders.
    pub sample_time: Nanos,
    /// When the compositor will show this frame, as the runtime predicts it
    pub display_time: Nanos,
    pub head: Motion,
    /// The grip poses: the places of the hands that hold the controllers
    pub left_grip: Option<Motion>,
    pub right_grip: Option<Motion>,
    /// The aim poses: where the controllers point
    pub left_aim: Option<Motion>,
    pub right_aim: Option<Motion>,
    pub input: Input,
    /// The hands that the app holds back from the game in this frame, left then right: a hand that
    /// points at a panel of the app presses the panel, not the game (see `hold.rs`)
    pub held: [bool; 2],
}

/// The display clock of the headset: when the frame that is in work reaches the display. It also
/// holds the time between two frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Display {
    pub time: Nanos,
    pub period: Nanos,
    /// The client's clock minus the runtime's clock, in ns. It turns a time of the runtime into
    /// the client's and back.
    pub offset: i64,
}

/// What one headset frame gives the sender.
#[derive(Clone, Debug, PartialEq)]
pub struct Read {
    pub display: Display,
    /// `None` while the runtime does not track the head
    pub frame: Option<HeadsetFrame>,
    /// `None` while the runtime does not track the head
    pub views: Option<Views>,
    pub recenter: Option<Recenter>,
    /// The height of the floor in the room, when the runtime gives its stage
    pub floor: Option<f32>,
    /// A tracked hand is what points at the panels on at least one side (see `hands.rs`)
    pub hand_pointer: bool,
}

/// Turns the frames of the headset into [`Read`]s. It keeps the head's last pose, from which it
/// estimates the head's velocities: Cranpose reports velocities for the controllers only.
#[derive(Default)]
pub struct FrameReader {
    last_head: Option<(Duration, XrPose)>,
    tracked: TrackedReader,
    /// The interaction profiles of the two hands in the newest frame, for the log
    profiles: Option<[Option<InteractionProfile>; 2]>,
}

/// Two head poses further apart in time than this give no velocity.
const MAX_VELOCITY_GAP: Duration = Duration::from_millis(50);
/// A trigger or a grip pulled further than this counts as a click.
const CLICK_AT: f32 = 0.5;

impl FrameReader {
    /// Reads `xr`. `now` is the client clock at the moment of the call. The runtime's times are on
    /// another clock, so only their differences from `xr.now` carry over.
    pub fn read(&mut self, xr: &XrFrame, now: Nanos) -> Read {
        let ahead = xr.predicted_display_time.saturating_sub(xr.now).as_nanos() as u64;
        let display = Display {
            time: now + ahead,
            period: xr.period.as_nanos() as u64,
            offset: now as i64 - xr.now.as_nanos() as i64,
        };
        let recenter = xr.recenter.as_ref().map(|r| recenter(r, xr, now));
        if recenter.is_some() {
            // The poses before and after the change lie in different spaces
            self.last_head = None;
        }
        self.note_profiles(xr);
        // A hand that the cameras track is no controller (see `held`)
        let (left, right) = (held(&xr.left_controller), held(&xr.right_controller));
        let frame = xr.device_pose.map(|pose| HeadsetFrame {
            sample_time: now,
            display_time: display.time,
            head: self.head(pose, xr.predicted_display_time, (xr.device_linear_velocity, xr.device_angular_velocity)),
            left_grip: left.and_then(|c| c.grip.as_ref()).map(motion),
            right_grip: right.and_then(|c| c.grip.as_ref()).map(motion),
            left_aim: left.and_then(|c| c.aim.as_ref()).map(motion),
            right_aim: right.and_then(|c| c.aim.as_ref()).map(motion),
            input: Input { sample_time: now, hands: [left.map_or_else(HandInput::default, hand_input), right.map_or_else(HandInput::default, hand_input)] },
            held: [false; 2],
        });
        if frame.is_none() {
            self.last_head = None;
        }
        let hand_pointer = [XrHand::Left, XrHand::Right].into_iter().any(|hand| xr.pointer(hand) == Some(InputSource::Hands));
        Read { display, frame, views: views(xr), recenter, floor: xr.floor_height().filter(|height| height.is_finite()), hand_pointer }
    }

    /// Reads the frame's hands, body, face and eyes: the features that the host wished. `read` is the
    /// result of `read` for the same frame. The buffer goes to `Feed::push` with it. `None` when the
    /// host wished nothing or the head is not tracked. The feed also learns the features that the
    /// headset offers.
    pub fn read_tracked(&mut self, xr: &XrFrame, read: &Read, feed: &Feed) -> Option<&mut Box<TrackedFrame>> {
        feed.set_offer(self.tracked.offer(xr));
        let frame = read.frame?;
        let wish = feed.wish();
        if wish.is_empty() {
            return None;
        }
        Some(self.tracked.read(xr, frame.sample_time, frame.display_time, wish))
    }

    /// Logs the interaction profile of each hand when it changes. A Quest reports the hand
    /// interaction profile for a hand that the cameras track, and the profile of the controller
    /// for a hand that holds one.
    fn note_profiles(&mut self, xr: &XrFrame) {
        let profiles = [xr.left_controller.profile, xr.right_controller.profile];
        if self.profiles != Some(profiles) {
            self.profiles = Some(profiles);
            log::info!(
                "the runtime reports the left hand as {:?} and the right hand as {:?}; {}",
                profiles[0],
                profiles[1],
                if profiles.iter().any(|p| matches!(p, Some(InteractionProfile::ExtHand | InteractionProfile::MicrosoftHand))) {
                    "a hand that the cameras track is sent to the host as a hand, never as a controller"
                } else {
                    "a controller is sent to the host as a controller"
                }
            );
        }
    }

    /// The head's motion. The runtime's own velocities count. A runtime that gives none leaves the
    /// estimate from the last two poses.
    fn head(&mut self, pose: XrPose, time: Duration, runtime: (Option<[f32; 3]>, Option<[f32; 3]>)) -> Motion {
        let (estimated_linear, estimated_angular) = match self.last_head.replace((time, pose)) {
            Some((before, last)) if time > before && time - before <= MAX_VELOCITY_GAP => {
                velocities(&proto_pose(&last), &proto_pose(&pose), (time - before).as_secs_f32())
            }
            _ => ([0.0; 3], [0.0; 3]),
        };
        let finite = |v: [f32; 3]| v.iter().all(|c| c.is_finite());
        Motion {
            pose: proto_pose(&pose),
            linear_velocity: runtime.0.filter(|v| finite(*v)).unwrap_or(estimated_linear),
            angular_velocity: runtime.1.filter(|v| finite(*v)).unwrap_or(estimated_angular),
        }
    }
}

/// The controller of a hand, or `None` while a hand that the cameras track stands in its place. The
/// runtime reports such a hand through the hand interaction profile, with an aim pose and a pinch
/// as the trigger, and a Quest keeps that aim pose valid when no hand is in view. The host must not
/// take it for a controller. It decides by itself when a hand makes a controller, from the hand's
/// joints (`host/src/tracking.rs`): it asks for hands only while a controller is missing. A hand
/// that counted as a controller would hide the missing one from the host. The game would then
/// get a pose and a trigger when no hand is in view. The user's hands reach a game with hand code
/// through the hand tracking that the game asked for (`tracked.rs`).
pub(crate) fn held(controller: &Controller) -> Option<&Controller> {
    (!matches!(controller.profile, Some(InteractionProfile::ExtHand | InteractionProfile::MicrosoftHand))).then_some(controller)
}

fn proto_pose(pose: &XrPose) -> Pose {
    Pose { orientation: pose.orientation, position: pose.position }
}

fn motion(tracked: &TrackedPose) -> Motion {
    Motion {
        pose: proto_pose(&tracked.pose),
        linear_velocity: tracked.linear_velocity.unwrap_or_default(),
        angular_velocity: tracked.angular_velocity.unwrap_or_default(),
    }
}

fn hand_input(c: &Controller) -> HandInput {
    let set = |pairs: &[(bool, u32)]| pairs.iter().filter(|(on, _)| *on).fold(0, |bits, (_, bit)| bits | bit);
    HandInput {
        buttons: set(&[
            (c.primary.pressed, bit::PRIMARY),
            (c.secondary.pressed, bit::SECONDARY),
            (c.menu, bit::MENU),
            (c.thumbstick.pressed, bit::STICK_CLICK),
            (c.trigger.value > CLICK_AT, bit::TRIGGER_CLICK),
            (c.squeeze.value > CLICK_AT, bit::GRIP_CLICK),
        ]),
        touches: set(&[
            (c.primary.touched, bit::PRIMARY),
            (c.secondary.touched, bit::SECONDARY),
            (c.thumbstick.touched, bit::STICK_CLICK),
            (c.trigger.touched, bit::TRIGGER_CLICK),
            (c.thumbrest_touched, bit::THUMB_REST),
        ]),
        trigger: c.trigger.value,
        grip: c.squeeze.value,
        stick: [c.thumbstick.x, c.thumbstick.y],
        // The feed counts them from frame to frame
        edges: Edges::default(),
    }
}

fn views(xr: &XrFrame) -> Option<Views> {
    let (left, right) = (xr.left_eye?, xr.right_eye?);
    let fov = |eye: &RenderViewpoint| {
        let f = eye.field_of_view;
        Fov { left: f.angle_left, right: f.angle_right, up: f.angle_up, down: f.angle_down }
    };
    Some(Views { fov: [fov(&left), fov(&right)], eye_pose: [proto_pose(&left.local_pose), proto_pose(&right.local_pose)] })
}

fn recenter(change: &XrRecenter, xr: &XrFrame, now: Nanos) -> Recenter {
    // The change may lie before or after the frame's own clock reading
    let offset = change.change_time.as_nanos() as i128 - xr.now.as_nanos() as i128;
    Recenter {
        change_time: (now as i128 + offset).max(1) as Nanos,
        origin: change.pose_in_previous_space.as_ref().map(proto_pose),
    }
}

/// A frame of the headset in the feed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FedFrame {
    pub frame: HeadsetFrame,
    /// The frame brought its hands, body, face and eyes. The sender's buffer holds them once
    /// `Feed::wait` gives the frame.
    pub tracked: bool,
}

/// What the sender takes from the feed.
#[derive(Default)]
pub struct Wake {
    pub frame: Option<FedFrame>,
    pub recenters: Vec<Recenter>,
    /// The newest views of the headset
    pub views: Option<Views>,
    /// The floor's height in the room, once the headset gave it
    pub floor: Option<f32>,
}

/// How late the sender took the headset's frames, since the app started. A frame that the sender has
/// not taken when the next one comes is replaced by it, so the host never gets that frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Replaced {
    /// The frames that came from the headset
    pub frames: u64,
    /// The frames that a newer frame replaced before the sender took them
    pub replaced: u64,
    /// The most frames that newer frames replaced in a row: the sender took a frame this many
    /// frames late
    pub longest_run: u32,
}

/// A sender takes the frames of the feed while this lives (see [`Feed::sending`]).
pub struct Sending<'a>(&'a Feed);

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        self.0.inner.lock().unwrap().sending = false;
    }
}

/// The newest frame from the headset, the display clock and the views that follow from it.
#[derive(Default)]
pub struct Feed {
    inner: Mutex<FeedInner>,
    wake: Condvar,
    /// The tracking features that the host wishes, as bits of `Features`. The link's reader sets it.
    wish: AtomicU8,
    /// The tracking features that the headset offers now, from its newest frame
    offer: AtomicU8,
}

#[derive(Default)]
struct FeedInner {
    /// The newest frame, until the sender takes it
    pending: Option<FedFrame>,
    recenters: Vec<Recenter>,
    views: Option<Views>,
    display: Option<Display>,
    /// The views that the host renders with, from the Hello or the last change
    host_views: Option<Views>,
    /// The last time a tracked frame came from the headset
    last_push: Option<Instant>,
    /// The frames and the longest gap between two frames since the last call of `frame_rate`
    rate: RateCount,
    replaced: Replaced,
    /// The frames that newer frames replaced since the sender last took one
    run: u32,
    /// A sender takes the frames (see `Feed::sending`)
    sending: bool,
    /// The pending frame came while a sender took the frames
    pending_counts: bool,
    /// The head of the newest tracked frame
    head: Option<Motion>,
    /// The input of the newest tracked frame, with the counts of its edges
    input: Input,
    /// The floor's height in the room, from the newest frame that had it
    floor: Option<f32>,
    /// The hands, body, face and eyes of the newest frame that brought them. The sender trades its
    /// buffer for this one when it takes that frame.
    tracked: Option<Box<TrackedFrame>>,
    /// Set by `Feed::wake`, so the sender's wait ends at once and looks at the app's focus
    poked: bool,
    /// The last frame in which a tracked hand pointed at the panels
    hand_pointer_at: Option<Instant>,
}

#[derive(Default)]
struct RateCount {
    frames: u32,
    longest_gap: Duration,
    since: Option<Instant>,
}

/// A frame that came from the headset counts as live for this long.
const LIVE_FOR: Duration = Duration::from_secs(1);
/// A hand that pointed at the panels counts as pointing for this long after its last frame.
const HAND_HOLD: Duration = Duration::from_millis(1500);

impl Feed {
    /// Hands one frame of the headset to the sender, with the frame's hands, body, face and eyes in
    /// `tracked` (see `FrameReader::read_tracked`). The buffer comes back in trade. The call allocates
    /// only the first time. A frame that the sender has not taken yet is replaced with its data. A
    /// recenter is never replaced.
    pub fn push(&self, read: Read, tracked: Option<&mut Box<TrackedFrame>>) {
        let mut inner = self.inner.lock().unwrap();
        inner.display = Some(read.display);
        if let Some(views) = read.views {
            inner.views = Some(views);
        }
        inner.recenters.extend(read.recenter);
        if read.floor.is_some() {
            inner.floor = read.floor;
        }
        if read.hand_pointer {
            inner.hand_pointer_at = Some(Instant::now());
        }
        if let Some(mut frame) = read.frame {
            count_edges(&mut frame, &inner.input);
            inner.input = frame.input;
            let tracked = tracked
                .map(|data| match &mut inner.tracked {
                    Some(slot) => std::mem::swap(slot, data),
                    none => *none = Some(std::mem::replace(data, Box::new(TrackedFrame::new()))),
                })
                .is_some();
            let replaced = inner.pending.replace(FedFrame { frame, tracked }).is_some() && inner.pending_counts;
            inner.pending_counts = inner.sending;
            if inner.sending {
                inner.replaced.frames += 1;
                if replaced {
                    inner.run += 1;
                    inner.replaced.replaced += 1;
                    inner.replaced.longest_run = inner.replaced.longest_run.max(inner.run);
                }
            }
            inner.head = Some(frame.head);
            let now = Instant::now();
            if let Some(last) = inner.last_push {
                inner.rate.longest_gap = inner.rate.longest_gap.max(now - last);
            }
            inner.rate.frames += 1;
            inner.rate.since.get_or_insert(now);
            inner.last_push = Some(now);
        }
        drop(inner);
        self.wake.notify_all();
    }

    /// The tracking features that the host wishes now.
    pub fn wish(&self) -> Features {
        Features(self.wish.load(Ordering::Relaxed)).known()
    }

    /// The host's wish changed. The link's reader calls it, and a new session starts with none.
    pub fn set_wish(&self, wish: Features) {
        self.wish.store(wish.known().0, Ordering::Relaxed);
    }

    /// The tracking features that the headset offers, from its newest frame.
    pub fn offer(&self) -> Features {
        Features(self.offer.load(Ordering::Relaxed))
    }

    pub fn set_offer(&self, offer: Features) {
        self.offer.store(offer.0, Ordering::Relaxed);
    }

    /// Wakes the sender, so it looks at the app's focus now and not at its next turn.
    pub fn wake(&self) {
        self.inner.lock().unwrap().poked = true;
        self.wake.notify_all();
    }

    /// Whether a tracked hand pointed at the panels lately. A hand that the cameras lose for a
    /// moment keeps the answer for `HAND_HOLD`, so the panels do not flicker.
    pub fn hand_points(&self) -> bool {
        self.inner.lock().unwrap().hand_pointer_at.is_some_and(|at| at.elapsed() < HAND_HOLD)
    }

    /// Waits up to `timeout` for a frame or a recenter. A frame that brought its hands, body, face and
    /// eyes puts them into `tracked`. The buffer that `tracked` held goes to the feed in trade.
    pub fn wait(&self, timeout: Duration, tracked: &mut Box<TrackedFrame>) -> Wake {
        let guard = self.inner.lock().unwrap();
        let (mut inner, _) =
            self.wake.wait_timeout_while(guard, timeout, |i| i.pending.is_none() && i.recenters.is_empty() && !i.poked).unwrap();
        inner.poked = false;
        let frame = inner.pending.take();
        if frame.is_some() {
            inner.run = 0;
        }
        if let (Some(FedFrame { tracked: true, .. }), Some(slot)) = (frame, &mut inner.tracked) {
            std::mem::swap(slot, tracked);
        }
        Wake { frame, recenters: std::mem::take(&mut inner.recenters), views: inner.views, floor: inner.floor }
    }

    /// Waits up to `timeout` for the first views of the headset. The headset reports them once it
    /// tracks the head, which is a moment after the app starts.
    pub fn wait_views(&self, timeout: Duration) -> Option<Views> {
        let guard = self.inner.lock().unwrap();
        let (inner, _) = self.wake.wait_timeout_while(guard, timeout, |i| i.views.is_none()).unwrap();
        inner.views
    }

    /// The display clock of the frame that the headset has in work, when a frame came
    pub fn display(&self) -> Option<Display> {
        self.inner.lock().unwrap().display
    }

    /// A time on the client's clock as a time of the headset runtime, the clock of `XrFrame`.
    /// `None` before the first frame.
    pub fn to_runtime_time(&self, client_time: Nanos) -> Option<Duration> {
        let offset = self.display()?.offset;
        Some(Duration::from_nanos(u64::try_from(client_time as i128 - offset as i128).ok()?))
    }

    /// Notes the views that the host renders with. The frames that come back carry the render
    /// poses of these views.
    pub fn set_host_views(&self, views: Views) {
        self.inner.lock().unwrap().host_views = Some(views);
    }

    pub fn host_views(&self) -> Option<Views> {
        self.inner.lock().unwrap().host_views
    }

    /// The headset's frames a second and the longest gap between two of them since the last call.
    /// `None` when no frame came.
    pub fn frame_rate(&self) -> Option<(f32, Duration)> {
        let mut inner = self.inner.lock().unwrap();
        let rate = std::mem::take(&mut inner.rate);
        let seconds = rate.since?.elapsed().as_secs_f32();
        (seconds > 0.0).then_some((rate.frames as f32 / seconds, rate.longest_gap))
    }

    /// How late the sender took the frames, since the app started
    pub fn replaced(&self) -> Replaced {
        self.inner.lock().unwrap().replaced
    }

    /// Marks the time in which a sender takes the frames, until the guard drops. The frames that
    /// come while no sender runs, as before a link, replace each other with no sender to be late:
    /// the counts of `replaced` leave them out.
    pub fn sending(&self) -> Sending<'_> {
        let mut inner = self.inner.lock().unwrap();
        inner.sending = true;
        inner.run = 0;
        Sending(self)
    }

    /// The head of the newest tracked frame
    pub fn head(&self) -> Option<Motion> {
        self.inner.lock().unwrap().head
    }

    /// Whether a tracked frame came from the headset lately.
    pub fn is_live(&self) -> bool {
        self.inner.lock().unwrap().last_push.is_some_and(|at| at.elapsed() < LIVE_FOR)
    }

    /// The first display time at or after `t` on the grid of the headset's display, for a stream
    /// that runs at `period` nanoseconds a frame. The grid starts at the newest display time of
    /// the headset, or at the first call when no frame came.
    pub fn display_time_after(&self, t: Nanos, period: Nanos) -> Nanos {
        let period = period.max(1);
        let origin = self.inner.lock().unwrap().display.map_or_else(now_ns, |d| d.time);
        if t <= origin {
            origin
        } else {
            origin + (t - origin).div_ceil(period) * period
        }
    }
}

/// Counts the changes of each button and touch since the frame before, whose input is `before`. A
/// newer frame may replace this one before the sender takes it, so the counts tell the host of a
/// press and its release that it never saw (see `cranvr_proto::message::Edges`). A hand that the
/// app holds back counts none: its presses belong to a panel of the app, and the host must not play
/// them to the game.
fn count_edges(frame: &mut HeadsetFrame, before: &Input) {
    for ((hand, before), held) in frame.input.hands.iter_mut().zip(&before.hands).zip(frame.held) {
        if held {
            hand.edges = before.edges;
        } else {
            hand.count_edges(before);
        }
    }
}

/// The eye views of the Quest 3, roughly. A flat window has no headset to ask. The Hello of a
/// headset that reports no views in time uses them too.
pub fn placeholder_views() -> Views {
    const EYE_X: f32 = 0.032;
    let fov = Fov { left: -0.9, right: 0.9, up: 0.9, down: -0.9 };
    let eye = |x: f32| Pose { position: [x, 0.0, 0.0], ..Pose::IDENTITY };
    Views { fov: [fov, fov], eye_pose: [eye(-EYE_X), eye(EYE_X)] }
}

/// Whether two sets of views differ by more than the runtime's rounding. The host hears of a
/// change of the distance between the eyes or of the field of view.
fn views_differ(a: &Views, b: &Views) -> bool {
    const FOV_EPSILON: f32 = 1e-3;
    const EYE_EPSILON: f32 = 5e-4;
    let fov = |a: &Fov, b: &Fov| {
        [(a.left, b.left), (a.right, b.right), (a.up, b.up), (a.down, b.down)].iter().any(|(x, y)| (x - y).abs() > FOV_EPSILON)
    };
    let eye = |a: &Pose, b: &Pose| {
        (0..3).any(|i| (a.position[i] - b.position[i]).abs() > EYE_EPSILON)
            || (0..4).any(|i| (a.orientation[i] - b.orientation[i]).abs() > FOV_EPSILON)
    };
    (0..2).any(|i| fov(&a.fov[i], &b.fov[i]) || eye(&a.eye_pose[i], &b.eye_pose[i]))
}

/// A frame of a still head with both controllers held in front of it, for a window that has no
/// headset. The head stands at the height of a person.
fn placeholder_frame(at: Nanos, display_time: Nanos) -> HeadsetFrame {
    let hand = |x: f32| Motion { pose: Pose { position: [x, 1.2, -0.4], ..Pose::IDENTITY }, ..Motion::default() };
    HeadsetFrame {
        sample_time: at,
        display_time,
        head: Motion { pose: Pose { position: [0.0, 1.6, 0.0], ..Pose::IDENTITY }, ..Motion::default() },
        left_grip: Some(hand(-0.2)),
        right_grip: Some(hand(0.2)),
        // A window without a headset has no pointing ray. The host then gives a game the grip pose for
        // both, and its own scene tilts the ray down from the grip pose. A level aim pose would make
        // the host's scene point the Mac's cursor at the screen straight ahead.
        left_aim: None,
        right_aim: None,
        input: Input::default(),
        held: [false; 2],
    }
}

/// The datagrams of hands, body and face, kept from one frame to the next. A sample refills them, so
/// their joint blocks keep their capacity and a frame allocates nothing.
#[derive(Default)]
struct Outgoing {
    hands: Hands,
    /// The hands' joint blocks while a hand is not tracked
    spare: [Hand; 2],
    /// A tracked hand went out, so the host must hear when the last one is gone
    hands_sent: bool,
    body: Body,
    face: Face,
}

/// Sends a datagram that `value` fills and takes the value back, with its allocations. `false` when
/// the link failed.
fn send_value<T: Default>(link: &ClientLink, value: &mut T, wrap: fn(T) -> ClientDatagram, unwrap: fn(ClientDatagram) -> Option<T>) -> bool {
    let datagram = wrap(std::mem::take(value));
    let sent = link.duplex.send_datagram(&datagram).is_ok();
    if let Some(taken) = unwrap(datagram) {
        *value = taken;
    }
    sent
}

/// Sends one datagram for each wished feature that the frame has. A hand that the cameras lost goes
/// once, as an absent hand, and then nothing. A body, a face or a gaze that is not there sends
/// nothing: the game's runtime takes data that stops for an inactive tracker. `false` when the link
/// failed.
fn send_tracked(link: &ClientLink, frame: &TrackedFrame, wish: Features, out: &mut Outgoing) -> bool {
    let mut ok = true;
    if wish.contains(Features::HANDS) {
        let any = frame.hands.iter().any(|hand| hand.tracked);
        if any || out.hands_sent {
            out.hands_sent = any;
            out.hands.sample_time = frame.sample_time;
            out.hands.display_time = frame.display_time;
            let load = |slot: &mut Option<Hand>, spare: &mut Hand, sample: &crate::tracked::HandSample| {
                *slot = sample.tracked.then(|| {
                    let mut hand = std::mem::take(spare);
                    hand.set(sample.root, &sample.joints);
                    hand
                });
            };
            let [spare_left, spare_right] = &mut out.spare;
            load(&mut out.hands.left, spare_left, &frame.hands[0]);
            load(&mut out.hands.right, spare_right, &frame.hands[1]);
            ok &= send_value(link, &mut out.hands, ClientDatagram::Hands, |d| match d {
                ClientDatagram::Hands(hands) => Some(hands),
                _ => None,
            });
            let [spare_left, spare_right] = &mut out.spare;
            for (slot, spare) in [(&mut out.hands.left, spare_left), (&mut out.hands.right, spare_right)] {
                if let Some(hand) = slot.take() {
                    *spare = hand;
                }
            }
        }
    }
    let body = &frame.body;
    if (wish.contains(Features::BODY) || wish.contains(Features::FULL_BODY)) && body.active {
        let joints: &[Joint] = &body.joints[..body.set.joints()];
        if out.body.set(frame.sample_time, frame.display_time, body.set, body.confidence, body.root, joints).is_ok() {
            ok &= send_value(link, &mut out.body, ClientDatagram::Body, |d| match d {
                ClientDatagram::Body(body) => Some(body),
                _ => None,
            });
        }
    }
    if wish.contains(Features::FACE) && frame.face.valid {
        out.face.set(frame.sample_time, frame.display_time, frame.face.flags, frame.face.confidence, &frame.face.weights);
        ok &= send_value(link, &mut out.face, ClientDatagram::Face, |d| match d {
            ClientDatagram::Face(face) => Some(face),
            _ => None,
        });
    }
    if let (true, Some(gaze)) = (wish.contains(Features::EYES), frame.gaze) {
        let eyes = Eyes { sample_time: frame.sample_time, display_time: frame.display_time, gaze: Some(gaze) };
        ok &= link.duplex.send_datagram(&ClientDatagram::Eyes(eyes)).is_ok();
    }
    ok
}

/// The names of a set of features for the log.
fn describe(features: Features) -> String {
    if features.is_empty() {
        "no tracking".to_string()
    } else {
        features.names().join(", ")
    }
}

/// The floor's height changes by more than this before the client tells the host again, in meters
const FLOOR_EPSILON: f32 = 0.01;
/// How often the sender looks at the stop flag while it waits for a frame
const STOP_CHECK: Duration = Duration::from_millis(20);

/// Sends the device's tracking to the host until `stop` is set. On a device that tracks (a headset
/// or a phone) each frame of the feed goes out as it comes. Without one the sender makes placeholder
/// frames once per refresh. `hello_views` are the views that the host got in the Hello.
///
/// A device that tracks follows Meta's focus rules (see `focus.rs`). While the app has no input
/// focus the sender tells the host so, and sends no tracking and no input. The connection and its
/// pings go on. The host pauses the stream, lets go of the buttons and shows the game no controller. A
/// window sends placeholder frames at all times. `focus_now` tells the app's focus: the lifecycle
/// of the app in the real sender (`focus::current`).
pub fn send_loop(link: &ClientLink, feed: &Feed, tracked: bool, refresh_hz: f32, hello_views: Views, focus_now: &dyn Fn() -> Focus, stop: &AtomicBool) {
    let period = Duration::from_secs_f64(1.0 / f64::from(refresh_hz.max(1.0)));
    let mut deadline = Instant::now();
    let mut sent_views = hello_views;
    let mut sent_floor: Option<f32> = None;
    // The features that the host heard that the headset offers
    let mut sent_offer: Option<Features> = None;
    let mut outgoing = Outgoing::default();
    let mut buffer = Box::new(TrackedFrame::new());
    // A host takes a client that never says anything as focused
    let mut sent_focus = Focus::Focused;
    let _sending = feed.sending();
    while !stop.load(Ordering::Relaxed) {
        let wake = feed.wait(if tracked { STOP_CHECK } else { period.min(STOP_CHECK) }, &mut buffer);
        let focus = if tracked { focus_now() } else { Focus::Focused };
        if focus != sent_focus {
            if focus.is_focused() {
                log::info!("the app is focused again: tracking and input go on and the host resumes the stream");
            } else {
                log::info!(
                    "the app lost the focus ({}): tracking and input stop, the host pauses the stream and the link stays up",
                    crate::focus::describe(focus)
                );
            }
            if link.duplex.send_control(&ClientMsg::Focus(focus)).is_err() {
                link.duplex.close();
                return;
            }
            sent_focus = focus;
        }
        for recenter in wake.recenters {
            log::info!("the headset recentered; the new origin takes effect at {} ns", recenter.change_time);
            link.duplex.send_control(&ClientMsg::Recenter(recenter)).ok();
        }
        if let Some(views) = wake.views.filter(|views| views_differ(views, &sent_views)) {
            log::info!("the headset's views changed: {views:?}");
            sent_views = views;
            feed.set_host_views(views);
            link.duplex.send_control(&ClientMsg::Views(views)).ok();
        }
        // The floor goes to the host when it is first known and when it moves by a centimeter
        if let Some(floor) = wake.floor.filter(|floor| sent_floor.is_none_or(|sent| (sent - floor).abs() > FLOOR_EPSILON)) {
            log::info!("the headset's floor lies {floor:.2} m from the room's origin");
            sent_floor = Some(floor);
            link.duplex.send_control(&ClientMsg::Floor(floor)).ok();
        }
        // No tracking and no input without the focus. The frame that the wait took is not sent.
        if !focus.is_focused() {
            continue;
        }
        let from_headset = wake.frame.is_some();
        let (frame, with_tracked) = match wake.frame {
            Some(fed) => (fed.frame, fed.tracked),
            None if !tracked && Instant::now() >= deadline => {
                // The wait may end early, so the loop reads the clock. A thread that fell far
                // behind starts again from now and sends no burst of samples.
                deadline += period;
                if deadline + period * 4 < Instant::now() {
                    deadline = Instant::now();
                }
                let now = now_ns();
                (placeholder_frame(now, feed.display_time_after(now, period.as_nanos() as u64)), false)
            }
            None => continue,
        };
        // The offer follows the permissions that the user gives, so it goes with a frame of the headset
        // when it changes. A window without a headset offers nothing.
        if from_headset {
            let offer = feed.offer();
            if sent_offer != Some(offer) {
                log::info!("the headset offers {}", describe(offer));
                if !(sent_offer.is_none() && offer.is_empty()) {
                    link.duplex.send_control(&ClientMsg::TrackingOffer(offer)).ok();
                }
                sent_offer = Some(offer);
            }
        }
        let tracking = Tracking {
            sample_time: frame.sample_time,
            display_time: frame.display_time,
            head: frame.head,
            left_grip: frame.left_grip,
            right_grip: frame.right_grip,
            left_aim: frame.left_aim,
            right_aim: frame.right_aim,
        };
        if link.duplex.send_datagram(&ClientDatagram::Tracking(tracking)).is_err() {
            return;
        }
        // The input goes out with every sample. A datagram may get lost. The host takes the changes
        // from the values and from the counts of the edges, so a lost datagram loses no press.
        // The hands that the app holds back from the game go in the same datagram, so no press of such a
        // hand reaches the game before the hold does
        link.duplex.send_datagram(&ClientDatagram::InputHold(InputHold { input: frame.input, held: frame.held })).ok();
        // The hands, the body, the face and the eyes that the host wished, of the same sample
        if with_tracked && !send_tracked(link, &buffer, feed.wish(), &mut outgoing) {
            return;
        }
    }
}

#[cfg(test)]
#[path = "tests/tracking.rs"]
mod tests;
