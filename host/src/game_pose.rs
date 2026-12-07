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
/// EMA time constant for controller acceleration smoothing (about alpha 0.67 at 120 Hz).
const ACCEL_TAU_S: f32 = 0.0075;
/// Acceleration deadbands that suppress IMU velocity noise during steady holds and UI pointing.
const LIN_ACCEL_DEADBAND: f32 = 3.0;
const ANG_ACCEL_DEADBAND: f32 = 18.0;
/// Share of smoothed non-braking acceleration applied as a second-order lead term.
const LIN_ACCEL_GAIN: f32 = 0.6;
const ANG_ACCEL_GAIN: f32 = 0.7;
/// Per-frame caps on the second-order acceleration displacement and angle terms.
const MAX_LIN_ACCEL_STEP_M: f32 = 0.06;
const MAX_LIN_REST_STEP_M: f32 = 0.03;
const MAX_ANG_ACCEL_STEP_RAD: f32 = 0.22;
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
    linear_accel: Option<Vec3>,
    angular_accel: Option<Vec3>,
}

#[derive(Clone, Copy)]
struct HandAccel {
    raw_lin: Vec3,
    raw_ang: Vec3,
    smooth_lin: Vec3,
    smooth_ang: Vec3,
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
        let accel = self.update_hand(hand, display_time, grip);
        if dt <= 0.0 {
            return (*grip, aim.copied());
        }
        let grip_pose = extrapolate_controller(&grip.pose, grip.linear_velocity, grip.angular_velocity, accel, dt);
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

    fn update_hand(&mut self, hand: usize, display_time: Nanos, grip: &DeviceMotion) -> Option<HandAccel> {
        let slot = self.hands.get_mut(hand)?;
        let prev = *slot;
        let Some(prev) = prev else {
            *slot = Some(HandHistory {
                display_time,
                linear_velocity: grip.linear_velocity,
                angular_velocity: grip.angular_velocity,
                linear_accel: None,
                angular_accel: None,
            });
            return None;
        };
        if display_time <= prev.display_time {
            return None;
        }
        let gap_s = (display_time - prev.display_time) as f64 / 1e9;
        if !(f64::from(MIN_SAMPLE_GAP_S)..=f64::from(MAX_SAMPLE_GAP_S)).contains(&gap_s) {
            *slot = Some(HandHistory {
                display_time,
                linear_velocity: grip.linear_velocity,
                angular_velocity: grip.angular_velocity,
                linear_accel: None,
                angular_accel: None,
            });
            return None;
        }
        let gap = gap_s as f32;
        let raw_lin = (grip.linear_velocity - prev.linear_velocity) / gap;
        let raw_ang = (grip.angular_velocity - prev.angular_velocity) / gap;
        let alpha = 1.0 - (-gap / ACCEL_TAU_S).exp();
        let smooth_lin = prev.linear_accel.map_or(raw_lin, |a| a.lerp(raw_lin, alpha));
        let smooth_ang = prev.angular_accel.map_or(raw_ang, |a| a.lerp(raw_ang, alpha));
        *slot = Some(HandHistory {
            display_time,
            linear_velocity: grip.linear_velocity,
            angular_velocity: grip.angular_velocity,
            linear_accel: Some(smooth_lin),
            angular_accel: Some(smooth_ang),
        });
        Some(HandAccel { raw_lin, raw_ang, smooth_lin, smooth_ang })
    }
}

/// Effective prediction time along velocity `v` under deceleration `raw_a` and `smooth_a`.
///
/// Uses the stronger braking magnitude between raw and smoothed acceleration so sudden stops clamp
/// with zero filter lag while avoiding overshoot past the stopping point.
fn damped_horizon(dt: f32, v: Vec3, raw_a: Vec3, smooth_a: Vec3, min_speed: f32) -> f32 {
    if dt <= 0.0 {
        return 0.0;
    }
    let speed = v.length();
    if speed < min_speed {
        return dt;
    }
    let decel = (-raw_a.dot(v) / speed).max(-smooth_a.dot(v) / speed);
    if decel <= 0.0 {
        return dt;
    }
    let t_stop = speed / decel;
    let t = dt.min(t_stop);
    t * (1.0 - 0.5 * t / t_stop)
}

