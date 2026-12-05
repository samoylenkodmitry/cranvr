//! Late pose prediction for Windows VR games.
//!
//! A game paces its own frames rather than following `DisplayLock`. The headset's tracking sample
//! carries poses valid at the headset's local `display_time`, while the game's rendered frame
//! reaches the headset display later (game render, Metal compose, encode, network, decode and
//! compositor lead).
//!
//! [`GameHorizon`] measures that exact gap directly on the headset's clock from `FrameTiming`
//! reports (`shown_display_time - sample_display_time`), so clock-sync error cancels out.
//!
//! [`GamePredictor`] predicts the head and each controller separately:
//! - the head uses constant-velocity extrapolation up to [`HEAD_MAX_HORIZON_S`], because the
//!   headset reprojects residual rotation from `FrameMeta.eye_poses`;
//! - each controller uses braking-damped prediction up to [`CONTROLLER_MAX_HORIZON_S`] so smooth
//!   swings track without lag while sharp stops or reversals (such as Beat Saber cuts) do not
//!   overshoot, and its aim pose moves rigidly with its grip pose.

use crate::pose::{DeviceMotion, Pose, Quat, Vec3};
use cranvr_proto::wire::Nanos;
use std::collections::VecDeque;

/// Maximum head prediction ahead of a sample's display time, in seconds.
pub const HEAD_MAX_HORIZON_S: f32 = 0.060;
/// Maximum controller prediction ahead of a sample's display time, in seconds.
pub const CONTROLLER_MAX_HORIZON_S: f32 = 0.055;
/// Measured game frames kept for the median horizon.
const HORIZON_WINDOW: usize = 32;
/// Pending game frames waiting for their `FrameTiming` report.
const IN_FLIGHT_CAP: usize = 32;
/// Ignore sample-to-sample intervals outside this range when estimating deceleration.
const MIN_SAMPLE_GAP_S: f32 = 0.002;
const MAX_SAMPLE_GAP_S: f32 = 0.050;
/// Speeds below these thresholds are treated as near-rest, skipping braking estimation.
const MIN_LINEAR_SPEED: f32 = 0.05;
const MIN_ANGULAR_SPEED: f32 = 0.25;
/// Ignore implausible single-frame horizons (such as after a pause or wake).
const MAX_MEASURED_HORIZON_NS: Nanos = 150_000_000;

/// Measures the actual time between a sample's `display_time` and when the game frame rendered
/// from that sample appeared on the headset display, on the headset's own clock.
#[derive(Default)]
pub struct GameHorizon {
    in_flight: VecDeque<(Nanos, Nanos)>,
    samples_ns: VecDeque<Nanos>,
}

impl GameHorizon {
    /// Notes an unplanned (game) frame sent for `sample_id`, whose raw poses were valid at
    /// `sample_display_time` on the headset's clock.
    pub fn note_sent(&mut self, sample_id: Nanos, sample_display_time: Nanos) {
        if sample_id == 0 || sample_display_time == 0 {
            return;
        }
        if self.in_flight.len() >= IN_FLIGHT_CAP {
            self.in_flight.pop_front();
        }
        self.in_flight.push_back((sample_id, sample_display_time));
    }

    /// Notes that the headset displayed the frame tagged with `sample_id` at `shown_display_time`.
    pub fn on_shown(&mut self, sample_id: Nanos, shown_display_time: Nanos) {
        let Some(pos) = self.in_flight.iter().position(|(id, _)| *id == sample_id) else {
            return;
        };
        let (_, sample_display_time) = self.in_flight[pos];
        self.in_flight.drain(..=pos);
        if shown_display_time < sample_display_time {
            return;
        }
        let horizon = shown_display_time - sample_display_time;
        if horizon > MAX_MEASURED_HORIZON_NS {
            return;
        }
        if self.samples_ns.len() >= HORIZON_WINDOW {
            self.samples_ns.pop_front();
        }
        self.samples_ns.push_back(horizon);
    }

    /// Clears pending and measured horizons (for example when a game disconnects).
    pub fn clear(&mut self) {
        self.in_flight.clear();
        self.samples_ns.clear();
    }

    /// Clears learned horizon samples while keeping in-flight frame mappings intact (for example
    /// on a refresh-cadence switch so the first report at the new cadence is measured immediately).
    pub fn reset_samples(&mut self) {
        self.samples_ns.clear();
    }

    /// The median measured game horizon in seconds, or `None` before any game frame reports back.
    pub fn median_seconds(&self) -> Option<f32> {
        if self.samples_ns.is_empty() {
            return None;
        }
        let mut buf = [0u64; HORIZON_WINDOW];
        let n = self.samples_ns.len().min(HORIZON_WINDOW);
        for (dst, &src) in buf[..n].iter_mut().zip(self.samples_ns.iter()) {
            *dst = src;
        }
        buf[..n].sort_unstable();
        Some((buf[n / 2] as f64 / 1e9) as f32)
    }
}

#[derive(Clone, Copy)]
struct HandHistory {
    display_time: Nanos,
    linear_velocity: Vec3,
    angular_velocity: Vec3,
}

/// Predicts head and controller poses for a running game.
#[derive(Default)]
pub struct GamePredictor {
    hands: [Option<HandHistory>; 2],
}

