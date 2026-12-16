use cranvr_proto::message::Tracking;
use cranvr_proto::space::{FloorCalibration, RoomTracker};
use cranvr_proto::tracking::{Body, Eyes, Face, Hand, Hands, Tracked};
use cranvr_proto::wire::{Motion, Pose};

fn motion_at(x: f32, y: f32, z: f32) -> Motion {
    Motion {
        pose: Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [x, y, z],
        },
        linear_velocity: [0.25, -0.5, 0.75],
        angular_velocity: [0.1, 0.2, 0.3],
    }
}

fn assert_near(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-5,
        "expected {expected}, got {actual}"
    );
}

#[test]
fn uncalibrated_exposes_none_and_never_guesses_height() {
    let mut room = RoomTracker::<8>::new();
    assert_eq!(room.calibration(), FloorCalibration::Uncalibrated);
    assert!(!room.calibration().is_calibrated());
    assert_eq!(room.calibration().floor_y(), None);

    assert!(!room.set_floor(f32::NAN));
    assert!(!room.set_floor(f32::INFINITY));
    assert!(!room.set_floor(f32::NEG_INFINITY));
    assert_eq!(room.calibration(), FloorCalibration::Uncalibrated);

    let wire = Tracking {
        sample_time: 100,
        display_time: 200,
        head: motion_at(0.1, 0.04, -0.2),
        left_grip: Some(motion_at(-0.3, -0.4, -0.3)),
        right_grip: None,
        left_aim: Some(motion_at(-0.28, -0.35, -0.35)),
        right_aim: None,
    };
    let raised = room.on_tracking(&wire);
    assert_eq!(raised, wire);
    assert_eq!(room.target_display(100), 200);
}

#[test]
fn nonzero_floor_raises_head_grips_aims_and_inverts_eye_poses_round_trip() {
    let mut room = RoomTracker::<16>::new();
    assert!(room.set_floor(-1.62));
    assert!(room.calibration().is_calibrated());
    assert_eq!(room.calibration().floor_y(), Some(-1.62));

    let wire = Tracking {
        sample_time: 10_000,
        display_time: 20_000,
        head: motion_at(0.12, 0.03, -0.15),
        left_grip: Some(motion_at(-0.31, -0.42, -0.25)),
        right_grip: Some(motion_at(0.29, -0.38, -0.22)),
        left_aim: Some(motion_at(-0.30, -0.37, -0.30)),
        right_aim: Some(motion_at(0.28, -0.33, -0.27)),
    };
    let standing = room.on_tracking(&wire);
    // Standing floor is y = 0, so head at y = +0.03 with floor at -1.62 stands at y = +1.65 m.
    assert_near(standing.head.pose.position[1], 1.65);
    assert_eq!(standing.head.linear_velocity, wire.head.linear_velocity);
    assert_eq!(standing.head.angular_velocity, wire.head.angular_velocity);
    assert_near(standing.left_grip.unwrap().pose.position[1], 1.20);
    assert_near(standing.right_grip.unwrap().pose.position[1], 1.24);
    assert_near(standing.left_aim.unwrap().pose.position[1], 1.25);
    assert_near(standing.right_aim.unwrap().pose.position[1], 1.29);

    let submitted_eyes = [
        Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.09, standing.head.pose.position[1], -0.15],
        },
        Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.15, standing.head.pose.position[1], -0.15],
        },
    ];
    let lowered = room.lower_frame_eye_poses(10_000, Some(submitted_eyes));
    assert_near(lowered[0].position[1], wire.head.pose.position[1]);
    assert_near(lowered[1].position[1], wire.head.pose.position[1]);
    assert_eq!(lowered[0].position[0], 0.09);
    assert_eq!(lowered[1].position[0], 0.15);

    // Missing views must never be shifted by floor.
    assert_eq!(
        room.lower_frame_eye_poses(10_000, None),
        [Pose::IDENTITY, Pose::IDENTITY]
    );
}

#[test]
fn late_frame_uses_original_floor_across_recenter_and_resets_on_disconnect() {
    let mut room = RoomTracker::<8>::new();
    // Standing session at floor = -1.62 m.
    assert!(room.set_floor(-1.62));
    let s1 = Tracking {
        sample_time: 1_000,
        display_time: 2_000,
        head: motion_at(0.0, 0.03, 0.0),
        ..Default::default()
    };
    let r1 = room.on_tracking(&s1);
    assert_near(r1.head.pose.position[1], 1.65);

    // User sits down / recenters: floor moves to -1.10 m before s1's frame finishes rendering.
    assert!(room.set_floor(-1.10));
    let s2 = Tracking {
        sample_time: 3_000,
        display_time: 4_000,
        head: motion_at(0.0, 0.02, 0.0),
        ..Default::default()
    };
    let r2 = room.on_tracking(&s2);
    assert_near(r2.head.pose.position[1], 1.12);

    // Late frame rendered with s1 must invert using -1.62, NOT -1.10.
    let late_eyes = [r1.head.pose, r1.head.pose];
    let lowered_late = room.lower_frame_eye_poses(1_000, Some(late_eyes));
    assert_near(lowered_late[0].position[1], 0.03);

    // Frame rendered with s2 inverts using -1.10.
    let current_eyes = [r2.head.pose, r2.head.pose];
    let lowered_cur = room.lower_frame_eye_poses(3_000, Some(current_eyes));
    assert_near(lowered_cur[0].position[1], 0.02);

    // Mid-session stream parameter update keeps floor calibration while clearing stale timings.
    room.clear_samples();
    assert_eq!(room.calibration(), FloorCalibration::Calibrated(-1.10));
    assert_eq!(room.lookup_sample(1_000), None);

    // Disconnect resets calibration back to Uncalibrated so the next headset never inherits it.
    room.reset();
    assert_eq!(room.calibration(), FloorCalibration::Uncalibrated);
    let s3 = Tracking {
        sample_time: 5_000,
        display_time: 6_000,
        head: motion_at(0.0, 0.11, 0.0),
        ..Default::default()
    };
    let r3 = room.on_tracking(&s3);
    assert_near(r3.head.pose.position[1], 0.11);
}

#[test]
fn raises_extended_tracked_roots_only_when_present() {
    let cal = FloorCalibration::Calibrated(-1.50);

    let mut left_hand = Hand::default();
    left_hand.root = motion_at(0.0, -0.25, 0.0);
    let mut hands = Tracked::Hands(Hands {
        sample_time: 1,
        display_time: 2,
        left: Some(left_hand),
        right: None,
    });
    cal.raise_tracked(&mut hands);
    if let Tracked::Hands(h) = hands {
        assert_near(h.left.unwrap().root.pose.position[1], 1.25);
        assert!(h.right.is_none());
    }

    let mut body_val = Body::default();
    body_val.sample_time = 1;
    body_val.display_time = 2;
    body_val.root = motion_at(0.0, -0.50, 0.0);
    body_val.confidence = 1.0;
    let mut body = Tracked::Body(body_val);
    cal.raise_tracked(&mut body);
    if let Tracked::Body(b) = body {
        assert_near(b.root.pose.position[1], 1.00);
    }

    let mut eyes = Tracked::Eyes(Eyes {
        sample_time: 1,
        display_time: 2,
        gaze: Some(Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.0, 0.0, 0.0],
        }),
    });
    cal.raise_tracked(&mut eyes);
    if let Tracked::Eyes(e) = eyes {
        assert_near(e.gaze.unwrap().position[1], 1.50);
    }

    let mut face = Tracked::Face(Face::default());
    cal.raise_tracked(&mut face);
}
