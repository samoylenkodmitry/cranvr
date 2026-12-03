//! Automatic syncing of native headset screenshots and recordings (`Meta+Trigger`) from Android
//! `MediaStore` to the Mac over cranvr's encrypted TCP link, without USB debugging.
//!
//! Powered by `cranpose::services::media_captures`. Only syncs completed files (`IS_PENDING = 0`)
//! modified after auto-sync was enabled in the current session, and waits for two consecutive polls
//! with the same file size before streaming so partially-written recordings are never sent early.

use cranpose::{
    list_media_captures, media_captures_permission, read_media_capture_chunk,
    request_media_captures_permission, MediaCaptureEntry, MediaCaptureKind, MediaCapturePermission,
};
use cranvr_proto::{
    link::ClientLink,
    message::{CaptureKind, CaptureOrigin, ClientCaptureEvent, ClientMsg},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex, Once, OnceLock,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const CHUNK_BYTES: usize = 256 * 1024;
const POLL_INTERVAL: Duration = Duration::from_secs(3);
const IDLE_SLEEP: Duration = Duration::from_millis(250);

struct SyncState {
    link: Option<Arc<ClientLink>>,
    since_secs: u64,
    prompted: bool,
    last_status: Option<(bool, bool, bool)>,
    /// Tracks `(size_bytes, stable_polls)` for unseen entries.
    observed: HashMap<String, (u64, u32)>,
    synced: HashSet<String>,
}

impl Default for SyncState {
    fn default() -> Self {
        Self {
            link: None,
            since_secs: now_unix_secs(),
            prompted: false,
            last_status: None,
            observed: HashMap::new(),
            synced: HashSet::new(),
        }
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static STATE: OnceLock<Mutex<SyncState>> = OnceLock::new();
static NEXT_TRANSFER_ID: AtomicU32 = AtomicU32::new(100_000);

fn state_slot() -> &'static Mutex<SyncState> {
    STATE.get_or_init(|| Mutex::new(SyncState::default()))
}

fn ensure_worker() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        thread::Builder::new()
            .name("cranvr-media-sync".into())
            .spawn(sync_loop)
            .ok();
    });
}

/// Enables or disables native capture auto-sync for the current host session.
pub fn set_enabled(link: &Arc<ClientLink>, enabled: bool) {
    ensure_worker();
    let was_enabled = ENABLED.swap(enabled, Ordering::AcqRel);
    let mut state = state_slot().lock().unwrap();
    state.link = Some(Arc::clone(link));
    if enabled && !was_enabled {
        // Only sync new captures created from the moment auto-sync is turned on (with a 2 s margin).
        state.since_secs = now_unix_secs().saturating_sub(2);
        state.prompted = false;
        state.observed.clear();
    }
    state.last_status = None;
    let perm = media_captures_permission();
    if enabled && matches!(perm, MediaCapturePermission::NotAsked | MediaCapturePermission::Denied) {
        state.prompted = true;
        request_media_captures_permission();
    }
    let status = (
        enabled,
        perm == MediaCapturePermission::Granted,
        perm == MediaCapturePermission::Blocked,
    );
    state.last_status = Some(status);
    drop(state);
    let _ = link.duplex.send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::SyncStatus {
        enabled: status.0,
        permitted: status.1,
        blocked: status.2,
    }));
}

/// Clears the active link reference when the headset disconnects.
pub fn on_disconnect() {
    ENABLED.store(false, Ordering::Release);
    if let Some(slot) = STATE.get() {
        let mut state = slot.lock().unwrap();
        state.link = None;
        state.last_status = None;
        state.observed.clear();
    }
}

fn sync_loop() {
    loop {
        if !ENABLED.load(Ordering::Acquire) {
            thread::sleep(IDLE_SLEEP);
            continue;
        }
        let link = state_slot().lock().unwrap().link.clone();
        let Some(link) = link else {
            thread::sleep(IDLE_SLEEP);
            continue;
        };
        let perm = media_captures_permission();
        let status = (
            true,
            perm == MediaCapturePermission::Granted,
            perm == MediaCapturePermission::Blocked,
        );
        let (send_status, ask_perm) = {
            let mut state = state_slot().lock().unwrap();
            let send_status = if state.last_status != Some(status) {
                state.last_status = Some(status);
                true
            } else {
                false
            };
            let ask_perm = if perm == MediaCapturePermission::NotAsked && !state.prompted {
                state.prompted = true;
                true
            } else {
                false
            };
            (send_status, ask_perm)
        };
        if send_status {
            let _ = link.duplex.send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::SyncStatus {
                enabled: status.0,
                permitted: status.1,
                blocked: status.2,
            }));
        }
        if ask_perm {
            request_media_captures_permission();
        }
        if perm == MediaCapturePermission::Granted {
            poll_once(&link);
        }
        // Sleep in small slices so disabling/disconnecting reacts immediately.
        let slices = (POLL_INTERVAL.as_millis() / IDLE_SLEEP.as_millis()).max(1);
        for _ in 0..slices {
            if !ENABLED.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(IDLE_SLEEP);
        }
    }
}

