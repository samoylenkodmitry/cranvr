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
    // Clamped to HEAD_MAX_HORIZON_S
    assert!((pred.pose.position.x - 2.0 * HEAD_MAX_HORIZON_S).abs() < 1e-5, "{:?}", pred.pose.position);
    let expected_q = Quat::from_rotation_y(4.0 * HEAD_MAX_HORIZON_S);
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

#[test]
fn controller_prediction_cuts_saber_tip_error_on_arcs_flicks_and_stops_without_static_jitter() {
    struct Rng(u64);
    impl Rng {
        fn unit(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 40) as f32) / ((1u32 << 24) as f32)
        }
        fn noise(&mut self, sigma: f32) -> f32 {
            // Irwin-Hall approximate Gaussian (mean 0, var 1)
            let s: f32 = (0..12).map(|_| self.unit()).sum();
            (s - 6.0) * sigma
        }
        fn vec(&mut self, sigma: f32) -> Vec3 {
            Vec3::new(self.noise(sigma), self.noise(sigma), self.noise(sigma))
        }
    }

    let tip_of = |pose: &Pose| pose.position + pose.orientation * Vec3::new(0.0, 0.0, -1.0);
    let eval_curve = |kind: &str, t: f32| -> Pose {
        match kind {
            "static" => Pose { orientation: Quat::IDENTITY, position: Vec3::new(0.2, 1.1, -0.4) },
            "elbow_arc" => {
                let q = Quat::from_rotation_x(12.0 * t);
                Pose { orientation: q, position: Vec3::new(0.25, 1.0, -0.1) + q * Vec3::new(0.0, 0.0, -0.35) }
            }
            "expert_flick" => {
                let w = std::f32::consts::TAU * 2.8;
                let qa = Quat::from_rotation_x(0.55 * (w * t).sin());
                let q = (qa * Quat::from_rotation_x(0.95 * (w * t - 0.18).sin())).normalize();
                Pose { orientation: q, position: Vec3::new(0.25, 1.05, -0.05) + qa * Vec3::new(0.0, 0.0, -0.35) }
            }
            "hard_stop" => {
                let tc = t % 0.60;
                let sgn = if tc < 0.30 { 1.0 } else { -1.0 };
                let u = if tc < 0.30 { tc } else { tc - 0.30 };
                let peak = 0.5 * 300.0 * 0.06 * 0.06 + 18.0 * 0.06 + 0.5 * 18.0 * 0.03;
                let a = if u < 0.06 {
                    0.5 * 300.0 * u * u
                } else if u < 0.12 {
                    0.5 * 300.0 * 0.06 * 0.06 + 18.0 * (u - 0.06)
                } else if u < 0.15 {
                    let s = u - 0.12;
                    0.5 * 300.0 * 0.06 * 0.06 + 18.0 * 0.06 + 18.0 * s - 0.5 * 600.0 * s * s
                } else {
                    peak
                };
                let ang = if sgn > 0.0 { -0.5 * peak + a } else { 0.5 * peak - a };
                let q = Quat::from_rotation_x(ang);
                Pose { orientation: q, position: Vec3::new(0.25, 1.05, -0.05) + q * Vec3::new(0.0, 0.0, -0.32) }
            }
            "crossover" => {
                let w = std::f32::consts::TAU * 2.2;
                let q = (Quat::from_rotation_y(0.9 * (w * t).sin())
                    * Quat::from_rotation_x(0.8 * (2.0 * w * t).sin())
                    * Quat::from_rotation_z(0.4 * (w * t).cos()))
                .normalize();
                let p = Vec3::new(0.35 * (w * t).sin(), 1.1 + 0.25 * (2.0 * w * t).sin(), -0.35 - 0.15 * (w * t).cos());
                Pose { orientation: q, position: p }
            }
            _ => unreachable!(),
        }
    };

    let sample_motion = |kind: &str, t: f32| -> DeviceMotion {
        let eps = 1e-4f32;
        let p = eval_curve(kind, t);
        let p0 = eval_curve(kind, t - eps);
        let p1 = eval_curve(kind, t + eps);
        let lin = (p1.position - p0.position) / (2.0 * eps);
        let mut dq = p1.orientation * p0.orientation.conjugate();
        if dq.w < 0.0 {
            dq = -dq;
        }
        let (axis, angle) = dq.to_axis_angle();
        let ang = axis * (angle / (2.0 * eps));
        DeviceMotion { pose: p, linear_velocity: lin, angular_velocity: ang }
    };

    let horizon = 0.025f32;
    let dt = 1.0 / 120.0f32;
    let measure_mm = |kind: &str| -> (f32, f32, f32, f32) {
        let mut rng = Rng(42);
        let mut pred = GamePredictor::default();
        let (mut sq_new, mut sq_cv, mut max_new, mut max_cv) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
        let mut n = 0u32;
        for i in 0..260u64 {
            let t = i as f32 * dt;
            let mut m = sample_motion(kind, t);
            m.linear_velocity += rng.vec(0.015);
            m.angular_velocity += rng.vec(0.06);
            let ts = 1_000 * MS + (f64::from(i as u32) * 1e9 / 120.0) as Nanos;
            let (out, _) = pred.predict_controller(0, ts, &m, None, horizon);
            let cv = GamePredictor::predict_head(&m, horizon);
            if i >= 15 {
                let truth = tip_of(&eval_curve(kind, t + horizon));
                let en = (tip_of(&out.pose) - truth).length() * 1000.0;
                let ec = (tip_of(&cv.pose) - truth).length() * 1000.0;
                sq_new += en * en;
                sq_cv += ec * ec;
                max_new = max_new.max(en);
                max_cv = max_cv.max(ec);
                n += 1;
            }
        }
        ((sq_new / n as f32).sqrt(), max_new, (sq_cv / n as f32).sqrt(), max_cv)
    };

    let (st_new, _, st_cv, _) = measure_mm("static");
    let (arc_new, _, arc_cv, _) = measure_mm("elbow_arc");
    let (flk_new, _, flk_cv, _) = measure_mm("expert_flick");
    let (stp_new, stp_max, stp_cv, stp_cv_max) = measure_mm("hard_stop");
    let (xvr_new, _, xvr_cv, _) = measure_mm("crossover");
    println!(
        "25ms saber tip RMSE (mm) new vs const-vel: static={st_new:.1}/{st_cv:.1} arc={arc_new:.1}/{arc_cv:.1} flick={flk_new:.1}/{flk_cv:.1} stop={stp_new:.1}/{stp_cv:.1} (max {stp_max:.1}/{stp_cv_max:.1}) xovr={xvr_new:.1}/{xvr_cv:.1}"
    );
    assert!(st_new <= st_cv + 0.5, "static jitter inflated: {st_new:.2} vs {st_cv:.2} mm");
    assert!(arc_new < arc_cv * 0.35, "elbow arc did not shrink enough: {arc_new:.1} vs {arc_cv:.1} mm");
    assert!(flk_new < flk_cv * 0.55, "expert flick did not shrink enough: {flk_new:.1} vs {flk_cv:.1} mm");
    assert!(stp_new < stp_cv * 0.70, "hard stop RMSE regressed: {stp_new:.1} vs {stp_cv:.1} mm");
    assert!(stp_max < stp_cv_max * 0.80, "hard stop max overshoot regressed: {stp_max:.1} vs {stp_cv_max:.1} mm");
    assert!(xvr_new < xvr_cv * 0.60, "crossover did not shrink enough: {xvr_new:.1} vs {xvr_cv:.1} mm");
}
