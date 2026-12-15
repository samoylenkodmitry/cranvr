//! Unified screenshot, video recording, crop recording, headset screen-share and native Quest
//! capture sync controller for `cranvr-nvenc-host`.
//!
//! When a host-direct recording matches an already-active encoded stream (stream `0` while a VR
//! game runs, or stream `1` for the host desktop), this controller tees the live Annex-B bitstream
//! directly into [`Mp4Muxer`] with zero extra GPU encoding.

use crate::annex_b::CodecKind;
use crate::desktop_backend::{DesktopBackend, DesktopEncoderConfig, DesktopFrame};
use crate::nvenc_client::NvencCodec;
use cranvr_host_core::{
    crop_rect_for_capture, free_output_path, local_timestamp, save_packed_png, CaptureNotice,
    CaptureSource, ClientCaptureReceiver, Mp4Muxer, Mp4VideoCodec,
};
use cranvr_proto::{
    clock::now_ns,
    link::HostLink,
    message::{
        CaptureKind, CaptureOrigin, ClientCaptureCommand, ClientCaptureEvent, HostMsg, Recording,
        Screenshot, DESKTOP_STREAM,
    },
};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const SCREEN_SHARE_WIDTH: u32 = 1920;
const SCREEN_SHARE_HEIGHT: u32 = 1080;
const SCREEN_SHARE_FPS: u32 = 60;
const SCREEN_SHARE_BITRATE_BPS: u32 = 16_000_000;
const CROP_RECORD_FPS: u32 = 30;
const CROP_RECORD_BITRATE_BPS: u64 = 16_000_000;
const MAX_PENDING_AUDIO_BYTES: usize = 48_000 * 4;

/// Target stream tapped for a host-direct recording.
#[derive(Clone, Copy, Debug, PartialEq)]
enum DirectTarget {
    /// Tees the already-encoded live Annex-B stream (`0` for VR game eye, `DESKTOP_STREAM` for desktop).
    LiveStream { stream: u8 },
    /// Captures and encodes a cropped region of `stream` on a dedicated worker thread.
    Crop { stream: u8, bounds_uv: [f32; 4] },
}

enum ActiveRecording {
    DirectTap {
        stream: u8,
        out_path: PathBuf,
        muxer: Option<Box<Mp4Muxer>>,
        pending_audio: Vec<u8>,
        codec: Mp4VideoCodec,
        awaiting_keyframe: bool,
        start_ns: Option<u64>,
    },
    DirectCrop {
        stream: u8,
        bounds_uv: [f32; 4],
        out_path: PathBuf,
        stop: Arc<AtomicBool>,
        audio_muxer: Arc<Mutex<Option<Mp4Muxer>>>,
        worker: Option<JoinHandle<Result<PathBuf, String>>>,
    },
    HeadsetScreenShare,
}

struct Inner {
    source: CaptureSource,
    sync_headset_captures: bool,
    screen_capture_capable: bool,
    media_sync_capable: bool,
    recording: Recording,
    screenshot: Screenshot,
    note_seq: u32,
    active: Option<ActiveRecording>,
    last_saved_recording: Option<PathBuf>,
    last_saved_screenshot: Option<PathBuf>,
}

/// One already-encoded Annex-B video access unit offered to [`CaptureController::on_encoded_video`].
#[derive(Clone, Copy)]
pub struct EncodedVideoUnit<'a> {
    pub stream: u8,
    pub pts_ns: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: CodecKind,
    pub keyframe: bool,
    pub annex_b: &'a [u8],
}

/// Manages recording and screenshot state for one headset session.
pub struct CaptureController {
    link: Arc<HostLink>,
    backend: Option<Arc<dyn DesktopBackend>>,
    receiver: ClientCaptureReceiver,
    tap_active: AtomicBool,
    audio_active: AtomicBool,
    inner: Mutex<Inner>,
}

