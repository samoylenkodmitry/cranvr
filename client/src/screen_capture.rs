//! Headset-side consent-gated screen sharing capture (`MediaProjection`) backed by
//! `cranpose::services::screen_capture`, streaming screenshots and recordings back to the Mac over
//! cranvr's encrypted TCP control link without USB debugging.

use cranpose::{
    drain_screen_capture_events, screen_capture_changes, screen_capture_supported,
    start_screen_capture_recording, stop_screen_capture_recording, take_screen_capture_screenshot,
    ScreenCaptureConfig, ScreenCaptureEvent, ScreenCaptureKind, ScreenCaptureState,
};
use cranvr_proto::{
    link::ClientLink,
    message::{CaptureKind, CaptureOrigin, ClientCaptureCommand, ClientCaptureEvent, ClientMsg},
};
use std::{
    fs::{self, File},
    io::Read,
    path::Path,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, Mutex, Once, OnceLock,
    },
    thread,
    time::Duration,
};

/// Chunk size for TCP capture file streaming (256 KiB, well under `MAX_TCP_PACKET`).
const CHUNK_BYTES: usize = 256 * 1024;
/// Poll interval for Cranpose screen capture event notifications on the background watcher.
const POLL: Duration = Duration::from_millis(80);

static ACTIVE_LINK: OnceLock<Mutex<Option<Arc<ClientLink>>>> = OnceLock::new();
static NEXT_TRANSFER_ID: AtomicU32 = AtomicU32::new(1);

fn link_slot() -> &'static Mutex<Option<Arc<ClientLink>>> {
    ACTIVE_LINK.get_or_init(|| Mutex::new(None))
}

fn ensure_watcher() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        thread::Builder::new()
            .name("cranvr-screen-capture".into())
            .spawn(watch_events)
            .ok();
    });
}

/// Handles a `TakeScreenshot`, `StartVideo`, or `StopVideo` command from the Mac host.
pub fn on_command(link: &Arc<ClientLink>, command: ClientCaptureCommand) {
    *link_slot().lock().unwrap() = Some(Arc::clone(link));
    ensure_watcher();
    if !screen_capture_supported() {
        let kind = match command {
            ClientCaptureCommand::TakeScreenshot { .. } => CaptureKind::Screenshot,
            _ => CaptureKind::Video,
        };
        send_event(
            link,
            ClientCaptureEvent::Error {
                kind,
                origin: CaptureOrigin::ScreenShare,
                message: "Screen share capture is not supported on this device.".into(),
            },
        );
        return;
    }
    match command {
        ClientCaptureCommand::TakeScreenshot { width, height } => {
            let cfg = ScreenCaptureConfig { width, height, ..Default::default() };
            if let Err(e) = take_screen_capture_screenshot(cfg) {
                send_event(
                    link,
                    ClientCaptureEvent::Error {
                        kind: CaptureKind::Screenshot,
                        origin: CaptureOrigin::ScreenShare,
                        message: e.to_string(),
                    },
                );
            }
        }
        ClientCaptureCommand::StartVideo { width, height, fps, bitrate_bps } => {
            let cfg = ScreenCaptureConfig { width, height, fps, bitrate_bps, capture_audio: true, ..Default::default() };
            if let Err(e) = start_screen_capture_recording(cfg) {
                send_event(
                    link,
                    ClientCaptureEvent::Error {
                        kind: CaptureKind::Video,
                        origin: CaptureOrigin::ScreenShare,
                        message: e.to_string(),
                    },
                );
            }
        }
        ClientCaptureCommand::StopVideo => {
            if let Err(e) = stop_screen_capture_recording() {
                send_event(
                    link,
                    ClientCaptureEvent::Error {
                        kind: CaptureKind::Video,
                        origin: CaptureOrigin::ScreenShare,
                        message: e.to_string(),
                    },
                );
            }
        }
        ClientCaptureCommand::SetAutoSync(_) => {}
    }
}

/// Drops the session link reference when the headset disconnects from the Mac.
pub fn on_disconnect() {
    if let Some(slot) = ACTIVE_LINK.get() {
        *slot.lock().unwrap() = None;
    }
}

