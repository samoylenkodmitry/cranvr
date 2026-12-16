//! Reversible coordinate transform between the headset's room and the host's standing room.
//!
//! Poses on the wire (`Tracking`, `FrameMeta::eye_poses`, `Tracked`) always stay in the headset's
//! room, where `y = 0` is near the headset's startup origin and `ClientMsg::Floor(floor_y)` gives
//! the floor's Y coordinate in that room (typically negative, e.g. `-1.62` m).
//!
//! Host VR runtimes and games expect standing room coordinates with the floor at `y = 0`:
//! - **Headset -> Standing (raise)**: `y_standing = y_headset - floor_y`
//! - **Standing -> Headset (lower)**: `y_headset = y_standing + floor_y`
//!
//! Only absolute positional poses are translated: orientations, velocities, relative view offsets
//! (`Views::eye_pose`), and missing (`None`) poses are never shifted. When no finite floor height
//! has been reported by the headset, calibration stays [`FloorCalibration::Uncalibrated`] (zero
//! offset, never a guessed height).

use crate::message::Tracking;
use crate::tracking::Tracked;
use crate::wire::{Motion, Nanos, Pose};

/// Session floor calibration between headset-origin space and standing-floor (`y = 0`) space.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum FloorCalibration {
    /// No finite floor height has been reported for the active session yet.
    #[default]
    Uncalibrated,
    /// The headset reported its floor at `floor_y` meters in headset-origin space.
    Calibrated(f32),
}

impl FloorCalibration {
    /// Constructs a calibrated floor from a wire `Floor(y)` value, rejecting `NaN` and infinities.
    pub fn from_wire(floor_y: f32) -> Option<Self> {
        floor_y.is_finite().then_some(Self::Calibrated(floor_y))
    }

    /// Returns `true` once a finite floor height has been calibrated for the session.
    pub const fn is_calibrated(self) -> bool {
        matches!(self, Self::Calibrated(_))
    }

    /// Returns the calibrated floor Y in headset-origin space, or `None` when uncalibrated.
    pub const fn floor_y(self) -> Option<f32> {
        match self {
            Self::Uncalibrated => None,
            Self::Calibrated(y) => Some(y),
        }
    }

    const fn offset_y(self) -> f32 {
        match self {
            Self::Uncalibrated => 0.0,
            Self::Calibrated(y) => y,
        }
    }

    /// Raises one absolute pose from headset space into standing space (`y -= floor`).
    pub fn raise_pose(self, mut pose: Pose) -> Pose {
        pose.position[1] -= self.offset_y();
        pose
    }

    /// Lowers one absolute pose from standing space back into headset space (`y += floor`).
    pub fn lower_pose(self, mut pose: Pose) -> Pose {
        pose.position[1] += self.offset_y();
        pose
    }

    /// Raises one tracked device motion into standing space; velocities are invariant to translation.
    pub fn raise_motion(self, mut motion: Motion) -> Motion {
        motion.pose = self.raise_pose(motion.pose);
        motion
    }

    /// Raises all present absolute poses (head, left/right grip and aim) in a tracking sample.
    pub fn raise_tracking(self, mut tracking: Tracking) -> Tracking {
        tracking.head = self.raise_motion(tracking.head);
        tracking.left_grip = tracking.left_grip.map(|m| self.raise_motion(m));
        tracking.right_grip = tracking.right_grip.map(|m| self.raise_motion(m));
        tracking.left_aim = tracking.left_aim.map(|m| self.raise_motion(m));
        tracking.right_aim = tracking.right_aim.map(|m| self.raise_motion(m));
        tracking
    }

    /// Raises present absolute root poses inside an extended tracking payload (`Hands`/`Body`/`Eyes`).
    pub fn raise_tracked(self, tracked: &mut Tracked) {
        let floor = self.offset_y();
        match tracked {
            Tracked::Hands(hands) => {
                if let Some(left) = hands.left.as_mut() {
                    left.root.pose.position[1] -= floor;
                }
                if let Some(right) = hands.right.as_mut() {
                    right.root.pose.position[1] -= floor;
                }
            }
            Tracked::Body(body) => {
                body.root.pose.position[1] -= floor;
            }
            Tracked::Eyes(eyes) => {
                if let Some(gaze) = eyes.gaze.as_mut() {
                    gaze.position[1] -= floor;
                }
            }
            Tracked::Face(_) => {}
        }
    }