/// Integrates circular-arc displacement when smoothed acceleration agrees with `angular x linear`.
fn curved_displacement(linear: Vec3, angular: Vec3, smooth_lin: Vec3, t: f32) -> Vec3 {
    let omega = angular.length();
    if omega <= MIN_ANGULAR_SPEED || linear.length() <= MIN_LINEAR_SPEED {
        return linear * t;
    }
    let centripetal = angular.cross(linear);
    let cent_sq = centripetal.length_squared();
    if cent_sq <= 1e-4 {
        return linear * t;
    }
    let blend = (smooth_lin.dot(centripetal) / cent_sq).clamp(0.0, 1.0);
    let rate = omega * blend;
    let theta = rate * t;
    if theta <= 1e-5 {
        return linear * t;
    }
    let axis = angular / omega;
    let parallel = axis * axis.dot(linear);
    let perp = linear - parallel;
    parallel * t + perp * (theta.sin() / rate) + axis.cross(perp) * ((1.0 - theta.cos()) / rate)
}

fn deadband_scale(len: f32, deadband: f32) -> f32 {
    if len <= deadband { 0.0 } else { (len - deadband) / len }
}

fn extrapolate_controller(
    pose: &Pose,
    linear: Vec3,
    angular: Vec3,
    accel: Option<HandAccel>,
    dt: f32,
) -> Pose {
    let Some(a) = accel else {
        return extrapolate_pose(pose, linear, angular, dt, dt);
    };
    let t_lin = damped_horizon(dt, linear, a.raw_lin, a.smooth_lin, MIN_LINEAR_SPEED);
    let mut disp = curved_displacement(linear, angular, a.smooth_lin, t_lin);
    let lin_len = a.smooth_lin.length();
    let lin_scale = deadband_scale(lin_len, LIN_ACCEL_DEADBAND);
    if lin_scale > 0.0 {
        let half_dt2 = 0.5 * dt * dt * lin_scale * LIN_ACCEL_GAIN;
        let speed = linear.length();
        if speed >= MIN_LINEAR_SPEED {
            let along = a.smooth_lin.dot(linear) / speed;
            if along > 0.0 && a.raw_lin.dot(linear) >= 0.0 {
                disp += linear * ((along * half_dt2).min(MAX_LIN_ACCEL_STEP_M) / speed);
            }
        } else {
            disp += a.smooth_lin * ((lin_len * half_dt2).min(MAX_LIN_REST_STEP_M) / lin_len);
        }
    }

    let t_rot = damped_horizon(dt, angular, a.raw_ang, a.smooth_ang, MIN_ANGULAR_SPEED);
    let mut rot = angular * t_rot;
    let ang_len = a.smooth_ang.length();
    let ang_scale = deadband_scale(ang_len, ANG_ACCEL_DEADBAND);
    if ang_scale > 0.0 {
        let speed = angular.length();
        // Keep forward and axis-turn acceleration. Braking stays clamped inside `damped_horizon`.
        let non_braking = if speed >= MIN_ANGULAR_SPEED {
            let axis = angular / speed;
            let along = a.smooth_ang.dot(axis);
            let perp = a.smooth_ang - axis * along;
            let fwd = if a.raw_ang.dot(axis) >= 0.0 { along.max(0.0) } else { 0.0 };
            axis * fwd + perp
        } else {
            a.smooth_ang
        };
        let mut step = non_braking * (0.5 * dt * dt * ang_scale * ANG_ACCEL_GAIN);
        let step_len = step.length();
        if step_len > MAX_ANG_ACCEL_STEP_RAD {
            step *= MAX_ANG_ACCEL_STEP_RAD / step_len;
        }
        rot += step;
    }

    let angle = rot.length();
    let orientation = if angle < 1e-9 {
        pose.orientation
    } else {
        (Quat::from_axis_angle(rot / angle, angle) * pose.orientation).normalize()
    };
    Pose { orientation, position: pose.position + disp }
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
