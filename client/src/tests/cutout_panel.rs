use super::{cutout_gem_look, cutout_gem_pose, CUTOUT_GEM_ACTIVE, CUTOUT_GEM_BELOW_M, CUTOUT_GEM_GAP_X_M, CUTOUT_GEM_GREEN};
use cranpose_xr::{GemGlow, HologramColors, Pose};

#[test]
fn cutout_gem_sits_below_display_edge_beside_move_sphere() {
    let pose = Pose::at([0.0, 0.0, -1.5]);
    let flat = cutout_gem_pose(&pose, [1.6, 0.9], None);
    assert!((flat.position[0] - CUTOUT_GEM_GAP_X_M).abs() < 1e-4, "{flat:?}");
    assert!((flat.position[1] - (-0.45 - CUTOUT_GEM_BELOW_M)).abs() < 1e-4, "{flat:?}");
    assert!((flat.position[2] - (-1.5)).abs() < 1e-4, "{flat:?}");

    // On a curved display the pyramid curves forward along the cylinder with the bottom edge.
    let curved = cutout_gem_pose(&pose, [1.6, 0.9], Some(1.5));
    assert!(curved.position[0] > 0.08 && curved.position[0] < 0.10, "{curved:?}");
    assert!((curved.position[1] - (-0.45 - CUTOUT_GEM_BELOW_M)).abs() < 1e-4, "{curved:?}");
    assert!(curved.position[2] > -1.5, "curved bottom edge shifts slightly toward viewer: {curved:?}");
}

#[test]
fn cutout_gem_look_transitions_idle_hover_and_active() {
    let glass = HologramColors::CYAN.glass;
    assert_eq!(cutout_gem_look(false, false, glass), (glass, GemGlow::Steady));
    assert_eq!(cutout_gem_look(false, true, glass), (CUTOUT_GEM_GREEN, GemGlow::Steady));
    assert_eq!(cutout_gem_look(true, false, glass), (CUTOUT_GEM_ACTIVE, GemGlow::Pulse));
    assert_eq!(cutout_gem_look(true, true, glass), (CUTOUT_GEM_ACTIVE, GemGlow::Pulse));
}
