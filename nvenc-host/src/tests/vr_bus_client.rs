use super::*;

fn base_session() -> SessionState {
    SessionState {
        connected: true,
        focus: true,
        eye_w: 1680,
        eye_h: 1760,
        fps: 90,
        codec: Codec::Hevc,
        max_bitrate_mbps: 100,
    }
}

#[test]
fn bitrate_and_focus_changes_keep_session_attached() {
    let base = base_session();
    assert!(!session_geometry_changed(
        base,
        SessionState {
            max_bitrate_mbps: 60,
            ..base
        }
    ));
    assert!(!session_geometry_changed(
        base,
        SessionState {
            focus: false,
            max_bitrate_mbps: 140,
            ..base
        }
    ));
    assert!(session_geometry_changed(
        base,
        SessionState {
            codec: Codec::H264,
            ..base
        }
    ));
    assert!(session_geometry_changed(
        base,
        SessionState {
            eye_w: 1920,
            ..base
        }
    ));
    assert!(session_geometry_changed(
        base,
        SessionState {
            fps: 120,
            ..base
        }
    ));
    assert!(session_geometry_changed(
        base,
        SessionState {
            connected: false,
            ..base
        }
    ));
}
