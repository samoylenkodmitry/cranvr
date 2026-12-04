use super::*;

const MS: Nanos = 1_000_000;

fn motion(pos: [f32; 3], rot: Quat, lin: [f32; 3], ang: [f32; 3]) -> DeviceMotion {
    DeviceMotion {
        pose: Pose { orientation: rot, position: Vec3::from_array(pos) },
        linear_velocity: Vec3::from_array(lin),
        angular_velocity: Vec3::from_array(ang),
    }
}

#[test]
fn game_horizon_learns_median_on_headset_clock_and_resets_on_clear() {
    let mut h = GameHorizon::default();
    assert_eq!(h.median_seconds(), None);

    // Three game frames with 24 ms, 32 ms, and 28 ms actual display horizons
    let base = 1_000 * MS;
    h.note_sent(1, base);
    h.note_sent(2, base + 8 * MS);
    h.note_sent(3, base + 16 * MS);
    h.on_shown(1, base + 24 * MS);
    h.on_shown(2, base + 8 * MS + 32 * MS);
    h.on_shown(3, base + 16 * MS + 28 * MS);

    let med = h.median_seconds().unwrap();
    assert!((med - 0.028).abs() < 1e-4, "expected 28 ms median, got {med}");

    // Implausibly long pause spike (>150 ms) is ignored
    h.note_sent(4, base + 24 * MS);
    h.on_shown(4, base + 24 * MS + 500 * MS);
    assert!((h.median_seconds().unwrap() - 0.028).abs() < 1e-4);

    h.clear();
    assert_eq!(h.median_seconds(), None);
}

#[test]
fn head_prediction_clamps_to_max_horizon_and_preserves_velocities() {
    let raw = motion([0.0, 1.6, 0.0], Quat::IDENTITY, [2.0, 0.0, 0.0], [0.0, 4.0, 0.0]);
    let pred = GamePredictor::predict_head(&raw, 0.120);
    // Clamped to HEAD_MAX_HORIZON_S (50 ms): 2.0 * 0.05 = 0.10 m, 4.0 * 0.05 = 0.20 rad yaw
    assert!((pred.pose.position.x - 0.10).abs() < 1e-5, "{:?}", pred.pose.position);
    let expected_q = Quat::from_rotation_y(0.20);
    assert!(pred.pose.orientation.dot(expected_q).abs() > 0.9999);
    assert_eq!(pred.linear_velocity, raw.linear_velocity);
    assert_eq!(pred.angular_velocity, raw.angular_velocity);
}

#[test]
fn controller_prediction_tracks_smooth_swing_and_damps_hard_braking_without_overshoot() {
    let mut predictor = GamePredictor::default();
    let t0 = 1_000 * MS;
    let dt_sample = 8 * MS; // 125 Hz

    // Smooth constant swing at 4 m/s and 10 rad/s around Y -> full 30 ms prediction
    let s0 = motion([0.0, 1.2, -0.4], Quat::IDENTITY, [4.0, 0.0, 0.0], [0.0, 10.0, 0.0]);
    let _ = predictor.predict_controller(1, t0, &s0, None, 0.030);
    let s1 = motion([0.032, 1.2, -0.4], Quat::from_rotation_y(0.08), [4.0, 0.0, 0.0], [0.0, 10.0, 0.0]);
    let (smooth, _) = predictor.predict_controller(1, t0 + dt_sample, &s1, None, 0.030);
    // Expected displacement: 4.0 * 0.030 = 0.120 m
    assert!((smooth.pose.position.x - (0.032 + 0.120)).abs() < 1e-4, "{:?}", smooth.pose.position);

    // Hard deceleration (reversing a Beat Saber cut): velocity drops from 4.0 to 1.0 m/s in 8 ms
    // decel = 375 m/s^2, t_stop = 1.0 / 375 = 2.67 ms -> stopping distance = 0.5 * 1.0 * 0.00267 = 1.33 mm
    // Naive constant-velocity would overshoot by 30 mm!
    let s2 = motion([0.052, 1.2, -0.4], Quat::from_rotation_y(0.12), [1.0, 0.0, 0.0], [0.0, 2.0, 0.0]);
    let (braking, _) = predictor.predict_controller(1, t0 + 2 * dt_sample, &s2, None, 0.030);
    let displacement = braking.pose.position.x - s2.pose.position.x;
    assert!(displacement > 0.0 && displacement < 0.003, "expected braking stop < 3 mm, got {displacement} m");
    // Raw velocity stays intact so games still read accurate cut speed
    assert_eq!(braking.linear_velocity, s2.linear_velocity);
}

#[test]
fn aim_pose_moves_rigidly_with_grip_pose_during_fast_wrist_turn() {
    let mut predictor = GamePredictor::default();
    let grip = motion([0.2, 1.1, -0.3], Quat::IDENTITY, [0.5, 0.0, 0.0], [0.0, 12.0, 0.0]);
    // Aim pose is 10 cm ahead of grip along -Z and pitched down 30 deg
    let rel_p = Vec3::new(0.0, -0.02, -0.10);
    let rel_q = Quat::from_rotation_x(-30f32.to_radians());
    let aim = motion((grip.pose.position + rel_p).to_array(), rel_q, [0.5, 0.0, 0.0], [0.0, 12.0, 0.0]);

    let (grip_pred, aim_pred) = predictor.predict_controller(0, 1_000 * MS, &grip, Some(&aim), 0.030);
    let aim_pred = aim_pred.unwrap();

    // Rigid distance and relative orientation between grip and aim must stay identical
    let dist_before = (aim.pose.position - grip.pose.position).length();
    let dist_after = (aim_pred.pose.position - grip_pred.pose.position).length();
    assert!((dist_before - dist_after).abs() < 1e-5, "{dist_before} vs {dist_after}");

    let rel_after_p = grip_pred.pose.orientation.conjugate() * (aim_pred.pose.position - grip_pred.pose.position);
    assert!((rel_after_p - rel_p).length() < 1e-5, "{rel_after_p:?} vs {rel_p:?}");
    let rel_after_q = grip_pred.pose.orientation.conjugate() * aim_pred.pose.orientation;
    assert!(rel_after_q.dot(rel_q).abs() > 0.9999);
}
