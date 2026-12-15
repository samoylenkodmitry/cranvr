//! Mac host adapter over [`cranvr_host_core::ClientCaptureReceiver`] that emits JSON status lines
//! to the macOS app.

use crate::status;
use cranvr_host_core::client_capture::{
    CaptureNotice, ClientCaptureReceiver as CoreReceiver,
};
use cranvr_proto::message::{CaptureKind, CaptureOrigin, ClientCaptureEvent};
use serde_json::json;

/// Per-session receiver for [`cranvr_proto::message::ClientMsg::ClientCapture`] events.
#[derive(Default)]
pub struct ClientCaptureReceiver {
    inner: CoreReceiver,
}

impl ClientCaptureReceiver {
    pub fn on_event(&self, event: ClientCaptureEvent) {
        let Some(notice) = self.inner.on_event(event) else {
            return;
        };
        match notice {
            CaptureNotice::State {
                recording,
                capturing,
                finalizing,
            } => {
                status::emit(json!({
                    "type": "client_capture",
                    "event": "state",
                    "recording": recording,
                    "capturing": capturing,
                    "finalizing": finalizing,
                }));
            }
            CaptureNotice::SyncStatus {
                enabled,
                permitted,
                blocked,
            } => {
                status::emit(json!({
                    "type": "client_capture",
                    "event": "sync_status",
                    "enabled": enabled,
                    "permitted": permitted,
                    "blocked": blocked,
                }));
            }
            CaptureNotice::Error {
                kind,
                origin,
                message,
            } => {
                status::emit(json!({
                    "type": "client_capture",
                    "event": "error",
                    "kind": kind_str(kind),
                    "origin": origin_str(origin),
                    "message": message,
                }));
            }
            CaptureNotice::ScreenShareVideoReady {
                path,
                started_at_client_ns,
            } => {
                status::emit(json!({
                    "type": "client_capture",
                    "event": "video_ready",
                    "kind": "video",
                    "origin": "screen_share",
                    "path": path.to_string_lossy(),
                    "started_at_client_ns": started_at_client_ns,
                }));
            }
            CaptureNotice::Saved {
                kind,
                origin,
                path,
                started_at_client_ns,
            } => {
                status::emit(json!({
                    "type": "client_capture",
                    "event": "saved",
                    "kind": kind_str(kind),
                    "origin": origin_str(origin),
                    "path": path.to_string_lossy(),
                    "started_at_client_ns": started_at_client_ns,
                }));
            }
        }
    }

    /// Removes any partial files left open when a headset disconnects mid-transfer.
    pub fn abort_all(&self) {
        self.inner.abort_all();
    }
}

fn kind_str(kind: CaptureKind) -> &'static str {
    match kind {
        CaptureKind::Screenshot => "screenshot",
        CaptureKind::Video => "video",
    }
}

fn origin_str(origin: CaptureOrigin) -> &'static str {
    match origin {
        CaptureOrigin::ScreenShare => "screen_share",
        CaptureOrigin::LibrarySync => "library_sync",
    }
}