fn watch_events() {
    let mut seen = screen_capture_changes();
    loop {
        thread::sleep(POLL);
        let now = screen_capture_changes();
        if now == seen {
            continue;
        }
        seen = now;
        for event in drain_screen_capture_events() {
            handle_event(event);
        }
    }
}

fn handle_event(event: ScreenCaptureEvent) {
    let Some(link) = link_slot().lock().unwrap().clone() else {
        // Still clean up any orphaned cache artifact if the link dropped mid-capture.
        match event {
            ScreenCaptureEvent::ScreenshotReady { path }
            | ScreenCaptureEvent::RecordingReady { path, .. } => {
                let _ = fs::remove_file(&path);
            }
            _ => {}
        }
        return;
    };
    match event {
        ScreenCaptureEvent::StateChanged(state) => {
            let (recording, capturing, finalizing) = match state {
                ScreenCaptureState::Idle => (false, false, false),
                ScreenCaptureState::RequestingPermission => (false, false, false),
                ScreenCaptureState::CapturingScreenshot => (false, true, false),
                ScreenCaptureState::Recording => (true, false, false),
                ScreenCaptureState::Finalizing => (false, false, true),
            };
            send_event(&link, ClientCaptureEvent::State { recording, capturing, finalizing });
        }
        ScreenCaptureEvent::ScreenshotReady { path } => {
            stream_temp_file(&link, Path::new(&path), CaptureKind::Screenshot, 0);
        }
        ScreenCaptureEvent::RecordingReady { path, started_at_ns, .. } => {
            stream_temp_file(&link, Path::new(&path), CaptureKind::Video, started_at_ns);
        }
        ScreenCaptureEvent::Failed { kind, reason } => {
            send_event(
                &link,
                ClientCaptureEvent::Error {
                    kind: map_kind(kind),
                    origin: CaptureOrigin::ScreenShare,
                    message: reason,
                },
            );
        }
    }
}

fn stream_temp_file(link: &Arc<ClientLink>, path: &Path, kind: CaptureKind, started_at_client_ns: u64) {
    let result = send_file(link, path, kind, started_at_client_ns);
    let _ = fs::remove_file(path);
    if let Err(message) = result {
        log::warn!("screen capture transfer failed: {message}");
        send_event(
            link,
            ClientCaptureEvent::Error { kind, origin: CaptureOrigin::ScreenShare, message },
        );
    }
}

fn send_file(
    link: &Arc<ClientLink>,
    path: &Path,
    kind: CaptureKind,
    started_at_client_ns: u64,
) -> Result<(), String> {
    let total_bytes = fs::metadata(path).map_err(|e| format!("capture file missing: {e}"))?.len();
    if total_bytes == 0 {
        return Err("Capture file is empty.".into());
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(match kind {
            CaptureKind::Screenshot => "shot.png",
            CaptureKind::Video => "recording.mp4",
        })
        .to_owned();
    let transfer_id = NEXT_TRANSFER_ID.fetch_add(1, Ordering::Relaxed);
    let mut file = File::open(path).map_err(|e| format!("could not open capture file: {e}"))?;
    link.duplex
        .send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::FileStart {
            transfer_id,
            kind,
            origin: CaptureOrigin::ScreenShare,
            name,
            total_bytes,
            started_at_client_ns,
        }))
        .map_err(|e| format!("send start failed: {e}"))?;

    let mut buf = vec![0u8; CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("read capture file: {e}"))?;
        if n == 0 {
            break;
        }
        link.duplex
            .send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::FileChunk {
                transfer_id,
                data: buf[..n].to_vec(),
            }))
            .map_err(|e| format!("send chunk failed: {e}"))?;
    }
    link.duplex
        .send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::FileEnd { transfer_id }))
        .map_err(|e| format!("send end failed: {e}"))?;
    Ok(())
}

fn send_event(link: &Arc<ClientLink>, event: ClientCaptureEvent) {
    if let Err(e) = link.duplex.send_control(&ClientMsg::ClientCapture(event)) {
        log::warn!("screen capture event send failed: {e}");
    }
}

fn map_kind(kind: ScreenCaptureKind) -> CaptureKind {
    match kind {
        ScreenCaptureKind::Screenshot => CaptureKind::Screenshot,
        ScreenCaptureKind::Video => CaptureKind::Video,
    }
}
