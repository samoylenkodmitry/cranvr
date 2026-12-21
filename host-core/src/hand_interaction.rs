//! The hand interaction profile of `XR_EXT_hand_interaction`, made of a tracked hand's joints.
//!
//! Shared across macOS, Linux, and bare-metal CranOS hosts.

use crate::hand_controller::{self, INDEX_TIP, LITTLE_TIP, MIDDLE_TIP, PALM, RING_TIP, THUMB_TIP};
use crate::pose::{DeviceMotion, Pose, Quat, Vec3};
use cranvr_proto::tracking::{joint, Joint, HAND_JOINTS};

pub const THUMB_PROXIMAL: usize = 3;
pub const INDEX_PROXIMAL: usize = 7;
pub const INDEX_TIP_RADIUS: f32 = 0.006;

pub const GRIP: usize = 0;
pub const AIM: usize = 1;
pub const PINCH_POSE: usize = 2;
pub const POKE: usize = 3;

pub const PINCH: usize = 0;
pub const AIM_ACTIVATE: usize = 1;
pub const GRASP: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HandInteraction {
    pub poses: [DeviceMotion; 4],
    pub values: [f32; 3],
    pub ready: [bool; 3],
}

fn position(joint: &Joint) -> Vec3 {
    Vec3::from_array(joint.pose.position)
}

fn orientation(joint: &Joint) -> Quat {
    Quat::from_array(joint.pose.orientation).normalize()
}

fn placed(joint: &Joint) -> bool {
    let wanted = joint::POSITION_VALID | joint::POSITION_TRACKED;
    joint.flags & wanted == wanted
}

fn with_z_and_up(z: Vec3, up: Vec3, fallback: Quat) -> Quat {
    let Some(z) = z.try_normalize() else { return fallback };
    let Some(y) = (up - z * up.dot(z)).try_normalize() else { return fallback };
    Quat::from_mat3(&glam::Mat3::from_cols(y.cross(z), y, z)).normalize()
}

pub fn interaction(
    left: bool,
    root: &DeviceMotion,
    joints: &[Joint; HAND_JOINTS],
    head: Option<&Pose>,
) -> HandInteraction {
    let palm = hand_controller::palm(joints);
    let grip = hand_controller::grip(left, joints);

    let thumb = position(&joints[THUMB_TIP]);
    let index = position(&joints[INDEX_TIP]);
    let between = (thumb + index) * 0.5;
    let knuckles = (position(&joints[THUMB_PROXIMAL]) + position(&joints[INDEX_PROXIMAL])) * 0.5;
    let up = palm.orientation * Vec3::X * if left { 1.0 } else { -1.0 };
    let pinch =
        Pose { orientation: with_z_and_up(knuckles - between, up, palm.orientation), position: between };

    let tip = orientation(&joints[INDEX_TIP]);
    let poke =
        Pose { orientation: tip, position: index + tip * Vec3::new(0.0, 0.0, -INDEX_TIP_RADIUS) };

    let pinch_ready = placed(&joints[THUMB_TIP]) && placed(&joints[INDEX_TIP]);
    let grasp_ready =
        [PALM, MIDDLE_TIP, RING_TIP, LITTLE_TIP].iter().all(|&j| placed(&joints[j]));
    let pinched = if pinch_ready { hand_controller::pinch(joints) } else { 0.0 };
    let grasp = if grasp_ready { hand_controller::squeeze(joints) } else { 0.0 };
    let mut out = HandInteraction {
        poses: [DeviceMotion::default(); 4],
        values: [0.0; 3],
        ready: [false; 3],
    };
    out.poses[GRIP] = hand_controller::on_hand(root, grip);
    out.poses[AIM] = hand_controller::aim(left, root, joints, head);
    out.poses[PINCH_POSE] = hand_controller::on_hand(root, pinch);
    out.poses[POKE] = hand_controller::on_hand(root, poke);
    for (gesture, value, ready) in [
        (PINCH, pinched, pinch_ready),
        (AIM_ACTIVATE, pinched, pinch_ready),
        (GRASP, grasp, grasp_ready),
    ] {
        out.values[gesture] = value;
        out.ready[gesture] = ready;
    }
    out
}