impl CaptureController {
    /// Creates a capture controller for one connected headset session.
    pub fn new(
        link: Arc<HostLink>,
        backend: Option<Arc<dyn DesktopBackend>>,
        screen_capture_capable: bool,
        media_sync_capable: bool,
    ) -> Self {
        let receiver = match &backend {
            Some(b) => {
                let (shots, movies) = b.media_dirs();
                ClientCaptureReceiver::with_dirs(shots, movies)
            }
            None => ClientCaptureReceiver::new(),
        };
        Self {
            link,
            backend,
            receiver,
            tap_active: AtomicBool::new(false),
            audio_active: AtomicBool::new(false),
            inner: Mutex::new(Inner {
                source: CaptureSource::Auto,
                sync_headset_captures: false,
                screen_capture_capable,
                media_sync_capable,
                recording: Recording::default(),
                screenshot: Screenshot::default(),
                note_seq: 0,
                active: None,
                last_saved_recording: None,
                last_saved_screenshot: None,
            }),
        }
    }

    /// Sends the initial recording and screenshot states to the headset so both gems activate.
    pub fn send_initial_state(&self) {
        let (rec, shot) = {
            let guard = self.inner.lock().unwrap();
            (guard.recording.clone(), guard.screenshot.clone())
        };
        let _ = self.link.duplex.send_control(&HostMsg::Recording(rec));
        let _ = self.link.duplex.send_control(&HostMsg::Screenshot(shot));
    }

    /// Returns the active capture source setting.
    pub fn capture_source(&self) -> CaptureSource {
        self.inner.lock().unwrap().source
    }

    /// Reports whether automatic Quest native capture syncing is enabled.
    pub fn sync_headset_captures(&self) -> bool {
        self.inner.lock().unwrap().sync_headset_captures
    }

    /// Updates the capture source setting from the headset console menu.
    pub fn set_capture_source(&self, source: CaptureSource) {
        self.inner.lock().unwrap().source = source;
    }

    /// Enables or disables automatic syncing of native Quest screenshots and recordings.
    pub fn set_sync_headset_captures(&self, enabled: bool) {
        let can_sync = {
            let mut guard = self.inner.lock().unwrap();
            guard.sync_headset_captures = enabled;
            guard.media_sync_capable
        };
        if can_sync {
            let _ = self
                .link
                .duplex
                .send_control(&HostMsg::ClientCapture(ClientCaptureCommand::SetAutoSync(
                    enabled,
                )));
        }
    }

    /// Fast-path gate checked on every video unit; returns `false` with one relaxed atomic load
    /// when no host-direct tap recording is active.
    #[inline]
    pub fn is_tap_active(&self) -> bool {
        self.tap_active.load(Ordering::Relaxed)
    }

    /// Fast-path gate checked on every audio chunk; returns `false` with one relaxed atomic load
    /// when no recording needs audio.
    #[inline]
    pub fn is_audio_active(&self) -> bool {
        self.audio_active.load(Ordering::Relaxed)
    }

    /// Tees an already-encoded Annex-B video access unit into the active host-direct MP4 recording
    /// without re-encoding.
    pub fn on_encoded_video(&self, unit: EncodedVideoUnit<'_>) {
        if !self.is_tap_active() {
            return;
        }
        let mut guard = self.inner.lock().unwrap();
        let Some(ActiveRecording::DirectTap {
            stream: target_stream,
            out_path,
            muxer,
            pending_audio,
            codec: expected_codec,
            awaiting_keyframe,
            start_ns,
        }) = guard.active.as_mut()
        else {
            return;
        };
        if *target_stream != unit.stream {
            return;
        }
        if *awaiting_keyframe && !unit.keyframe {
            return;
        }
        let mp4_codec = match unit.codec {
            CodecKind::Hevc => Mp4VideoCodec::Hevc,
            CodecKind::H264 => Mp4VideoCodec::H264,
        };
        if muxer.is_none() {
            *expected_codec = mp4_codec;
            match Mp4Muxer::create(out_path, unit.width, unit.height, unit.fps.max(1), mp4_codec) {
                Ok(mut m) => {
                    if !pending_audio.is_empty() {
                        let _ = m.push_audio_s16le(pending_audio);
                        pending_audio.clear();
                    }
                    *muxer = Some(Box::new(m));
                    *awaiting_keyframe = false;
                    *start_ns = Some(unit.pts_ns);
                }
                Err(err) => {
                    self.tap_active.store(false, Ordering::Release);
                    self.audio_active.store(false, Ordering::Release);
                    guard.active = None;
                    guard.recording.running = false;
                    set_rec_note(&mut guard, err);
                    let rec = guard.recording.clone();
                    drop(guard);
                    let _ = self.link.duplex.send_control(&HostMsg::Recording(rec));
                    return;
                }
            }
        }
        let base_ns = *start_ns.get_or_insert(unit.pts_ns);
        let rel_ns = unit.pts_ns.saturating_sub(base_ns);
        if let Some(m) = muxer.as_mut() {
            if let Err(err) = m.push_video_annex_b(rel_ns, unit.annex_b) {
                *muxer = None;
                self.tap_active.store(false, Ordering::Release);
                self.audio_active.store(false, Ordering::Release);
                guard.active = None;
                guard.recording.running = false;
                set_rec_note(&mut guard, err);
                let rec = guard.recording.clone();
                drop(guard);
                let _ = self.link.duplex.send_control(&HostMsg::Recording(rec));
            }
        }
    }

