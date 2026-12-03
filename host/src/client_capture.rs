//! Receives non-ADB capture files streamed from the connected headset over cranvr's encrypted TCP
//! control channel (`ClientMsg::ClientCapture`):
//! - Consent-gated screen-share screenshots and videos (`CaptureOrigin::ScreenShare`)
//! - Native device screenshots and recordings synced from `MediaStore` (`CaptureOrigin::LibrarySync`)
//!
//! Files stream directly to bounded `.part` files on disk so multi-hundred-MB recordings never sit
//! in RAM, and incomplete transfers are removed cleanly if the link drops.

use crate::status;
use cranvr_proto::message::{CaptureKind, CaptureOrigin, ClientCaptureEvent};
use log::{info, warn};
use serde_json::json;
use std::{
    collections::HashMap,
    env,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

/// Upper bound for any single transferred file (4 GiB).
const MAX_TRANSFER_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Maximum concurrent transfers accepted from one session.
const MAX_INFLIGHT_TRANSFERS: usize = 4;

struct ActiveTransfer {
    kind: CaptureKind,
    origin: CaptureOrigin,
    part_path: PathBuf,
    final_path: PathBuf,
    file: File,
    expected_bytes: u64,
    received_bytes: u64,
    started_at_client_ns: u64,
}

/// Per-session receiver for [`ClientMsg::ClientCapture`] events.
#[derive(Default)]
pub struct ClientCaptureReceiver {
    transfers: Mutex<HashMap<u32, ActiveTransfer>>,
}

impl ClientCaptureReceiver {
    pub fn on_event(&self, event: ClientCaptureEvent) {
        match event {
            ClientCaptureEvent::State { recording, capturing, finalizing } => {
                status::emit(json!({
                    "type": "client_capture",
                    "event": "state",
                    "recording": recording,
                    "capturing": capturing,
                    "finalizing": finalizing,
                }));
            }
            ClientCaptureEvent::SyncStatus { enabled, permitted, blocked } => {
                status::emit(json!({
                    "type": "client_capture",
                    "event": "sync_status",
                    "enabled": enabled,
                    "permitted": permitted,
                    "blocked": blocked,
                }));
            }
            ClientCaptureEvent::Error { kind, origin, message } => {
                warn!("Client capture error ({kind:?}/{origin:?}): {message}");
                status::emit(json!({
                    "type": "client_capture",
                    "event": "error",
                    "kind": kind_str(kind),
                    "origin": origin_str(origin),
                    "message": message,
                }));
            }
            ClientCaptureEvent::FileStart {
                transfer_id,
                kind,
                origin,
                name,
                total_bytes,
                started_at_client_ns,
            } => self.start_transfer(transfer_id, kind, origin, &name, total_bytes, started_at_client_ns),
            ClientCaptureEvent::FileChunk { transfer_id, data } => self.append_chunk(transfer_id, &data),
            ClientCaptureEvent::FileEnd { transfer_id } => self.finish_transfer(transfer_id),
        }
    }

    /// Removes any partial files left open when a headset disconnects mid-transfer.
    pub fn abort_all(&self) {
        let abandoned = std::mem::take(&mut *self.transfers.lock().unwrap());
        for (_, xfer) in abandoned {
            drop(xfer.file);
            let _ = fs::remove_file(&xfer.part_path);
        }
    }

    fn start_transfer(
        &self,
        transfer_id: u32,
        kind: CaptureKind,
        origin: CaptureOrigin,
        raw_name: &str,
        total_bytes: u64,
        started_at_client_ns: u64,
    ) {
        if total_bytes == 0 || total_bytes > MAX_TRANSFER_BYTES {
            warn!("Client capture transfer {transfer_id}: refused size {total_bytes}");
            return;
        }
        let mut map = self.transfers.lock().unwrap();
        if map.len() >= MAX_INFLIGHT_TRANSFERS && !map.contains_key(&transfer_id) {
            warn!("Client capture transfer {transfer_id}: too many in-flight transfers");
            return;
        }
        let (dir, prefix, ext) = destination_spec(kind, origin, raw_name);
        if let Err(e) = fs::create_dir_all(&dir) {
            warn!("Client capture transfer {transfer_id}: could not create {}: {e}", dir.display());
            return;
        }
        let final_path = free_output_path(&dir, prefix, &local_stamp(), ext);
        let file_name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("cranvr-capture");
        let part_path = dir.join(format!(".{file_name}.part"));
        let file = match File::create(&part_path) {
            Ok(f) => f,
            Err(e) => {
                warn!("Client capture transfer {transfer_id}: could not open {}: {e}", part_path.display());
                return;
            }
        };
        if let Some(old) = map.insert(
            transfer_id,
            ActiveTransfer {
                kind,
                origin,
                part_path,
                final_path,
                file,
                expected_bytes: total_bytes,
                received_bytes: 0,
                started_at_client_ns,
            },
        ) {
            drop(old.file);
            let _ = fs::remove_file(&old.part_path);
        }
    }

    fn append_chunk(&self, transfer_id: u32, data: &[u8]) {
        let mut map = self.transfers.lock().unwrap();
        let Some(xfer) = map.get_mut(&transfer_id) else {
            return;
        };
        let next = xfer.received_bytes.saturating_add(data.len() as u64);
        if next > MAX_TRANSFER_BYTES {
            if let Some(bad) = map.remove(&transfer_id) {
                drop(bad.file);
                let _ = fs::remove_file(&bad.part_path);
            }
            return;
        }
        if let Err(e) = xfer.file.write_all(data) {
            warn!("Client capture transfer {transfer_id}: write failed: {e}");
            if let Some(bad) = map.remove(&transfer_id) {
                drop(bad.file);
                let _ = fs::remove_file(&bad.part_path);
            }
            return;
        }
        xfer.received_bytes = next;
    }

    fn finish_transfer(&self, transfer_id: u32) {
        let Some(mut xfer) = self.transfers.lock().unwrap().remove(&transfer_id) else {
            return;
        };
        if let Err(e) = xfer.file.flush() {
            drop(xfer.file);
            let _ = fs::remove_file(&xfer.part_path);
            warn!("Client capture transfer {transfer_id}: flush failed: {e}");
            return;
        }
        drop(xfer.file);
        if xfer.received_bytes == 0 || (xfer.expected_bytes > 0 && xfer.received_bytes != xfer.expected_bytes) {
            warn!(
                "Client capture transfer {transfer_id}: size mismatch ({} of {} bytes)",
                xfer.received_bytes, xfer.expected_bytes
            );
            let _ = fs::remove_file(&xfer.part_path);
            status::emit(json!({
                "type": "client_capture",
                "event": "error",
                "kind": kind_str(xfer.kind),
                "origin": origin_str(xfer.origin),
                "message": "The headset file transfer was incomplete.",
            }));
            return;
        }
        if let Err(e) = fs::rename(&xfer.part_path, &xfer.final_path) {
            let _ = fs::remove_file(&xfer.part_path);
            warn!("Client capture transfer {transfer_id}: rename failed: {e}");
            return;
        }
        info!(
            "Client capture received ({:?}/{:?}): {} ({} KB)",
            xfer.origin,
            xfer.kind,
            xfer.final_path.display(),
            xfer.received_bytes / 1024
        );
        let event = match (xfer.kind, xfer.origin) {
            (CaptureKind::Video, CaptureOrigin::ScreenShare) => "video_ready",
            _ => "saved",
        };
        status::emit(json!({
            "type": "client_capture",
            "event": event,
            "kind": kind_str(xfer.kind),
            "origin": origin_str(xfer.origin),
            "path": xfer.final_path.to_string_lossy(),
            "started_at_client_ns": xfer.started_at_client_ns,
        }));
    }
}

impl Drop for ClientCaptureReceiver {
    fn drop(&mut self) {
        self.abort_all();
    }
}

fn destination_spec(kind: CaptureKind, origin: CaptureOrigin, raw_name: &str) -> (PathBuf, &'static str, &'static str) {
    let ext = safe_extension(kind, raw_name);
    match (kind, origin) {
        (CaptureKind::Screenshot, CaptureOrigin::ScreenShare) => (screenshots_dir(), "cranvr-headset", ext),
        (CaptureKind::Screenshot, CaptureOrigin::LibrarySync) => (screenshots_dir(), "cranvr-quest", ext),
        (CaptureKind::Video, CaptureOrigin::ScreenShare) => (movies_dir(), ".cranvr-share-raw", "mp4"),
        (CaptureKind::Video, CaptureOrigin::LibrarySync) => (movies_dir(), "cranvr-quest", "mp4"),
    }
}

fn safe_extension(kind: CaptureKind, raw_name: &str) -> &'static str {
    let ext = Path::new(raw_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match kind {
        CaptureKind::Screenshot => match ext.as_deref() {
            Some("jpg" | "jpeg") => "jpg",
            _ => "png",
        },
        CaptureKind::Video => "mp4",
    }
}

fn screenshots_dir() -> PathBuf {
    env::var_os("CRANVR_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join("Pictures/cranvr"))
}

fn movies_dir() -> PathBuf {
    env::var_os("CRANVR_RECORDINGS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join("Movies/cranvr"))
}

fn free_output_path(dir: &Path, prefix: &str, stamp: &str, ext: &str) -> PathBuf {
    let base = dir.join(format!("{prefix}-{stamp}.{ext}"));
    if !base.exists() {
        return base;
    }
    for n in 2..1000u32 {
        let next = dir.join(format!("{prefix}-{stamp}-{n}.{ext}"));
        if !next.exists() {
            return next;
        }
    }
    base
}

fn local_stamp() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if ok {
        format!(
            "{:04}-{:02}-{:02}-{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    } else {
        format!("{secs}")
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
