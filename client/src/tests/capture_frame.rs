use super::{
    render_viewfinder_rgba, should_show_viewfinder, viewfinder_layout, CaptureFraming,
    CaptureTarget, VIEWFINDER_DISTANCE_M, WIDESCREEN_ASPECT,
};
use cranvr_proto::wire::Fov;

const QUEST_3_LEFT: Fov = Fov {
    left: -0.9425,
    right: 0.6981,
    up: 0.7679,
    down: -0.9599,
};

#[test]
fn viewfinder_layout_preserves_capture_aspect_and_stays_behind_hand_gems() {
    let wide = viewfinder_layout(QUEST_3_LEFT, CaptureFraming::Widescreen16x9);
    assert!((wide.width_dp / wide.height_dp - WIDESCREEN_ASPECT).abs() < 0.02, "{wide:?}");
    assert!(wide.offset_z_dp < -300.0 && VIEWFINDER_DISTANCE_M > 1.0, "{wide:?}");

    let eye = viewfinder_layout(QUEST_3_LEFT, CaptureFraming::FullEye { aspect: 1680.0 / 1760.0 });
    assert!((eye.width_dp / eye.height_dp - (1680.0 / 1760.0)).abs() < 0.02, "{eye:?}");
    assert!(eye.height_dp > wide.height_dp * 1.5, "full eye frame is visibly taller than 16:9 crop: {eye:?} vs {wide:?}");
}

#[test]
fn framing_selects_full_eye_only_for_direct_mac_game_capture() {
    assert_eq!(
        CaptureFraming::from_host(Some("auto"), true, Some([1680, 1760])),
        CaptureFraming::Widescreen16x9
    );
    assert_eq!(
        CaptureFraming::from_host(Some("headset_adb"), true, Some([1680, 1760])),
        CaptureFraming::Widescreen16x9
    );
    assert_eq!(
        CaptureFraming::from_host(Some("mac"), false, Some([1680, 1760])),
        CaptureFraming::Widescreen16x9
    );
    assert_eq!(
        CaptureFraming::from_host(Some("mac"), true, Some([1680, 1760])),
        CaptureFraming::FullEye { aspect: 1680.0 / 1760.0 }
    );
}

#[test]
fn viewfinder_hides_when_suppressed_capturing_recording_or_blocked() {
    assert_eq!(
        should_show_viewfinder(Some(CaptureTarget::Screenshot), false, false, false, false, false),
        Some(CaptureTarget::Screenshot)
    );
    assert_eq!(
        should_show_viewfinder(Some(CaptureTarget::Record), false, false, false, false, false),
        Some(CaptureTarget::Record)
    );
    // Suppressed right after press: never leaks into captured photo or recording start
    assert_eq!(
        should_show_viewfinder(Some(CaptureTarget::Screenshot), true, false, false, false, false),
        None
    );
    // Active screenshot or video recording suppresses overlay
    assert_eq!(
        should_show_viewfinder(Some(CaptureTarget::Screenshot), false, true, false, false, false),
        None
    );
    assert_eq!(
        should_show_viewfinder(Some(CaptureTarget::Record), false, false, true, false, false),
        None
    );
    // Blocked gem shows no capture framing
    assert_eq!(
        should_show_viewfinder(Some(CaptureTarget::Screenshot), false, false, false, true, false),
        None
    );
    assert_eq!(
        should_show_viewfinder(Some(CaptureTarget::Record), false, false, false, false, true),
        None
    );
}

#[test]
fn rendered_viewfinder_keeps_transparent_interior_and_opaque_corners() {
    let (w, h) = (320u32, 180u32);
    let accent = [255, 200, 60, 245];
    let rgba = render_viewfinder_rgba(w, h, accent);
    assert_eq!(rgba.len(), (w * h * 4) as usize);
    // Center pixel is completely transparent so the viewfinder never blocks vision.
    let center = (((h / 2) * w + (w / 2)) * 4) as usize;
    assert_eq!(&rgba[center..center + 4], &[0, 0, 0, 0]);
    // Top-left bracket pixel uses the accent color.
    let corner = ((5 * w + 5) * 4) as usize;
    assert_eq!(&rgba[corner..corner + 4], &accent);
}
