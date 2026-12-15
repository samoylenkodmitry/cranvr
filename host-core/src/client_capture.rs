//! Receives non-ADB capture files streamed from the connected headset over cranvr's encrypted TCP
//! control channel (`ClientMsg::ClientCapture`):
//! - Consent-gated screen-share screenshots and videos (`CaptureOrigin::ScreenShare`)
//! - Native device screenshots and recordings synced from `MediaStore` (`CaptureOrigin::LibrarySync`)
//!
//! Files stream directly to bounded `.part` files on disk so multi-hundred-MB recordings never sit
//! in RAM. Incomplete transfers are removed cleanly when a link drops.

use crate::cutout::{free_output_path, local_timestamp, movies_dir, screenshots_dir};
use cranvr_proto::message::{CaptureKind, CaptureOrigin, ClientCaptureEvent};
use log::{info, warn};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// Upper bound for any single transferred file (4 GiB).
const MAX_TRANSFER_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Maximum concurrent transfers accepted from one session.
const MAX_INFLIGHT_TRANSFERS: usize = 4;

/// High-level event produced by [`ClientCaptureReceiver::on_event`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureNotice {
    State {
        recording: bool,
        capturing: bool,
        finalizing: bool,
    },
    SyncStatus {
        enabled: bool,
        permitted: bool,
        blocked: bool,
    },
    Error {
        kind: CaptureKind,
        origin: CaptureOrigin,
        message: String,
    },
    Saved {
        kind: CaptureKind,
        origin: CaptureOrigin,
        path: PathBuf,
        started_at_client_ns: u64,
    },
    ScreenShareVideoReady {
        path: PathBuf,
        started_at_client_ns: u64,
    },
}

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

/// Per-session receiver for [`cranvr_proto::message::ClientMsg::ClientCapture`] events.
pub struct ClientCaptureReceiver {
    screenshots_override: Option<PathBuf>,
    movies_override: Option<PathBuf>,
    transfers: Mutex<HashMap<u32, ActiveTransfer>>,
}

impl Default for ClientCaptureReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientCaptureReceiver {
    /// Creates a receiver that saves files to the default or environment-configured directories.
    pub fn new() -> Self {
        Self {
            screenshots_override: None,
            movies_override: None,
            transfers: Mutex::new(HashMap::new()),
        }
    }

    /// Creates a receiver that saves files under explicit `screenshots` and `movies` directories.
    pub fn with_dirs(screenshots: PathBuf, movies: PathBuf) -> Self {
        Self {
            screenshots_override: Some(screenshots),
            movies_override: Some(movies),
            transfers: Mutex::new(HashMap::new()),
        }
    }

