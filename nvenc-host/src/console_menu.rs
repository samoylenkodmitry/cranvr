//! Builds the headset console menu (`HostMsg::Menu`, `HostMsg::MenuStatus`) and dispatches
//! incoming console actions (`ClientMsg::Console`) for `cranvr-nvenc-host`.

use crate::capture_controller::CaptureController;
use crate::desktop_backend::DesktopBackend;
use crate::desktop_stream::DesktopSession;
use cranvr_common::menu::{Page, Request};
use cranvr_host_core::{parse_crop_subject, CaptureSource};
use cranvr_proto::{link::HostLink, message::HostMsg};
use serde_json::{json, Value};

/// Live stream telemetry serialized into `HostMsg::MenuStatus`.
#[derive(Clone, Debug, Default)]
pub struct ConsoleStatus {
    pub refresh: f32,
    pub fps: f32,
    pub game_fps: f32,
    pub latency_ms: Option<f32>,
    pub mbps: Option<f32>,
    pub mbps_set: Option<f32>,
    pub game: Option<String>,
}

impl ConsoleStatus {
    /// Serializes this telemetry into the JSON format parsed by `cranvr-client`.
    pub fn to_json(&self) -> String {
        json!({
            "refresh": self.refresh,
            "fps": self.fps,
            "game_fps": self.game_fps,
            "latency_ms": self.latency_ms,
            "mbps": self.mbps,
            "mbps_set": self.mbps_set,
            "game": self.game,
        })
        .to_string()
    }
}

/// Builds the full `HostMsg::Menu` JSON payload including any host catalog pages and the standard
/// Record page understood by the headset hand menu.
pub fn build_menu_json(
    backend: Option<&dyn DesktopBackend>,
    capture: &CaptureController,
    notice: Option<&str>,
) -> String {
    let mut pages = backend
        .map(DesktopBackend::catalog_pages)
        .unwrap_or_default();
    pages.push(record_page(capture));
    json!({
        "pages": pages,
        "notice": notice,
        "controls": cranvr_common::controls::Controls::default(),
    })
    .to_string()
}

/// Sends the refreshed `HostMsg::Menu` payload to the headset.
pub fn send_menu(
    link: &HostLink,
    backend: Option<&dyn DesktopBackend>,
    capture: &CaptureController,
    notice: Option<&str>,
) {
    let payload = build_menu_json(backend, capture, notice);
    let _ = link.duplex.send_control(&HostMsg::Menu(payload));
}

/// Sends `HostMsg::MenuStatus` to the headset.
pub fn send_menu_status(link: &HostLink, status: &ConsoleStatus) {
    let _ = link
        .duplex
        .send_control(&HostMsg::MenuStatus(status.to_json()));
}

/// Dispatches one incoming `ClientMsg::Console` JSON request.
///
/// Returns `Some(stream)` when the caller should force an immediate keyframe on that stream.
pub fn handle_console_request(
    link: &HostLink,
    raw: &str,
    backend: Option<&dyn DesktopBackend>,
    desktop: Option<&DesktopSession>,
    capture: &CaptureController,
    game_runs: bool,
) -> Option<u8> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return None;
    };
    let req = Request::from_json(&val)?;
    let mut notice: Option<String> = None;
    let mut keyframe_stream: Option<u8> = None;

    match req {
        Request::Run { id, subject } => match id.as_str() {
            "recording.toggle" => {
                let desktop_active = desktop.is_some_and(DesktopSession::any_display_active);
                keyframe_stream = capture.toggle_recording(game_runs, desktop_active);
            }
            "recording.crop" => {
                if let Some((stream, bounds_uv)) = parse_crop_subject(subject.as_deref()) {
                    capture.start_crop_recording(stream, bounds_uv);
                } else {
                    notice = Some("Could not read display crop bounds.".into());
                }
            }
            "screenshot.take" => {
                let latest = desktop.and_then(DesktopSession::latest_display_frame);
                capture.take_screenshot(latest.as_ref());
            }
            other => {
                if let Some(b) = backend {
                    match b.run_action(other, subject.as_deref()) {
                        Ok(msg) => notice = msg,
                        Err(err) => notice = Some(err),
                    }
                }
            }
        },
        Request::Set { id, value, .. } => match id.as_str() {
            "capture_source" => {
                if let Some(source) = CaptureSource::from_key(&value) {
                    capture.set_capture_source(source);
                }
            }
            "sync_headset_captures" => {
                let on = matches!(value.as_str(), "on" | "true" | "1");
                capture.set_sync_headset_captures(on);
            }
            _ => {}
        },
    }

    send_menu(link, backend, capture, notice.as_deref());
    keyframe_stream
}

fn record_page(capture: &CaptureController) -> Page {
    cranvr_host_core::build_record_page(&cranvr_host_core::RecordPageState {
        recording_running: capture.is_tap_active(),
        capture_source: capture.capture_source(),
        sync_headset_captures: capture.sync_headset_captures(),
        storage_detail: String::new(),
        footer_note: String::from(
            "Automatic captures what your eyes see in the headset when supported; Host mode records zero-reencode hardware HEVC.",
        ),
    })
}