    /// Tees 48 kHz 16-bit stereo PCM bytes into any active host-direct MP4 recording.
    pub fn on_audio_pcm(&self, pcm: &[u8]) {
        if !self.is_audio_active() || pcm.is_empty() {
            return;
        }
        let mut guard = self.inner.lock().unwrap();
        match guard.active.as_mut() {
            Some(ActiveRecording::DirectTap {
                muxer: Some(m), ..
            }) => {
                let _ = m.push_audio_s16le(pcm);
            }
            Some(ActiveRecording::DirectTap {
                muxer: None,
                pending_audio,
                ..
            }) => {
                let remaining = MAX_PENDING_AUDIO_BYTES.saturating_sub(pending_audio.len());
                let take = pcm.len().min(remaining) & !3;
                if take > 0 {
                    pending_audio.extend_from_slice(&pcm[..take]);
                }
            }
            Some(ActiveRecording::DirectCrop { audio_muxer, .. }) => {
                let shared = Arc::clone(audio_muxer);
                drop(guard);
                if let Some(m) = shared.lock().unwrap().as_mut() {
                    let _ = m.push_audio_s16le(pcm);
                };
            }
            _ => {}
        }
    }

    /// Starts or stops a recording (`recording.toggle`).
    ///
    /// Returns `Some(stream)` when the caller should force an immediate keyframe on that stream.
    pub fn toggle_recording(&self, game_runs: bool, desktop_active: bool) -> Option<u8> {
        let currently_active = self.inner.lock().unwrap().active.is_some();
        if currently_active {
            self.stop_recording();
            return None;
        }
        let (source, can_screen_share) = {
            let guard = self.inner.lock().unwrap();
            (guard.source, guard.screen_capture_capable)
        };
        let use_screen_share = match source {
            CaptureSource::HeadsetScreenShare => true,
            CaptureSource::HeadsetAdb => false,
            CaptureSource::HostDirect => false,
            CaptureSource::Auto => !game_runs && !desktop_active && can_screen_share,
        };
        if use_screen_share {
            if !can_screen_share {
                self.set_recording_error("Headset screen share is not supported by this client.");
                return None;
            }
            let rec = {
                let mut guard = self.inner.lock().unwrap();
                guard.active = Some(ActiveRecording::HeadsetScreenShare);
                guard.recording.running = true;
                guard.recording.clone()
            };
            let _ = self.link.duplex.send_control(&HostMsg::Recording(rec));
            let _ = self.link.duplex.send_control(&HostMsg::ClientCapture(
                ClientCaptureCommand::StartVideo {
                    width: SCREEN_SHARE_WIDTH,
                    height: SCREEN_SHARE_HEIGHT,
                    fps: SCREEN_SHARE_FPS,
                    bitrate_bps: SCREEN_SHARE_BITRATE_BPS,
                },
            ));
            return None;
        }

        let target = if game_runs {
            DirectTarget::LiveStream { stream: 0 }
        } else if desktop_active {
            DirectTarget::LiveStream {
                stream: DESKTOP_STREAM,
            }
        } else {
            // Capture the whole desktop directly via the crop worker when no display stream runs.
            DirectTarget::Crop {
                stream: DESKTOP_STREAM,
                bounds_uv: [0.0, 0.0, 1.0, 1.0],
            }
        };
        self.start_direct_target(target)
    }

