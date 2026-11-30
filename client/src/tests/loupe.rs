use super::*;

fn close(a: f32, b: f32, tol: f32) -> bool {
    (a - b).abs() <= tol
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

#[test]
fn gaze_point_follows_ray_then_mac_cursor_then_head_ray() {
    let ray = [0.2, 0.3];
    let mac = [0.6, 0.7];
    let head = [0.5, 0.5];
    assert_eq!(gaze_point(Some(ray), Some(mac), Some(head)), Some(ray));
    assert_eq!(gaze_point(None, Some(mac), Some(head)), Some(mac));
    assert_eq!(gaze_point(None, None, Some(head)), Some(head));
    assert_eq!(gaze_point(None, None, None), None);
}

#[test]
fn head_ray_hits_panel_center_corners_and_rejects_misses_or_back() {
    // Subspace origin 1 m ahead of the room origin; default panel 1.6 x 0.9 m at z = -0.5 (1.5 m ahead).
    let subspace = Pose::at([0.0, 0.0, -1.0]);
    let panel = Pose::at([0.0, 0.0, -0.5]);
    let size = [1.6, 0.9];

    let hit = head_ray_hit(&subspace, &panel, size, None, &Pose::IDENTITY).expect("center hits");
    assert!(close(hit[0], 0.5, 1e-4) && close(hit[1], 0.5, 1e-4), "{hit:?}");

    // Shifting head 0.4 m right and 0.225 m up looks at u=0.75, v=0.25.
    let shifted = Pose::at([0.4, 0.225, 0.0]);
    let hit = head_ray_hit(&subspace, &panel, size, None, &shifted).expect("shifted hits");
    assert!(close(hit[0], 0.75, 1e-4) && close(hit[1], 0.25, 1e-4), "{hit:?}");

    // Outside panel bounds misses.
    let miss = Pose::at([1.2, 0.0, 0.0]);
    assert_eq!(head_ray_hit(&subspace, &panel, size, None, &miss), None);

    // Standing behind the panel misses.
    let behind = Pose::at([0.0, 0.0, -2.0]);
    assert_eq!(head_ray_hit(&subspace, &panel, size, None, &behind), None);
}

#[test]
fn head_ray_hits_curved_panel_along_arc_and_rejects_back() {
    let subspace = Pose::at([0.0, 0.0, -1.0]);
    let panel = Pose::at([0.0, 0.0, -0.5]);
    let size = [3.0, 1.6875];
    let radius = Some(1.5);

    // Turning head right by 0.8 rad (45.84 deg) around the cylinder axis hits arc +1.2 m (u = 0.9).
    let angle = 0.8_f32;
    let turned = Pose { position: [0.0; 3], orientation: [0.0, (-angle * 0.5).sin(), 0.0, (-angle * 0.5).cos()] };
    let hit = head_ray_hit(&subspace, &panel, size, radius, &turned).expect("curved side hits");
    assert!(close(hit[0], 0.9, 1e-3) && close(hit[1], 0.5, 1e-3), "{hit:?}");

    // Turning past the 1.0 rad right edge misses.
    let past = Pose { position: [0.0; 3], orientation: [0.0, (-1.2_f32 * 0.5).sin(), 0.0, (-1.2_f32 * 0.5).cos()] };
    assert_eq!(head_ray_hit(&subspace, &panel, size, radius, &past), None);

    // Standing behind the convex wall misses.
    let behind = Pose { position: [0.0, 0.0, -2.5], orientation: [0.0, 1.0, 0.0, 0.0] };
    assert_eq!(head_ray_hit(&subspace, &panel, size, radius, &behind), None);
}

#[test]
fn crop_rect_stays_within_640x360_to_800x450_and_clamps_to_edges() {
    let (rect, px) = crop_rect([0.5, 0.5], [3840, 2160]);
    assert!((640.0..=800.0).contains(&px[0]) && (360.0..=450.0).contains(&px[1]), "{px:?}");
    assert!(close(rect[0], 0.4, 1e-4) && close(rect[2], 0.6, 1e-4), "{rect:?}");
    assert!(close(rect[1], 0.4, 1e-4) && close(rect[3], 0.6, 1e-4), "{rect:?}");

    // Clamping near top-left corner keeps full crop size without leaving [0, 1].
    let (corner, cpx) = crop_rect([0.01, 0.02], [3840, 2160]);
    assert!(close(corner[0], 0.0, 1e-5) && close(corner[1], 0.0, 1e-5), "{corner:?}");
    assert!(close(corner[2], 0.2, 1e-4) && close(corner[3], 0.2, 1e-4), "{corner:?}");
    assert!(close(cpx[0], px[0], 1e-3));

    // Clamping near bottom-right corner keeps full crop size.
    let (br, _) = crop_rect([0.99, 0.98], [3840, 2160]);
    assert!(close(br[2], 1.0, 1e-5) && close(br[3], 1.0, 1e-5), "{br:?}");
    assert!(close(br[0], 0.8, 1e-4) && close(br[1], 0.8, 1e-4), "{br:?}");
}

#[test]
fn loupe_floats_4cm_in_front_faces_head_and_delivers_1_15_to_1_35_hpx_per_dpx() {
    let panel = Pose::at([0.0, 0.0, -0.5]);
    let panel_size = [1.6, 0.9];
    // Head at room origin is at z = +1.0 in the subspace whose origin is at z = -1.0.
    let head = Pose::at([0.0, 0.0, 1.0]);
    let (rect, crop_px) = crop_rect([0.5, 0.5], [3840, 2160]);
    let quad = loupe_placement(&panel, panel_size, None, [0.5, 0.5], rect, crop_px, &head);

    // At center (head-on), lift is exact 4 cm.
    assert!(close(quad.pose.position[2], panel.position[2] + LOUPE_LIFT_M, 1e-4), "{quad:?}");
    // Front normal (+Z) points directly toward the head.
    let normal = quad.pose.rotate([0.0, 0.0, 1.0]);
    assert!(normal[2] > 0.999, "{normal:?}");
    // Resulting headset pixels per display pixel sits inside 1.15..1.35.
    let d = head.position[2] - quad.pose.position[2];
    let width_m = quad.size_dp[0] * METERS_PER_DP;
    let hpx_per_dpx = HEADSET_PX_PER_RAD * (width_m / d) / crop_px[0];
    assert!((1.15..=1.35).contains(&hpx_per_dpx), "ratio={hpx_per_dpx}");

    // Near the panel's side edge, the loupe turns toward the head and never slices behind the panel.
    let edge_quad = loupe_placement(&panel, panel_size, None, [0.1, 0.5], rect, crop_px, &head);
    let to_head = [0, 1, 2].map(|i| head.position[i] - edge_quad.pose.position[i]);
    let to_head_len = (to_head[0] * to_head[0] + to_head[1] * to_head[1] + to_head[2] * to_head[2]).sqrt();
    let edge_normal = edge_quad.pose.rotate([0.0, 0.0, 1.0]);
    let facing_dot: f32 = (0..3).map(|i| edge_normal[i] * to_head[i] / to_head_len).sum();
    assert!(facing_dot > 0.999, "loupe must face head");
    let half_w = edge_quad.size_dp[0] * METERS_PER_DP * 0.5;
    let half_h = edge_quad.size_dp[1] * METERS_PER_DP * 0.5;
    let x_ax = edge_quad.pose.rotate([1.0, 0.0, 0.0]);
    let y_ax = edge_quad.pose.rotate([0.0, 1.0, 0.0]);
    for sx in [-1.0_f32, 1.0] {
        for sy in [-1.0_f32, 1.0] {
            let corner_z = edge_quad.pose.position[2] + sx * half_w * x_ax[2] + sy * half_h * y_ax[2];
            assert!(corner_z >= panel.position[2] + LOUPE_LIFT_M - 1e-3, "corner z={corner_z} clipped panel");
        }
    }
}

#[test]
fn loupe_on_curved_panel_stays_clear_of_cylinder_at_middle_and_side() {
    let panel = Pose::at([0.0, 0.0, -0.5]);
    let panel_size = [3.0, 1.6875];
    let radius = 1.5_f32;
    let head = Pose::at([0.0, 0.0, 1.0]);
    let axis = [0.0, 0.0, panel.position[2] + radius];
    for uv in [[0.5, 0.5], [0.9, 0.5], [0.1, 0.3]] {
        let (rect, crop_px) = crop_rect(uv, [3840, 2160]);
        let quad = loupe_placement(&panel, panel_size, Some(radius), uv, rect, crop_px, &head);
        let to_head = [0, 1, 2].map(|i| head.position[i] - quad.pose.position[i]);
        let dist = (to_head[0] * to_head[0] + to_head[1] * to_head[1] + to_head[2] * to_head[2]).sqrt();
        let normal = quad.pose.rotate([0.0, 0.0, 1.0]);
        let dot: f32 = (0..3).map(|i| normal[i] * to_head[i] / dist).sum();
        assert!(dot > 0.999, "loupe at {uv:?} must face head");
        let hpx_per_dpx = HEADSET_PX_PER_RAD * (quad.size_dp[0] * METERS_PER_DP / dist) / crop_px[0];
        assert!((1.15..=1.35).contains(&hpx_per_dpx), "uv={uv:?} ratio={hpx_per_dpx}");
        // Every corner of the flat loupe stays strictly inside the cylinder by at least 4 cm.
        let half_w = quad.size_dp[0] * METERS_PER_DP * 0.5;
        let half_h = quad.size_dp[1] * METERS_PER_DP * 0.5;
        let x_ax = quad.pose.rotate([1.0, 0.0, 0.0]);
        let y_ax = quad.pose.rotate([0.0, 1.0, 0.0]);
        for sx in [-1.0_f32, 1.0] {
            for sy in [-1.0_f32, 1.0] {
                let corner = [0, 1, 2].map(|i| quad.pose.position[i] + sx * half_w * x_ax[i] + sy * half_h * y_ax[i]);
                let corner_r = (corner[0] - axis[0]).hypot(corner[2] - axis[2]);
                assert!(corner_r <= radius - LOUPE_LIFT_M + 2e-3, "uv={uv:?} corner_r={corner_r} clips cylinder {radius}");
            }
        }
    }
}

#[test]
fn loupe_tracker_follows_within_one_frame_hides_on_fast_move_and_returns_after_150ms_rest() {
    let mut tracker = LoupeTracker::default();
    let res = [3840, 2160];

    // First gaze shows on frame 1.
    assert_eq!(tracker.update(ms(0), Some([0.5, 0.5]), res, false), Some([0.5, 0.5]));
    // Gentle move (400 px/s) follows within 1 frame.
    let step_u = 400.0 * 0.008 / 3840.0;
    let gentle = [0.5 + step_u, 0.5];
    assert_eq!(tracker.update(ms(8), Some(gentle), res, false), Some(gentle));

    // Fast move across half the screen (> 1800 px/s sustained over ~50 ms) hides the loupe.
    let mut hidden = false;
    for i in 1..=10 {
        let u = 0.5 + 0.04 * i as f32;
        if tracker.update(ms(8 + i * 8), Some([u.min(0.95), 0.5]), res, false).is_none() {
            hidden = true;
            break;
        }
    }
    assert!(hidden, "fast move must hide the loupe");

    // Rest at [0.8, 0.4]: stays hidden before 150 ms, reappears at >= 150 ms.
    let settle_start = 200;
    for i in 0..18 {
        let t = settle_start + i * 8;
        let out = tracker.update(ms(t), Some([0.8, 0.4]), res, false);
        assert_eq!(out, None, "must stay hidden before 150 ms rest (t={t})");
    }
    // At +152 ms..+220 ms (after smoothed speed decays and 150 ms rest completes), it shows again.
    let mut reappeared = None;
    for i in 18..40 {
        let t = settle_start + i * 8;
        if let Some(pos) = tracker.update(ms(t), Some([0.8, 0.4]), res, false) {
            reappeared = Some((t, pos));
            break;
        }
    }
    let (at, pos) = reappeared.expect("loupe must reappear after 150 ms rest");
    assert_eq!(pos, [0.8, 0.4]);
    assert!(at >= settle_start + 150, "reappeared too early at {at}");
}

#[test]
fn loupe_tracker_holds_center_steady_while_ray_aims_inside_loupe() {
    let mut tracker = LoupeTracker::default();
    let res = [3840, 2160];
    assert_eq!(tracker.update(ms(0), Some([0.5, 0.5]), res, false), Some([0.5, 0.5]));
    // Small aim adjustments inside the loupe keep center steady for 2.5x steadier clicking.
    assert_eq!(tracker.update(ms(16), Some([0.502, 0.501]), res, true), Some([0.5, 0.5]));
    assert_eq!(tracker.update(ms(32), Some([0.504, 0.502]), res, true), Some([0.5, 0.5]));
}

#[test]
fn zoom_tracker_animates_smoothly_to_half_display_and_back_to_none() {
    let mut zoom = ZoomTracker::default();
    assert!(zoom.is_idle());
    assert_eq!(zoom.update(ms(0), false, Some([0.3, 0.4]), false), None);

    // Mid-animation at 90 ms is strictly between full [0,0,1,1] and half [0.05,0.15,0.55,0.65].
    let _ = zoom.update(ms(0), true, Some([0.3, 0.4]), false);
    let mid = zoom.update(ms(90), true, Some([0.3, 0.4]), false).expect("animating");
    assert!(mid[0] > 0.0 && mid[0] < 0.05, "{mid:?}");
    assert!(mid[2] < 1.0 && mid[2] > 0.55, "{mid:?}");

    // Completed zoom reaches exact 0.5 x 0.5 around [0.3, 0.4].
    let full = zoom.update(ms(190), true, Some([0.3, 0.4]), false).expect("zoomed");
    assert!(close(full[0], 0.05, 1e-4) && close(full[1], 0.15, 1e-4), "{full:?}");
    assert!(close(full[2], 0.55, 1e-4) && close(full[3], 0.65, 1e-4), "{full:?}");

    // Turning off animates over 180 ms back to None.
    assert!(zoom.update(ms(260), false, None, false).is_some());
    assert!(zoom.update(ms(360), false, None, false).is_some());
    assert_eq!(zoom.update(ms(400), false, None, false), None);
    assert!(zoom.is_idle());
}

#[test]
fn pointer_events_on_loupe_or_zoomed_panel_map_linearly_into_crop_coordinates() {
    let crop = Some([0.4, 0.2, 0.6, 0.4]);
    let size = [800.0, 450.0];
    assert_eq!(map_pointer([0.0, 0.0], size, crop), [0.4, 0.2]);
    let mid = map_pointer([400.0, 225.0], size, crop);
    assert!(close(mid[0], 0.5, 1e-5) && close(mid[1], 0.3, 1e-5), "{mid:?}");
    assert_eq!(map_pointer([800.0, 450.0], size, crop), [0.6, 0.4]);
    // Uncropped falls back to whole display.
    let full = map_pointer([200.0, 225.0], size, None);
    assert!(close(full[0], 0.25, 1e-5) && close(full[1], 0.5, 1e-5), "{full:?}");
}
