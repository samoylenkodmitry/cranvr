use super::*;
use cranvr_proto::message::DESKTOP_STREAM;

#[test]
fn default_width_gives_1_6_m_for_a_1600_px_window_and_scales_down_small_dialogs() {
    assert!((default_window_width([1600, 1000]) - 1.6).abs() < 1e-4);
    assert!((default_window_width([1200, 800]) - 1.2).abs() < 1e-4);
    assert!((default_window_width([800, 600]) - 0.8).abs() < 1e-4);
    // Wide window caps at default 1.6 m.
    assert!((default_window_width([2400, 1200]) - 1.6).abs() < 1e-4);
    // Tall portrait window caps height at 1.2 m (width <= 1.2 * aspect).
    let portrait = default_window_width([1000, 2000]);
    assert!((0.4..=0.61).contains(&portrait), "{portrait}");
}

#[test]
fn start_pose_stands_in_front_of_parent_display() {
    let parent = Pose::at([0.0, 0.0, -0.5]);
    let lifted = start_window_pose(parent, 0);
    assert!((lifted.position[2] - (-0.5 + LIFT_OFFSET_M)).abs() < 1e-5);
    assert_eq!(lifted.position[0], 0.0);
    let second = start_window_pose(parent, 1);
    assert!(second.position[0] > 0.05 && second.position[2] > lifted.position[2]);
}

#[test]
fn pointer_menu_clamps_inside_display_panel_and_floats_in_front() {
    let panel = Pose::at([0.0, 0.0, -0.5]);
    let corner = pointer_menu_pose(&panel, [1.6, 0.9], None, [0.0, 0.0]);
    assert!(corner.position[0] > -0.8 && corner.position[1] < 0.45);
    assert!((corner.position[2] - (-0.5 + POINTER_MENU_LIFT_M)).abs() < 1e-5);
    // Curved panel bends the side pointer menu inward toward the viewer.
    let curved_side = pointer_menu_pose(&panel, [3.0, 1.5], Some(1.5), [0.95, 0.5]);
    assert!(curved_side.position[2] > corner.position[2] + 0.1, "{curved_side:?}");
}

#[test]
fn render_mode_switches_cleanly_between_shared_standalone_and_waiting() {
    assert_eq!(pick_render_mode(true, true, false), RenderMode::Shared);
    assert_eq!(pick_render_mode(true, false, false), RenderMode::Waiting);
    assert_eq!(pick_render_mode(false, false, true), RenderMode::Standalone);
    assert_eq!(pick_render_mode(false, false, false), RenderMode::Waiting);
}

#[test]
fn pointer_menu_offers_lift_only_when_host_confirmed_a_smaller_window() {
    let target = WindowTarget {
        stream: DESKTOP_STREAM,
        at: [0.5, 0.5],
        window_id: 7,
        title: "Terminal".into(),
        size_px: [1600, 1000],
    };
    assert!(offers_lift(Some(&target), DESKTOP_STREAM));
    assert!(!offers_lift(Some(&target), DESKTOP_STREAM + 1));
    assert!(!offers_lift(None, DESKTOP_STREAM));
}