fn poll_once(link: &Arc<ClientLink>) {
    let since = state_slot().lock().unwrap().since_secs;
    let entries = match list_media_captures(since) {
        Ok(list) => list,
        Err(e) => {
            log::warn!("media sync list failed: {e}");
            return;
        }
    };
    let ready: Vec<MediaCaptureEntry> = {
        let mut state = state_slot().lock().unwrap();
        let mut ready = Vec::new();
        for entry in entries {
            if entry.size_bytes == 0 || !is_capture_folder(&entry.relative_path) || state.synced.contains(&entry.id) {
                continue;
            }
            let polls = match state.observed.get(&entry.id) {
                Some(&(prev_size, count)) if prev_size == entry.size_bytes => count.saturating_add(1),
                _ => 1,
            };
            state.observed.insert(entry.id.clone(), (entry.size_bytes, polls));
            // Require two consecutive polls with identical size so in-progress writes finish cleanly.
            if polls >= 2 {
                ready.push(entry);
            }
        }
        ready
    };
    for entry in ready {
        if !ENABLED.load(Ordering::Acquire) {
            break;
        }
        match stream_entry(link, &entry) {
            Ok(()) => {
                let mut state = state_slot().lock().unwrap();
                state.synced.insert(entry.id.clone());
                state.observed.remove(&entry.id);
                log::info!("media sync: transferred {} ({} bytes)", entry.name, entry.size_bytes);
            }
            Err(e) => {
                log::warn!("media sync: transfer of {} failed: {e}", entry.name);
                let _ = link.duplex.send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::Error {
                    kind: map_kind(entry.kind),
                    origin: CaptureOrigin::LibrarySync,
                    message: e,
                }));
            }
        }
    }
}

fn stream_entry(link: &Arc<ClientLink>, entry: &MediaCaptureEntry) -> Result<(), String> {
    let transfer_id = NEXT_TRANSFER_ID.fetch_add(1, Ordering::Relaxed);
    let kind = map_kind(entry.kind);
    link.duplex
        .send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::FileStart {
            transfer_id,
            kind,
            origin: CaptureOrigin::LibrarySync,
            name: entry.name.clone(),
            total_bytes: entry.size_bytes,
            started_at_client_ns: 0,
        }))
        .map_err(|e| format!("send start failed: {e}"))?;

    let mut offset = 0u64;
    while offset < entry.size_bytes {
        let chunk = read_media_capture_chunk(&entry.id, entry.kind, offset, CHUNK_BYTES)
            .map_err(|e| format!("read capture chunk failed: {e}"))?;
        if chunk.is_empty() {
            break;
        }
        offset = offset.saturating_add(chunk.len() as u64);
        link.duplex
            .send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::FileChunk {
                transfer_id,
                data: chunk,
            }))
            .map_err(|e| format!("send chunk failed: {e}"))?;
    }
    link.duplex
        .send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::FileEnd { transfer_id }))
        .map_err(|e| format!("send end failed: {e}"))?;
    Ok(())
}

/// Whether `relative_path` belongs to the headset or phone's system screenshot/recording folders.
pub fn is_capture_folder(relative_path: &str) -> bool {
    let lower = relative_path.to_ascii_lowercase().replace('\\', "/");
    lower.contains("oculus/screenshots")
        || lower.contains("oculus/videoshots")
        || lower.contains("pictures/screenshots")
        || lower.contains("dcim/screenshots")
        || lower.contains("movies/screenrecordings")
        || lower.contains("dcim/screenrecordings")
}

fn map_kind(kind: MediaCaptureKind) -> CaptureKind {
    match kind {
        MediaCaptureKind::Screenshot => CaptureKind::Screenshot,
        MediaCaptureKind::Video => CaptureKind::Video,
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
#[path = "tests/media_sync.rs"]
mod tests;