    /// Starts a host-direct cropped desktop video recording (`recording.crop`).
    pub fn start_crop_recording(&self, stream: u8, bounds_uv: [f32; 4]) {
        if self.inner.lock().unwrap().active.is_some() {
            self.set_recording_error(
                "Stop the current recording before starting a display crop recording.",
            );
            return;
        }
        let _ = self.start_direct_target(DirectTarget::Crop { stream, bounds_uv });
    }

    fn start_direct_target(&self, target: DirectTarget) -> Option<u8> {
        let (_, movies_dir) = self.media_dirs();
        let stamp = local_timestamp();
        match target {
            DirectTarget::LiveStream { stream } => {
                let out_path = free_output_path(&movies_dir, "cranvr", &stamp, "mp4");
                let rec = {
                    let mut guard = self.inner.lock().unwrap();
                    guard.active = Some(ActiveRecording::DirectTap {
                        stream,
                        out_path,
                        muxer: None,
                        pending_audio: Vec::new(),
                        codec: Mp4VideoCodec::Hevc,
                        awaiting_keyframe: true,
                        start_ns: None,
                    });
                    guard.recording.running = true;
                    guard.recording.clone()
                };
                self.tap_active.store(true, Ordering::Release);
                self.audio_active.store(true, Ordering::Release);
                let _ = self.link.duplex.send_control(&HostMsg::Recording(rec));
                Some(stream)
            }
            DirectTarget::Crop { stream, bounds_uv } => {
                let Some(backend) = self.backend.clone() else {
                    self.set_recording_error("No host desktop backend is connected.");
                    return None;
                };
                let Some(mut encoder) = backend.create_encoder() else {
                    self.set_recording_error("No host video encoder is available for crop recording.");
                    return None;
                };
                let prefix = if bounds_uv == [0.0, 0.0, 1.0, 1.0] {
                    "cranvr"
                } else {
                    "cranvr-crop"
                };
                let out_path = free_output_path(&movies_dir, prefix, &stamp, "mp4");
                let stop = Arc::new(AtomicBool::new(false));
                let audio_muxer: Arc<Mutex<Option<Mp4Muxer>>> = Arc::new(Mutex::new(None));
                let stop_worker = Arc::clone(&stop);
                let mux_worker = Arc::clone(&audio_muxer);
                let out_worker = out_path.clone();

                let worker = thread::Builder::new()
                    .name("cranvr-crop-record".into())
                    .spawn(move || {
                        run_crop_recorder(
                            backend,
                            &mut *encoder,
                            stream,
                            bounds_uv,
                            out_worker,
                            stop_worker,
                            mux_worker,
                        )
                    })
                    .ok();
                let Some(worker) = worker else {
                    self.set_recording_error("Could not start recording thread.");
                    return None;
                };
                let rec = {
                    let mut guard = self.inner.lock().unwrap();
                    guard.active = Some(ActiveRecording::DirectCrop {
                        stream,
                        bounds_uv,
                        out_path,
                        stop,
                        audio_muxer,
                        worker: Some(worker),
                    });
                    guard.recording.running = true;
                    guard.recording.clone()
                };
                self.audio_active.store(true, Ordering::Release);
                let _ = self.link.duplex.send_control(&HostMsg::Recording(rec));
                None
            }
        }
    }

    /// Stops any active recording and finalizes the MP4 file atomically.
    pub fn stop_recording(&self) {
        self.tap_active.store(false, Ordering::Release);
        self.audio_active.store(false, Ordering::Release);
        let active = self.inner.lock().unwrap().active.take();
        let Some(active) = active else {
            return;
        };
        match active {
            ActiveRecording::DirectTap {
                out_path, muxer, ..
            } => {
                let res = match muxer {
                    Some(m) => m.finish().map(|_| out_path),
                    None => Err("No video frames arrived before recording stopped.".into()),
                };
                self.finish_recording_result(res);
            }
            ActiveRecording::DirectCrop {
                stop,
                mut worker,
                out_path,
                ..
            } => {
                stop.store(true, Ordering::Release);
                let res = match worker.take().map(JoinHandle::join) {
                    Some(Ok(r)) => r,
                    Some(Err(_)) => Err("Crop recording thread panicked.".into()),
                    None => Ok(out_path),
                };
                self.finish_recording_result(res);
            }
            ActiveRecording::HeadsetScreenShare => {
                let _ = self
                    .link
                    .duplex
                    .send_control(&HostMsg::ClientCapture(ClientCaptureCommand::StopVideo));
                let rec = {
                    let mut guard = self.inner.lock().unwrap();
                    guard.recording.running = false;
                    guard.recording.clone()
                };
                let _ = self.link.duplex.send_control(&HostMsg::Recording(rec));
            }
        }
    }