    /// Applies one incoming headset capture event and returns any resulting host notice.
    pub fn on_event(&self, event: ClientCaptureEvent) -> Option<CaptureNotice> {
        match event {
            ClientCaptureEvent::State {
                recording,
                capturing,
                finalizing,
            } => Some(CaptureNotice::State {
                recording,
                capturing,
                finalizing,
            }),
            ClientCaptureEvent::SyncStatus {
                enabled,
                permitted,
                blocked,
            } => Some(CaptureNotice::SyncStatus {
                enabled,
                permitted,
                blocked,
            }),
            ClientCaptureEvent::Error {
                kind,
                origin,
                message,
            } => {
                warn!("Client capture error ({kind:?}/{origin:?}): {message}");
                Some(CaptureNotice::Error {
                    kind,
                    origin,
                    message,
                })
            }
            ClientCaptureEvent::FileStart {
                transfer_id,
                kind,
                origin,
                name,
                total_bytes,
                started_at_client_ns,
            } => {
                self.start_transfer(
                    transfer_id,
                    kind,
                    origin,
                    &name,
                    total_bytes,
                    started_at_client_ns,
                );
                None
            }
            ClientCaptureEvent::FileChunk { transfer_id, data } => {
                self.append_chunk(transfer_id, &data);
                None
            }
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
        let (dir, prefix, ext) = self.destination_spec(kind, origin, raw_name);
        if let Err(e) = fs::create_dir_all(&dir) {
            warn!(
                "Client capture transfer {transfer_id}: could not create {}: {e}",
                dir.display()
            );
            return;
        }
        let final_path = free_output_path(&dir, prefix, &local_timestamp(), ext);
        let file_name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("cranvr-capture");
        let part_path = dir.join(format!(".{file_name}.part"));
        let file = match File::create(&part_path) {
            Ok(f) => f,
            Err(e) => {
                warn!(
                    "Client capture transfer {transfer_id}: could not open {}: {e}",
                    part_path.display()
                );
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

    fn finish_transfer(&self, transfer_id: u32) -> Option<CaptureNotice> {
        let mut xfer = self.transfers.lock().unwrap().remove(&transfer_id)?;
        if let Err(e) = xfer.file.flush() {
            drop(xfer.file);
            let _ = fs::remove_file(&xfer.part_path);
            warn!("Client capture transfer {transfer_id}: flush failed: {e}");
            return None;
        }
        drop(xfer.file);
        if xfer.received_bytes == 0
            || (xfer.expected_bytes > 0 && xfer.received_bytes != xfer.expected_bytes)
        {
            warn!(
                "Client capture transfer {transfer_id}: size mismatch ({} of {} bytes)",
                xfer.received_bytes, xfer.expected_bytes
            );
            let _ = fs::remove_file(&xfer.part_path);
            return Some(CaptureNotice::Error {
                kind: xfer.kind,
                origin: xfer.origin,
                message: "The headset file transfer was incomplete.".into(),
            });
        }
        if let Err(e) = fs::rename(&xfer.part_path, &xfer.final_path) {
            let _ = fs::remove_file(&xfer.part_path);
            warn!("Client capture transfer {transfer_id}: rename failed: {e}");
            return None;
        }
        info!(
            "Client capture received ({:?}/{:?}): {} ({} KB)",
            xfer.origin,
            xfer.kind,
            xfer.final_path.display(),
            xfer.received_bytes / 1024
        );
        if xfer.kind == CaptureKind::Video && xfer.origin == CaptureOrigin::ScreenShare {
            Some(CaptureNotice::ScreenShareVideoReady {
                path: xfer.final_path,
                started_at_client_ns: xfer.started_at_client_ns,
            })
        } else {
            Some(CaptureNotice::Saved {
                kind: xfer.kind,
                origin: xfer.origin,
                path: xfer.final_path,
                started_at_client_ns: xfer.started_at_client_ns,
            })
        }
    }

    fn destination_spec(
        &self,
        kind: CaptureKind,
        origin: CaptureOrigin,
        raw_name: &str,
    ) -> (PathBuf, &'static str, &'static str) {
        let ext = safe_extension(kind, raw_name);
        let shot_dir = || {
            self.screenshots_override
                .clone()
                .unwrap_or_else(screenshots_dir)
        };
        let movie_dir = || self.movies_override.clone().unwrap_or_else(movies_dir);
        match (kind, origin) {
            (CaptureKind::Screenshot, CaptureOrigin::ScreenShare) => {
                (shot_dir(), "cranvr-headset", ext)
            }
            (CaptureKind::Screenshot, CaptureOrigin::LibrarySync) => {
                (shot_dir(), "cranvr-quest", ext)
            }
            (CaptureKind::Video, CaptureOrigin::ScreenShare) => {
                (movie_dir(), ".cranvr-share-raw", "mp4")
            }
            (CaptureKind::Video, CaptureOrigin::LibrarySync) => (movie_dir(), "cranvr-quest", "mp4"),
        }
    }
}

impl Drop for ClientCaptureReceiver {
    fn drop(&mut self) {
        self.abort_all();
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