    /// Lowers absolute submitted eye poses from standing space back into headset space.
    ///
    /// Call only on absolute eye poses; never pass relative view offsets (`Views::eye_pose`) or
    /// placeholder identity poses for missing views.
    pub fn lower_eye_poses(self, eye_poses: [Pose; 2]) -> [Pose; 2] {
        [self.lower_pose(eye_poses[0]), self.lower_pose(eye_poses[1])]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SampleBinding {
    sample_time: Nanos,
    display_time: Nanos,
    calibration: FloorCalibration,
}

/// Session-scoped headset-to-standing transform with per-sample bindings for late-frame inversion.
///
/// Each incoming [`Tracking`] sample records the [`FloorCalibration`] active when it was raised.
/// When a rendered frame returns later (possibly after recentering or a floor height update), its
/// submitted absolute eye poses are lowered using the exact calibration bound to its tracking
/// sample timestamp.
pub struct RoomTracker<const N: usize = 64> {
    calibration: FloorCalibration,
    samples: [SampleBinding; N],
    next: usize,
}

impl<const N: usize> Default for RoomTracker<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> RoomTracker<N> {
    /// Creates a new uncalibrated session room tracker.
    pub const fn new() -> Self {
        Self {
            calibration: FloorCalibration::Uncalibrated,
            samples: [SampleBinding {
                sample_time: 0,
                display_time: 0,
                calibration: FloorCalibration::Uncalibrated,
            }; N],
            next: 0,
        }
    }

    /// Resets floor calibration to [`FloorCalibration::Uncalibrated`] and clears all sample
    /// bindings (must be called on disconnect or session replacement).
    pub fn reset(&mut self) {
        self.calibration = FloorCalibration::Uncalibrated;
        self.clear_samples();
    }

    /// Clears queued sample timing bindings while preserving the active session's calibration
    /// (for in-session stream parameter changes such as refresh rate or bitrate updates).
    pub fn clear_samples(&mut self) {
        self.samples = [SampleBinding {
            sample_time: 0,
            display_time: 0,
            calibration: FloorCalibration::Uncalibrated,
        }; N];
        self.next = 0;
    }

    /// Updates the session floor calibration from a wire `Floor(y)` message.
    ///
    /// Returns `true` if `floor_y` was finite and accepted; ignores `NaN`/infinite values without
    /// altering prior calibration.
    pub fn set_floor(&mut self, floor_y: f32) -> bool {
        let Some(cal) = FloorCalibration::from_wire(floor_y) else {
            return false;
        };
        self.calibration = cal;
        true
    }

    /// Returns the active session's [`FloorCalibration`].
    pub const fn calibration(&self) -> FloorCalibration {
        self.calibration
    }

    /// Records the calibration and display timestamp for `tracking` and returns the tracking
    /// sample raised into standing space.
    pub fn on_tracking(&mut self, tracking: &Tracking) -> Tracking {
        if N > 0 && tracking.sample_time != 0 {
            self.samples[self.next] = SampleBinding {
                sample_time: tracking.sample_time,
                display_time: tracking.display_time,
                calibration: self.calibration,
            };
            self.next = (self.next + 1) % N;
        }
        self.calibration.raise_tracking(*tracking)
    }

    /// Looks up the most recent `(display_time, calibration)` recorded for `sample_time`.
    pub fn lookup_sample(&self, sample_time: Nanos) -> Option<(Nanos, FloorCalibration)> {
        if N == 0 || sample_time == 0 {
            return None;
        }
        for step in 1..=N {
            let idx = (self.next + N - step) % N;
            let entry = self.samples[idx];
            if entry.sample_time == sample_time {
                return Some((entry.display_time, entry.calibration));
            }
        }
        None
    }

    /// Returns the display timestamp recorded for `sample_time`, or `0` if unmatched.
    pub fn target_display(&self, sample_time: Nanos) -> Nanos {
        self.lookup_sample(sample_time).map_or(0, |(d, _)| d)
    }

    /// Lowers a submitted frame's absolute eye poses back into headset space using the calibration
    /// bound to `sample_time`.
    ///
    /// When `eye_poses` is `None` (no views were submitted), returns `[Pose::IDENTITY; 2]` without
    /// applying any floor offset.
    pub fn lower_frame_eye_poses(
        &self,
        sample_time: Nanos,
        eye_poses: Option<[Pose; 2]>,
    ) -> [Pose; 2] {
        let Some(poses) = eye_poses else {
            return [Pose::IDENTITY, Pose::IDENTITY];
        };
        let cal = self
            .lookup_sample(sample_time)
            .map_or(self.calibration, |(_, cal)| cal);
        cal.lower_eye_poses(poses)
    }
}
