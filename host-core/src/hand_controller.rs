//! A controller made of a tracked hand, for a game that has no hand code.
//!
//! Shared across macOS, Linux, and bare-metal CranOS hosts.

use crate::pose::{DeviceMotion, Pose, Quat, Vec3};
use cranvr_proto::tracking::{Joint, HAND_JOINTS};

pub const PALM: usize = 0;
pub const THUMB_TIP: usize = 5;
pub const INDEX_TIP: usize = 10;
pub const MIDDLE_TIP: usize = 15;
pub const RING_TIP: usize = 20;
pub const LITTLE_TIP: usize = 25;

pub const PINCH_CLOSED: f32 = 0.018;
pub const PINCH_OPEN: f32 = 0.060;
const CURLED: f32 = 0.050;
const STRETCHED: f32 = 0.100;

const SHOULDER: Vec3 = Vec3::new(0.17, -0.25, 0.05);

/// What a hand gives a game in place of a controller.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HandController {
    pub grip: DeviceMotion,
    pub aim: DeviceMotion,
    /// From 0 to 1.
    pub trigger: f32,
    /// From 0 to 1.
    pub squeeze: f32,
}

fn position(joint: &Joint) -> Vec3 {
    Vec3::from_array(joint.pose.position)
}

fn ramp(value: f32, at_one: f32, at_zero: f32) -> f32 {
    ((at_zero - value) / (at_zero - at_one)).clamp(0.0, 1.0)
}

pub fn pinch(joints: &[Joint; HAND_JOINTS]) -> f32 {
    ramp(
        position(&joints[THUMB_TIP]).distance(position(&joints[INDEX_TIP])),
        PINCH_CLOSED,
        PINCH_OPEN,
    )
}

pub fn squeeze(joints: &[Joint; HAND_JOINTS]) -> f32 {
    let palm = position(&joints[PALM]);
    let curl = [MIDDLE_TIP, RING_TIP, LITTLE_TIP]
        .map(|tip| ramp(position(&joints[tip]).distance(palm), CURLED, STRETCHED));
    curl.iter().sum::<f32>() / curl.len() as f32
}

fn looking_along(forward: Vec3, fallback: Quat) -> Quat {
    let z = -forward;
    let x = Vec3::Y.cross(z);
    if x.length_squared() < 1e-6 {
        return fallback;
    }
    let x = x.normalize();
    Quat::from_mat3(&glam::Mat3::from_cols(x, z.cross(x), z)).normalize()
}

pub fn on_hand(root: &DeviceMotion, pose: Pose) -> DeviceMotion {
    DeviceMotion {
        pose,
        linear_velocity: root.linear_velocity
            + root.angular_velocity.cross(pose.position - root.pose.position),
        angular_velocity: root.angular_velocity,
    }
}

pub fn palm(joints: &[Joint; HAND_JOINTS]) -> Pose {
    Pose {
        orientation: Quat::from_array(joints[PALM].pose.orientation).normalize(),
        position: position(&joints[PALM]),
    }
}

fn grip_turn(left: bool) -> Quat {
    let side = if left { -1.0 } else { 1.0 };
    let x = Vec3::new(0.0, side, 0.0);
    let z = Vec3::new(side, 0.0, 0.0);
    Quat::from_mat3(&glam::Mat3::from_cols(x, z.cross(x), z)).normalize()
}

pub fn grip(left: bool, joints: &[Joint; HAND_JOINTS]) -> Pose {
    let palm = palm(joints);
    Pose { orientation: (palm.orientation * grip_turn(left)).normalize(), position: palm.position }
}

pub fn controller(
    left: bool,
    root: &DeviceMotion,
    joints: &[Joint; HAND_JOINTS],
    head: Option<&Pose>,
) -> HandController {
    let grip = on_hand(root, grip(left, joints));
    HandController {
        grip,
        aim: aim(left, root, joints, head),
        trigger: pinch(joints),
        squeeze: squeeze(joints),
    }
}

pub fn aim(
    left: bool,
    root: &DeviceMotion,
    joints: &[Joint; HAND_JOINTS],
    head: Option<&Pose>,
) -> DeviceMotion {
    let palm = palm(joints);
    let target = (position(&joints[THUMB_TIP]) + position(&joints[INDEX_TIP])) * 0.5;
    let forward = match head {
        Some(head) => {
            let ahead = head.orientation * Vec3::NEG_Z;
            let yaw = (-ahead.x).atan2(-ahead.z);
            let side = if left { -1.0 } else { 1.0 };
            let shoulder =
                head.position + Quat::from_rotation_y(yaw) * (SHOULDER * Vec3::new(side, 1.0, 1.0));
            (target - shoulder).try_normalize()
        }
        None => None,
    }
    .unwrap_or_else(|| palm.orientation * Vec3::NEG_Z);
    on_hand(root, Pose { orientation: looking_along(forward, palm.orientation), position: target })
}