    /// Takes a screenshot (`screenshot.take`), preferring an active crop, host desktop capture, or
    /// headset screen share depending on `capture_source`.
    pub fn take_screenshot(&self, latest_desktop: Option<&DesktopFrame>) {
        let (source, can_screen_share, active_crop) = {
            let guard = self.inner.lock().unwrap();
            let crop = match guard.active.as_ref() {
                Some(ActiveRecording::DirectCrop {
                    stream, bounds_uv, ..
                }) => Some((*stream, *bounds_uv)),
                _ => None,
            };
            (guard.source, guard.screen_capture_capable, crop)
        };

        if source == CaptureSource::HeadsetScreenShare {
            if !can_screen_share {
                self.set_screenshot_error("Headset screen share is not supported by this client.");
                return;
            }
            let shot = {
                let mut guard = self.inner.lock().unwrap();
                guard.screenshot.capturing = true;
                guard.screenshot.clone()
            };
            let _ = self.link.duplex.send_control(&HostMsg::Screenshot(shot));
            let _ = self.link.duplex.send_control(&HostMsg::ClientCapture(
                ClientCaptureCommand::TakeScreenshot {
                    width: SCREEN_SHARE_WIDTH,
                    height: SCREEN_SHARE_HEIGHT,
                },
            ));
            return;
        }

        let (shots_dir, _) = self.media_dirs();
        let fresh;
        let frame_ref = if let Some((stream, _)) = active_crop {
            fresh = self
                .backend
                .as_ref()
                .and_then(|b| b.capture_display(stream, 0));
            fresh.as_ref().or(latest_desktop)
        } else if let Some(f) = latest_desktop {
            Some(f)
        } else {
            fresh = self
                .backend
                .as_ref()
                .and_then(|b| b.capture_display(DESKTOP_STREAM, 0));
            fresh.as_ref()
        };

        if let Some(frame) = frame_ref {
            let crop_uv = active_crop.map(|(_, b)| b);
            match save_packed_png(&shots_dir, "cranvr", frame.as_packed(), crop_uv) {
                Ok(path) => self.finish_screenshot_saved(path),
                Err(err) => self.set_screenshot_error(&err),
            }
        } else if can_screen_share && source == CaptureSource::Auto {
            let shot = {
                let mut guard = self.inner.lock().unwrap();
                guard.screenshot.capturing = true;
                guard.screenshot.clone()
            };
            let _ = self.link.duplex.send_control(&HostMsg::Screenshot(shot));
            let _ = self.link.duplex.send_control(&HostMsg::ClientCapture(
                ClientCaptureCommand::TakeScreenshot {
                    width: SCREEN_SHARE_WIDTH,
                    height: SCREEN_SHARE_HEIGHT,
                },
            ));
        } else {
            self.set_screenshot_error("No desktop frame is available to capture.");
        }
    }