impl GamePredictor {
    /// Clears controller velocity history (for example on pause, disconnect or game switch).
    pub fn reset(&mut self) {
        self.hands = [None, None];
    }

    /// Clears one hand's velocity history when that controller is untracked.
    pub fn reset_hand(&mut self, hand: usize) {
        if let Some(slot) = self.hands.get_mut(hand) {
            *slot = None;
        }
    }

    /// Predicts the head pose forward by `horizon_s` seconds, clamped to [`HEAD_MAX_HORIZON_S`].
    pub fn predict_head(head: &DeviceMotion, horizon_s: f32) -> DeviceMotion {
        let dt = horizon_s.clamp(0.0, HEAD_MAX_HORIZON_S);
        if dt <= 0.0 {
            return *head;
        }
        DeviceMotion {
            pose: extrapolate_pose(&head.pose, head.linear_velocity, head.angular_velocity, dt, dt),
            ..*head
        }
    }

    /// Predicts a controller's grip pose and optional aim pose forward by `horizon_s` seconds,
    /// damped against braking/reversals so fast swings do not overshoot. The aim pose moves
    /// rigidly with the grip pose so the pointer and handle never drift apart.
    pub fn predict_controller(
        &mut self,
        hand: usize,
        display_time: Nanos,
        grip: &DeviceMotion,
        aim: Option<&DeviceMotion>,
        horizon_s: f32,
    ) -> (DeviceMotion, Option<DeviceMotion>) {
        let dt = horizon_s.clamp(0.0, CONTROLLER_MAX_HORIZON_S);
        let (lin_accel, ang_accel) = self.update_hand(hand, display_time, grip);
        if dt <= 0.0 {
            return (*grip, aim.copied());
        }
        let t_lin = damped_horizon(dt, grip.linear_velocity, lin_accel, MIN_LINEAR_SPEED);
        let t_rot = damped_horizon(dt, grip.angular_velocity, ang_accel, MIN_ANGULAR_SPEED);
        let grip_pose = extrapolate_pose(&grip.pose, grip.linear_velocity, grip.angular_velocity, t_lin, t_rot);
        let grip_out = DeviceMotion { pose: grip_pose, ..*grip };
        let aim_out = aim.map(|aim| {
            let inv_grip = grip.pose.orientation.conjugate();
            let rel_q = inv_grip * aim.pose.orientation;
            let rel_p = inv_grip * (aim.pose.position - grip.pose.position);
            let aim_pose = Pose {
                orientation: (grip_pose.orientation * rel_q).normalize(),
                position: grip_pose.position + grip_pose.orientation * rel_p,
            };
            DeviceMotion { pose: aim_pose, ..*aim }
        });
        (grip_out, aim_out)
    }

    fn update_hand(&mut self, hand: usize, display_time: Nanos, grip: &DeviceMotion) -> (Option<Vec3>, Option<Vec3>) {
        let Some(slot) = self.hands.get_mut(hand) else {
            return (None, None);
        };
        let prev = *slot;
        *slot = Some(HandHistory {
            display_time,
            linear_velocity: grip.linear_velocity,
            angular_velocity: grip.angular_velocity,
        });
        let Some(prev) = prev else {
            return (None, None);
        };
        if display_time <= prev.display_time {
            return (None, None);
        }
        let gap_s = (display_time - prev.display_time) as f64 / 1e9;
        if !(f64::from(MIN_SAMPLE_GAP_S)..=f64::from(MAX_SAMPLE_GAP_S)).contains(&gap_s) {
            return (None, None);
        }
        let gap = gap_s as f32;
        (
            Some((grip.linear_velocity - prev.linear_velocity) / gap),
            Some((grip.angular_velocity - prev.angular_velocity) / gap),
        )
    }
}

/// Effective prediction time along velocity `v` under acceleration `a`.
///
/// When braking (`a · v < 0`), caps integration at the stopping time `|v| / decel` so the
/// predicted pose reaches the stopping point smoothly without overshooting it. Smooth or
/// accelerating motion uses the full `dt` so velocity noise is never amplified.
fn damped_horizon(dt: f32, v: Vec3, a: Option<Vec3>, min_speed: f32) -> f32 {
    if dt <= 0.0 {
        return 0.0;
    }
    let Some(a) = a else {
        return dt;
    };
    let speed = v.length();
    if speed < min_speed {
        return dt;
    }
    let decel = -a.dot(v) / speed;
    if decel <= 0.0 {
        return dt;
    }
    let t_stop = speed / decel;
    let t = dt.min(t_stop);
    t * (1.0 - 0.5 * t / t_stop)
}

fn extrapolate_pose(pose: &Pose, linear_velocity: Vec3, angular_velocity: Vec3, t_lin: f32, t_rot: f32) -> Pose {
    let position = pose.position + linear_velocity * t_lin;
    let rot = angular_velocity * t_rot;
    let angle = rot.length();
    let orientation = if angle < 1e-9 {
        pose.orientation
    } else {
        let turn = Quat::from_axis_angle(rot / angle, angle);
        (turn * pose.orientation).normalize()
    };
    Pose { orientation, position }
}

#[cfg(test)]
#[path = "tests/game_pose.rs"]
mod tests;
