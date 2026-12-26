//! ScreenCaptureKit helpers for the host, delegated to `cranvr-mac-desktop`.

pub use cranvr_mac_desktop::capture::{
    capture_still_bgra, describe_error as describe, is_already_stopped, start_stream as start,
    wait_for_display as display, SendBox,
};