    /// Processes an incoming `ClientMsg::ClientCapture` event (Screen Share or Quest Library Sync).
    pub fn on_client_capture(&self, event: ClientCaptureEvent) {
        let Some(notice) = self.receiver.on_event(event) else {
            return;
        };
        match notice {
            CaptureNotice::State {
                recording,
                capturing,
                ..
            } => {
                let (rec, shot) = {
                    let mut guard = self.inner.lock().unwrap();
                    if matches!(guard.active, Some(ActiveRecording::HeadsetScreenShare)) {
                        guard.recording.running = recording;
                    }
                    guard.screenshot.capturing = capturing;
                    (guard.recording.clone(), guard.screenshot.clone())
                };
                let _ = self.link.duplex.send_control(&HostMsg::Recording(rec));
                let _ = self.link.duplex.send_control(&HostMsg::Screenshot(shot));
            }
            CaptureNotice::SyncStatus { .. } => {}
            CaptureNotice::Error { kind, message, .. } => match kind {
                CaptureKind::Screenshot => self.set_screenshot_error(&message),
                CaptureKind::Video => {
                    if matches!(
                        self.inner.lock().unwrap().active,
                        Some(ActiveRecording::HeadsetScreenShare)
                    ) {
                        self.inner.lock().unwrap().active = None;
                    }
                    self.set_recording_error(&message);
                }
            },
            CaptureNotice::Saved {
                kind,
                origin,
                path,
                ..
            } => {
                let name = file_label(&path);
                let text = if origin == CaptureOrigin::LibrarySync {
                    format!("Synced: {name}")
                } else {
                    format!("Saved: {name}")
                };
                if let Some(backend) = &self.backend {
                    backend.notify(&text);
                }
                match kind {
                    CaptureKind::Screenshot => {
                        let shot = {
                            let mut guard = self.inner.lock().unwrap();
                            guard.screenshot.capturing = false;
                            guard.last_saved_screenshot = Some(path);
                            set_shot_note(&mut guard, text);
                            guard.screenshot.clone()
                        };
                        let _ = self.link.duplex.send_control(&HostMsg::Screenshot(shot));
                    }
                    CaptureKind::Video => {
                        let rec = {
                            let mut guard = self.inner.lock().unwrap();
                            guard.last_saved_recording = Some(path);
                            set_rec_note(&mut guard, text);
                            guard.recording.clone()
                        };
                        let _ = self.link.duplex.send_control(&HostMsg::Recording(rec));
                    }
                }
            }
            CaptureNotice::ScreenShareVideoReady { path, .. } => {
                // Promote the completed screen-share recording from its hidden raw name into the
                // final user-visible `cranvr-YYYY-MM-DD-HHMMSS.mp4` filename.
                let (_, movies_dir) = self.media_dirs();
                let final_path =
                    free_output_path(&movies_dir, "cranvr", &local_timestamp(), "mp4");
                let saved = std::fs::rename(&path, &final_path).map(|()| final_path).or(Ok(path));
                if matches!(
                    self.inner.lock().unwrap().active,
                    Some(ActiveRecording::HeadsetScreenShare)
                ) {
                    self.inner.lock().unwrap().active = None;
                }
                self.finish_recording_result(saved);
            }
        }
    }

    /// Returns the most recently saved recording file path, if any.
    pub fn last_saved_recording(&self) -> Option<PathBuf> {
        self.inner.lock().unwrap().last_saved_recording.clone()
    }

    /// Returns the most recently saved screenshot file path, if any.
    pub fn last_saved_screenshot(&self) -> Option<PathBuf> {
        self.inner.lock().unwrap().last_saved_screenshot.clone()
    }

    /// Stops any active recording cleanly and aborts incomplete client transfers on disconnect.
    pub fn shutdown(&self) {
        self.stop_recording();
        self.receiver.abort_all();
    }

    fn media_dirs(&self) -> (PathBuf, PathBuf) {
        match &self.backend {
            Some(b) => b.media_dirs(),
            None => (
                cranvr_host_core::screenshots_dir(),
                cranvr_host_core::movies_dir(),
            ),
        }
    }

    fn finish_recording_result(&self, res: Result<PathBuf, String>) {
        let (rec, toast) = {
            let mut guard = self.inner.lock().unwrap();
            guard.recording.running = false;
            let text = match res {
                Ok(path) => {
                    let msg = format!("Saved: {}", file_label(&path));
                    guard.last_saved_recording = Some(path);
                    msg
                }
                Err(err) => err,
            };
            set_rec_note(&mut guard, text.clone());
            (guard.recording.clone(), text)
        };
        if let Some(backend) = &self.backend {
            backend.notify(&toast);
        }
        let _ = self.link.duplex.send_control(&HostMsg::Recording(rec));
    }

    fn finish_screenshot_saved(&self, path: PathBuf) {
        let text = format!("Saved: {}", file_label(&path));
        let shot = {
            let mut guard = self.inner.lock().unwrap();
            guard.screenshot.capturing = false;
            guard.last_saved_screenshot = Some(path);
            set_shot_note(&mut guard, text.clone());
            guard.screenshot.clone()
        };
        if let Some(backend) = &self.backend {
            backend.notify(&text);
        }
        let _ = self.link.duplex.send_control(&HostMsg::Screenshot(shot));
    }

    fn set_recording_error(&self, message: &str) {
        let rec = {
            let mut guard = self.inner.lock().unwrap();
            guard.recording.running = false;
            set_rec_note(&mut guard, message.to_string());
            guard.recording.clone()
        };
        let _ = self.link.duplex.send_control(&HostMsg::Recording(rec));
    }

    fn set_screenshot_error(&self, message: &str) {
        let shot = {
            let mut guard = self.inner.lock().unwrap();
            guard.screenshot.capturing = false;
            set_shot_note(&mut guard, message.to_string());
            guard.screenshot.clone()
        };
        let _ = self.link.duplex.send_control(&HostMsg::Screenshot(shot));
    }
}

fn run_crop_recorder(
    backend: Arc<dyn DesktopBackend>,
    encoder: &mut dyn crate::desktop_backend::DesktopEncoder,
    stream: u8,
    bounds_uv: [f32; 4],
    out_path: PathBuf,
    stop: Arc<AtomicBool>,
    shared_muxer: Arc<Mutex<Option<Mp4Muxer>>>,
) -> Result<PathBuf, String> {
    let mut configured = false;
    let mut crop_px = [0u32; 4];
    let mut last_seq = 0u64;
    let mut bitstream = Vec::with_capacity(256 * 1024);
    let mut start_ns: Option<u64> = None;
    let frame_gap = Duration::from_millis(1000 / u64::from(CROP_RECORD_FPS));

    while !stop.load(Ordering::Acquire) {
        let Some(frame) = backend.capture_display(stream, last_seq) else {
            thread::sleep(frame_gap);
            continue;
        };
        last_seq = frame.content_seq;
        if !configured {
            let Some(rect) = crop_rect_for_capture(bounds_uv, [frame.width, frame.height]) else {
                return Err("Selected crop region is too small.".into());
            };
            crop_px = rect;
            encoder.configure(DesktopEncoderConfig {
                width: rect[2],
                height: rect[3],
                fps: CROP_RECORD_FPS,
                bitrate_bps: CROP_RECORD_BITRATE_BPS,
                codec: NvencCodec::Hevc,
                format: frame.format,
            })?;
            let mux = Mp4Muxer::create(
                &out_path,
                rect[2],
                rect[3],
                CROP_RECORD_FPS,
                Mp4VideoCodec::Hevc,
            )?;
            *shared_muxer.lock().unwrap() = Some(mux);
            configured = true;
        }
        bitstream.clear();
        let force_idr = start_ns.is_none();
        encoder.encode_frame(&frame, Some(crop_px), force_idr, &mut bitstream)?;
        let now = now_ns();
        let base = *start_ns.get_or_insert(now);
        if let Some(mux) = shared_muxer.lock().unwrap().as_mut() {
            mux.push_video_annex_b(now.saturating_sub(base), &bitstream)?;
        }
        thread::sleep(frame_gap);
    }

    let mux = shared_muxer.lock().unwrap().take();
    match mux {
        Some(m) => m.finish().map(|_| out_path),
        None => Err("No desktop frames were captured during crop recording.".into()),
    }
}

fn set_rec_note(inner: &mut Inner, note: String) {
    inner.note_seq = inner.note_seq.wrapping_add(1).max(1);
    inner.recording.note = Some(note);
    inner.recording.note_id = inner.note_seq;
}

fn set_shot_note(inner: &mut Inner, note: String) {
    inner.note_seq = inner.note_seq.wrapping_add(1).max(1);
    inner.screenshot.note = Some(note);
    inner.screenshot.note_id = inner.note_seq;
}

fn file_label(path: &std::path::Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("capture")
        .to_string()
}
