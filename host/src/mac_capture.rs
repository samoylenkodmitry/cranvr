//! Mac-side direct screenshots and HEVC MP4 video recordings (game eye, full display, or display
//! crop) with zero headset load and zero USB debugging requirement.
//!
//! Hot-path hooks (`on_game_eye`, `on_rendered_eyes`, `on_display_frame`) read one relaxed atomic
//! flag and return immediately when no Mac capture is active. When recording or taking a
//! screenshot, frame copies happen asynchronously on a dedicated worker thread through a bounded
//! channel so the 120 Hz VR loop never stalls.

use crate::{
    headset::native::microphone::continuous_ns,
    mp4_writer::{Mp4Writer, PixelKind},
    status,
};
use cranvr_vt::PixelBuffer;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const K_CV_PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;
const K_CV_PIXEL_FORMAT_420_FULL: u32 = 0x3432_3066;

/// Target frame rate cap for Mac-side HEVC recordings (keeps 120 Hz games smooth).
const RECORD_MAX_FPS: u32 = 60;
const MIN_FRAME_GAP_NS: u64 = 15_000_000;
const RECORD_BITRATE_BPS: u32 = 16_000_000;
const MAX_VIDEO_DIM: u32 = 2560;

/// Optional display crop target for a Mac screenshot or video recording.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CropTarget {
    /// Display stream id (`DESKTOP_STREAM..DESKTOP_STREAM + MAX_DISPLAYS`).
    pub stream: u8,
    /// Normalized `[u0, v0, u1, v1]` crop rectangle on the display (`0.0..=1.0`).
    pub bounds_uv: [f32; 4],
}

/// Snapshot of a display currently available on the host.
pub struct DisplaySource {
    pub display_id: Option<u32>,
    pub latest_frame: Option<PixelBuffer>,
}

/// Callback interface letting [`MacCapture`] query live displays without depending directly on
/// `headset::native::displays`.
pub trait DisplayLookup: Send + Sync {
    fn display_for_stream(&self, stream: u8) -> Option<DisplaySource>;
    fn active_display(&self) -> Option<(u8, DisplaySource)>;
}

/// One captured frame handed off to the Mac video writer worker thread.
enum CaptureFrame {
    /// Owned tightly packed BGRA frame copied from a game's swapchain IOSurface.
    OwnedBgra { width: u32, height: u32, pixels: Vec<u8>, time_ns: u64 },
    /// Retained display or rendered-eye `PixelBuffer` cropped by the worker thread.
    Buffer { buffer: PixelBuffer, crop_uv: [f32; 4], time_ns: u64 },
    /// Side-by-side NV12 rendered eye frame (left half = left eye).
    RenderedLeftEye { buffer: PixelBuffer, eye_w: u32, eye_h: u32, full_range: bool, flip_y: bool, time_ns: u64 },
}

/// Pending one-shot screenshot waiting for the next game/rendered eye frame.
struct PendingShot {
    out: PathBuf,
    prefer_game: bool,
}

struct ActiveRecording {
    out: PathBuf,
    crop: Option<CropTarget>,
    tx: Option<SyncSender<CaptureFrame>>,
    worker: Option<JoinHandle<Result<RecordingResult, String>>>,
    fallback_stop: Arc<AtomicBool>,
    fallback_thread: Option<JoinHandle<()>>,
    last_sent_ns: u64,
    prefer_game: bool,
}

struct RecordingResult {
    path: PathBuf,
    first_frame_ns: u64,
    width: u32,
    height: u32,
    frames: u64,
    duration_ms: u64,
}

/// Shared Mac direct capture coordinator held by `cranvr-host`.
pub struct MacCapture {
    /// Fast-path gate checked by `frame_loop` and `desktop.rs` on every frame.
    active: AtomicBool,
    /// True while a VR game has recently delivered frames.
    game_running: AtomicBool,
    displays: Mutex<Option<Arc<dyn DisplayLookup>>>,
    pending_shot: Mutex<Option<PendingShot>>,
    recording: Mutex<Option<ActiveRecording>>,
}

impl Default for MacCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl MacCapture {
    pub fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            game_running: AtomicBool::new(false),
            displays: Mutex::new(None),
            pending_shot: Mutex::new(None),
            recording: Mutex::new(None),
        }
    }

    pub fn set_display_lookup(&self, lookup: Option<Arc<dyn DisplayLookup>>) {
        *self.displays.lock().unwrap() = lookup;
    }

    /// Updates whether a VR game is actively producing frames.
    pub fn set_game_running(&self, running: bool) {
        self.game_running.store(running, Ordering::Relaxed);
    }

    /// Hot-path check: true only while a Mac screenshot or video recording wants frames.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    fn refresh_active(&self) {
        let busy = self.pending_shot.lock().unwrap().is_some() || self.recording.lock().unwrap().is_some();
        self.active.store(busy, Ordering::Release);
    }

    /// Requests one Mac screenshot saved atomically to `out`, optionally cropped to `crop`.
    /// Emits `@cranvr {"type":"mac_screenshot",...}` when finished.
    pub fn take_screenshot(self: &Arc<Self>, out: PathBuf, crop: Option<CropTarget>) {
        if let Some(crop) = crop {
            self.capture_display_screenshot_async(out, Some(crop));
            return;
        }
        // During an active crop recording, capture a screenshot of that exact crop.
        let active_crop = self.recording.lock().unwrap().as_ref().and_then(|rec| rec.crop);
        if let Some(crop) = active_crop {
            self.capture_display_screenshot_async(out, Some(crop));
            return;
        }
        // When a VR game is running, grab its next full-res unwarped left eye from frame_loop.
        if self.game_running.load(Ordering::Relaxed) {
            *self.pending_shot.lock().unwrap() = Some(PendingShot { out: out.clone(), prefer_game: true });
            self.active.store(true, Ordering::Release);
            // Fall back to display capture if the game stops delivering frames within 1.5 s.
            let me = Arc::clone(self);
            thread::Builder::new()
                .name("mac-shot-timeout".into())
                .spawn(move || {
                    thread::sleep(Duration::from_millis(1500));
                    let timed_out = {
                        let mut slot = me.pending_shot.lock().unwrap();
                        if slot.as_ref().is_some_and(|s| s.out == out) {
                            slot.take()
                        } else {
                            None
                        }
                    };
                    me.refresh_active();
                    if let Some(shot) = timed_out {
                        me.capture_display_screenshot_async(shot.out, None);
                    }
                })
                .ok();
            return;
        }
        // Otherwise capture the active Mac display at crisp 4:4:4 BGRA (works even without a headset).
        self.capture_display_screenshot_async(out, None);
    }

    fn capture_display_screenshot_async(self: &Arc<Self>, out: PathBuf, crop: Option<CropTarget>) {
        let lookup = self.displays.lock().unwrap().clone();
        thread::Builder::new()
            .name("mac-screenshot".into())
            .spawn(move || {
                let (display_id, fallback_frame, crop_uv) = match (crop, lookup.as_ref()) {
                    (Some(c), Some(l)) => match l.display_for_stream(c.stream) {
                        Some(src) => (src.display_id, src.latest_frame, c.bounds_uv),
                        None => {
                            emit_screenshot_err("The chosen display is not available to screenshot.");
                            return;
                        }
                    },
                    (Some(c), None) => (None, None, c.bounds_uv),
                    (None, Some(l)) => match l.active_display() {
                        Some((_, src)) => (src.display_id, src.latest_frame, [0.0, 0.0, 1.0, 1.0]),
                        None => (None, None, [0.0, 0.0, 1.0, 1.0]),
                    },
                    (None, None) => (None, None, [0.0, 0.0, 1.0, 1.0]),
                };
                let buffer = match crate::screen_capture::capture_still_bgra(display_id) {
                    Ok(still) => still,
                    Err(err) => match fallback_frame {
                        Some(frame) => {
                            info!("Mac screenshot fell back to stream frame ({err})");
                            frame
                        }
                        None => {
                            emit_screenshot_err(&format!("Could not capture the Mac display: {err}"));
                            return;
                        }
                    },
                };
                match write_cropped_png(&buffer, crop_uv, &out) {
                    Ok((w, h)) => {
                        info!("Mac screenshot: saved {w}x{h} PNG to {}", out.display());
                        status::emit(json!({
                            "type": "mac_screenshot",
                            "ok": true,
                            "path": out.to_string_lossy(),
                            "width": w,
                            "height": h,
                        }));
                    }
                    Err(e) => emit_screenshot_err(&e),
                }
            })
            .ok();
    }

    /// Starts recording video to `out` (raw video-only HEVC MP4; `app` muxes Mac audio afterward).
    pub fn start_recording(self: &Arc<Self>, out: PathBuf, crop: Option<CropTarget>) {
        let mut guard = self.recording.lock().unwrap();
        if guard.is_some() {
            status::emit(json!({
                "type": "mac_record",
                "event": "error",
                "message": "A Mac recording is already running.",
            }));
            return;
        }
        let prefer_game = crop.is_none() && self.game_running.load(Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel::<CaptureFrame>(2);
        let out_clone = out.clone();
        let worker = match thread::Builder::new()
            .name("mac-record-writer".into())
            .spawn(move || record_worker(out_clone, rx))
        {
            Ok(h) => h,
            Err(e) => {
                status::emit(json!({
                    "type": "mac_record",
                    "event": "error",
                    "message": format!("Could not start Mac recording thread: {e}"),
                }));
                return;
            }
        };

        // If capturing a display (or display crop) and no SCStream is currently streaming that
        // display (for example no headset connected or desktop layer hidden), start a temporary
        // ScreenCaptureKit feed for the duration of this recording.
        let fallback_stop = Arc::new(AtomicBool::new(false));
        let fallback_thread = if !prefer_game {
            let lookup = self.displays.lock().unwrap().clone();
            let (target_display_id, has_live_stream, crop_uv) = match (crop, lookup.as_ref()) {
                (Some(c), Some(l)) => match l.display_for_stream(c.stream) {
                    Some(src) => (src.display_id, src.latest_frame.is_some(), c.bounds_uv),
                    None => (None, false, c.bounds_uv),
                },
                (Some(c), None) => (None, false, c.bounds_uv),
                (None, Some(l)) => match l.active_display() {
                    Some((_, src)) => (src.display_id, src.latest_frame.is_some(), [0.0, 0.0, 1.0, 1.0]),
                    None => (None, false, [0.0, 0.0, 1.0, 1.0]),
                },
                (None, None) => (None, false, [0.0, 0.0, 1.0, 1.0]),
            };
            if !has_live_stream {
                let stop_flag = Arc::clone(&fallback_stop);
                let tx_fallback = tx.clone();
                thread::Builder::new()
                    .name("mac-record-display".into())
                    .spawn(move || run_fallback_display_capture(target_display_id, crop_uv, tx_fallback, stop_flag))
                    .ok()
            } else {
                // Immediately prime with the display's latest frame so static screens record smoothly.
                if let Some(l) = lookup.as_ref() {
                    let prime = match crop {
                        Some(c) => l.display_for_stream(c.stream).and_then(|s| s.latest_frame).map(|b| (b, c.bounds_uv)),
                        None => l.active_display().and_then(|(_, s)| s.latest_frame).map(|b| (b, [0.0, 0.0, 1.0, 1.0])),
                    };
                    if let Some((buf, uv)) = prime {
                        let _ = tx.try_send(CaptureFrame::Buffer { buffer: buf, crop_uv: uv, time_ns: continuous_ns() });
                    }
                }
                None
            }
        } else {
            None
        };

        *guard = Some(ActiveRecording {
            out: out.clone(),
            crop,
            tx: Some(tx),
            worker: Some(worker),
            fallback_stop,
            fallback_thread,
            last_sent_ns: 0,
            prefer_game,
        });
        drop(guard);
        self.active.store(true, Ordering::Release);
        info!("Mac recording started -> {} (crop: {:?}, game: {prefer_game})", out.display(), crop);
        status::emit(json!({
            "type": "mac_record",
            "event": "started",
            "path": out.to_string_lossy(),
        }));
    }

    /// Stops the active Mac recording on a worker thread and emits `stopped` when finalized.
    pub fn stop_recording(self: &Arc<Self>) {
        let active = self.recording.lock().unwrap().take();
        self.refresh_active();
        let Some(mut rec) = active else {
            status::emit(json!({
                "type": "mac_record",
                "event": "stopped",
                "ok": false,
                "message": "No Mac recording is running.",
            }));
            return;
        };
        rec.fallback_stop.store(true, Ordering::Relaxed);
        thread::Builder::new()
            .name("mac-record-stop".into())
            .spawn(move || {
                if let Some(fb) = rec.fallback_thread.take() {
                    fb.join().ok();
                }
                drop(rec.tx.take());
                let res = match rec.worker.take() {
                    Some(handle) => match handle.join() {
                        Ok(r) => r,
                        Err(_) => Err("The Mac recording thread stopped unexpectedly.".into()),
                    },
                    None => Err("The Mac recording had no writer.".into()),
                };
                match res {
                    Ok(done) => {
                        info!(
                            "Mac recording saved {} ({}x{}, {} frames, {} ms)",
                            done.path.display(),
                            done.width,
                            done.height,
                            done.frames,
                            done.duration_ms
                        );
                        status::emit(json!({
                            "type": "mac_record",
                            "event": "stopped",
                            "ok": true,
                            "path": done.path.to_string_lossy(),
                            "first_frame_ns": done.first_frame_ns,
                            "width": done.width,
                            "height": done.height,
                            "frames": done.frames,
                            "duration_ms": done.duration_ms,
                        }));
                    }
                    Err(e) => {
                        let _ = fs::remove_file(&rec.out);
                        warn!("Mac recording failed: {e}");
                        status::emit(json!({
                            "type": "mac_record",
                            "event": "stopped",
                            "ok": false,
                            "message": e,
                        }));
                    }
                }
            })
            .ok();
    }

    /// Hot-path hook called from `frame_loop` with the game's unwarped left-eye swapchain buffer.
    /// Does one relaxed atomic load when idle.
    pub fn on_game_eye(&self, left: &PixelBuffer, rect: [i32; 4]) {
        if !self.is_active() {
            return;
        }
        // 1. Check one-shot screenshot first.
        let pending_shot = {
            let mut slot = self.pending_shot.lock().unwrap();
            if slot.as_ref().is_some_and(|s| s.prefer_game) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(shot) = pending_shot {
            self.refresh_active();
            if let Some((w, h, bgra)) = copy_bgra_rect(left, rect) {
                thread::Builder::new()
                    .name("mac-game-shot".into())
                    .spawn(move || match encode_bgra_png_to_file(w, h, &bgra, &shot.out) {
                        Ok(()) => {
                            info!("Mac game screenshot: saved {w}x{h} PNG to {}", shot.out.display());
                            status::emit(json!({
                                "type": "mac_screenshot",
                                "ok": true,
                                "path": shot.out.to_string_lossy(),
                                "width": w,
                                "height": h,
                            }));
                        }
                        Err(e) => emit_screenshot_err(&e),
                    })
                    .ok();
            } else {
                emit_screenshot_err("Could not read the game's left eye pixels.");
            }
        }

        // 2. Feed active Mac video recording (when not locked to a display crop).
        let mut guard = self.recording.lock().unwrap();
        let Some(rec) = guard.as_mut() else { return };
        if rec.crop.is_some() {
            return;
        }
        let now = continuous_ns();
        if now.saturating_sub(rec.last_sent_ns) < MIN_FRAME_GAP_NS {
            return;
        }
        let Some(tx) = rec.tx.as_ref() else { return };
        // Copy pixels before the game reclaims the swapchain IOSurface after `frame_consumed`.
        if let Some((width, height, pixels)) = copy_bgra_rect(left, rect) {
            if tx.try_send(CaptureFrame::OwnedBgra { width, height, pixels, time_ns: now }).is_ok() {
                rec.last_sent_ns = now;
                rec.prefer_game = true;
            }
        }
    }

    /// Hot-path hook called from `frame_loop` for non-game rendered frames (skybox / VR scene).
    /// Only used if a game recording switches to a skybox/loading screen mid-recording.
    pub fn on_rendered_eyes(&self, buffer: &PixelBuffer, eye_w: u32, eye_h: u32, full_range: bool, flip_y: bool) {
        if !self.is_active() {
            return;
        }
        let mut guard = self.recording.lock().unwrap();
        let Some(rec) = guard.as_mut() else { return };
        if rec.crop.is_some() || !rec.prefer_game {
            return;
        }
        let now = continuous_ns();
        if now.saturating_sub(rec.last_sent_ns) < MIN_FRAME_GAP_NS {
            return;
        }
        let Some(tx) = rec.tx.as_ref() else { return };
        if tx
            .try_send(CaptureFrame::RenderedLeftEye {
                buffer: buffer.clone(),
                eye_w,
                eye_h,
                full_range,
                flip_y,
                time_ns: now,
            })
            .is_ok()
        {
            rec.last_sent_ns = now;
        }
    }

    /// Hot-path hook called from `desktop.rs` whenever a Mac display produces a new captured frame.
    /// Does one relaxed atomic load when idle.
    pub fn on_display_frame(&self, stream: u8, buffer: &PixelBuffer) {
        if !self.is_active() {
            return;
        }
        let mut guard = self.recording.lock().unwrap();
        let Some(rec) = guard.as_mut() else { return };
        if rec.prefer_game {
            return;
        }
        let crop_uv = match rec.crop {
            Some(c) if c.stream == stream => c.bounds_uv,
            Some(_) => return,
            None => {
                // Record the first display stream when recording full desktop.
                if stream != cranvr_proto::message::DESKTOP_STREAM {
                    return;
                }
                [0.0, 0.0, 1.0, 1.0]
            }
        };
        let now = continuous_ns();
        if now.saturating_sub(rec.last_sent_ns) < MIN_FRAME_GAP_NS {
            return;
        }
        let Some(tx) = rec.tx.as_ref() else { return };
        if tx.try_send(CaptureFrame::Buffer { buffer: buffer.clone(), crop_uv, time_ns: now }).is_ok() {
            rec.last_sent_ns = now;
        }
    }
}

fn emit_screenshot_err(message: &str) {
    warn!("Mac screenshot failed: {message}");
    status::emit(json!({
        "type": "mac_screenshot",
        "ok": false,
        "message": message,
    }));
}

fn run_fallback_display_capture(
    display_id: Option<u32>,
    crop_uv: [f32; 4],
    tx: SyncSender<CaptureFrame>,
    stop: Arc<AtomicBool>,
) {
    let capture = match crate::desktop::Capture::start(display_id, 2560, 30) {
        Ok(c) => c,
        Err(e) => {
            warn!("Mac recording fallback display capture could not start: {e}");
            return;
        }
    };
    let mut last_seq = 0u64;
    let mut last_sent = Instant::now() - Duration::from_secs(1);
    while !stop.load(Ordering::Relaxed) {
        if let Some((seq, buf)) = capture.latest() {
            if seq != last_seq || last_sent.elapsed() >= Duration::from_millis(200) {
                last_seq = seq;
                last_sent = Instant::now();
                let _ = tx.try_send(CaptureFrame::Buffer { buffer: buf, crop_uv, time_ns: continuous_ns() });
            }
        }
        thread::sleep(Duration::from_millis(16));
    }
    drop(capture);
}

fn record_worker(out: PathBuf, rx: mpsc::Receiver<CaptureFrame>) -> Result<RecordingResult, String> {
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut writer: Option<Mp4Writer> = None;
    let mut first_frame_ns: Option<u64> = None;
    let mut last_frame: Option<CaptureFrame> = None;
    let mut last_pts_ns = 0u64;

    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(frame) => {
                let time_ns = frame_time_ns(&frame);
                if write_one_frame(&out, &mut writer, &mut first_frame_ns, &frame, time_ns)? {
                    last_pts_ns = time_ns;
                }
                last_frame = Some(frame);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Static displays emit frames only on damage; heartbeat at 4 Hz keeps duration accurate.
                if let (Some(frame), Some(_)) = (&last_frame, &writer) {
                    let now = continuous_ns();
                    if now.saturating_sub(last_pts_ns) >= 250_000_000
                        && write_one_frame(&out, &mut writer, &mut first_frame_ns, frame, now)?
                    {
                        last_pts_ns = now;
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Write one final frame at stop time so even a static display recording reflects true wall duration.
    if let (Some(frame), Some(_)) = (&last_frame, &writer) {
        let now = continuous_ns();
        if now > last_pts_ns + 16_000_000 {
            let _ = write_one_frame(&out, &mut writer, &mut first_frame_ns, frame, now);
        }
    }

    let Some(w) = writer else {
        return Err("No frames arrived during the Mac recording.".into());
    };
    let summary = w.finish()?;
    Ok(RecordingResult {
        path: out,
        first_frame_ns: first_frame_ns.unwrap_or_else(continuous_ns),
        width: summary.width,
        height: summary.height,
        frames: summary.frames,
        duration_ms: summary.duration_ms,
    })
}

fn frame_time_ns(frame: &CaptureFrame) -> u64 {
    match frame {
        CaptureFrame::OwnedBgra { time_ns, .. }
        | CaptureFrame::Buffer { time_ns, .. }
        | CaptureFrame::RenderedLeftEye { time_ns, .. } => *time_ns,
    }
}

fn write_one_frame(
    out: &Path,
    writer: &mut Option<Mp4Writer>,
    first_frame_ns: &mut Option<u64>,
    frame: &CaptureFrame,
    time_ns: u64,
) -> Result<bool, String> {
    if writer.is_none() {
        let (raw_w, raw_h, kind) = initial_geometry(frame)?;
        let (out_w, out_h) = cap_even_dimensions(raw_w, raw_h, MAX_VIDEO_DIM);
        *writer = Some(Mp4Writer::create(out, out_w, out_h, RECORD_MAX_FPS, RECORD_BITRATE_BPS, kind)?);
    }
    let w = writer.as_mut().expect("writer initialized");
    if !w.is_ready() {
        return Ok(false);
    }
    let mut dst = match w.next_buffer() {
        Some(buf) => buf,
        None => return Ok(false),
    };
    let filled = match (w.kind(), frame) {
        (PixelKind::Bgra, CaptureFrame::OwnedBgra { width, height, pixels, .. }) => {
            blit_bgra_slice_into_buffer(*width, *height, pixels, &mut dst)
        }
        (PixelKind::Bgra, CaptureFrame::Buffer { buffer, crop_uv, .. }) => {
            blit_pixel_buffer_into_bgra(buffer, *crop_uv, &mut dst)
        }
        (PixelKind::Bgra, CaptureFrame::RenderedLeftEye { buffer, eye_w, eye_h, full_range, flip_y, .. }) => {
            blit_nv12_left_eye_into_bgra(buffer, *eye_w, *eye_h, *full_range, *flip_y, &mut dst)
        }
        (PixelKind::Nv12Full, CaptureFrame::Buffer { buffer, crop_uv, .. }) => {
            blit_pixel_buffer_into_nv12(buffer, *crop_uv, &mut dst)
        }
        (PixelKind::Nv12Full, CaptureFrame::OwnedBgra { width, height, pixels, .. }) => {
            blit_bgra_slice_into_nv12(*width, *height, pixels, &mut dst)
        }
        (PixelKind::Nv12Full, CaptureFrame::RenderedLeftEye { buffer, eye_w, eye_h, flip_y, .. }) => {
            blit_nv12_rect_into_nv12(buffer, [0, 0, *eye_w, *eye_h], *flip_y, &mut dst)
        }
    };
    if !filled {
        return Ok(false);
    }
    let base = *first_frame_ns.get_or_insert(time_ns);
    let pts_us = (time_ns.saturating_sub(base) / 1000) as i64;
    w.append(&dst, pts_us)
}

fn initial_geometry(frame: &CaptureFrame) -> Result<(u32, u32, PixelKind), String> {
    match frame {
        CaptureFrame::OwnedBgra { width, height, .. } => Ok((*width, *height, PixelKind::Bgra)),
        CaptureFrame::RenderedLeftEye { eye_w, eye_h, .. } => Ok((*eye_w, *eye_h, PixelKind::Nv12Full)),
        CaptureFrame::Buffer { buffer, crop_uv, .. } => {
            let bw = buffer.width() as u32;
            let bh = buffer.height() as u32;
            let [_, _, cw, ch] = crop_pixels(bw, bh, *crop_uv);
            let kind = match buffer.pixel_format() {
                K_CV_PIXEL_FORMAT_420_FULL => PixelKind::Nv12Full,
                _ => PixelKind::Bgra,
            };
            Ok((cw, ch, kind))
        }
    }
}

/// Computes even-aligned `[x0, y0, width, height]` pixel crop from normalized `bounds_uv`.
pub fn crop_pixels(width: u32, height: u32, bounds_uv: [f32; 4]) -> [u32; 4] {
    if width < 2 || height < 2 {
        return [0, 0, width.max(2) & !1, height.max(2) & !1];
    }
    let u0 = bounds_uv[0].min(bounds_uv[2]).clamp(0.0, 1.0);
    let v0 = bounds_uv[1].min(bounds_uv[3]).clamp(0.0, 1.0);
    let u1 = bounds_uv[0].max(bounds_uv[2]).clamp(0.0, 1.0);
    let v1 = bounds_uv[1].max(bounds_uv[3]).clamp(0.0, 1.0);
    let x0 = (((u0 * width as f32).floor() as u32) & !1).min(width.saturating_sub(2));
    let y0 = (((v0 * height as f32).floor() as u32) & !1).min(height.saturating_sub(2));
    let x1 = (((u1 * width as f32).ceil() as u32 + 1) & !1).clamp(x0 + 2, width & !1);
    let y1 = (((v1 * height as f32).ceil() as u32 + 1) & !1).clamp(y0 + 2, height & !1);
    [x0, y0, (x1 - x0).max(2), (y1 - y0).max(2)]
}

/// Scales `(width, height)` down proportionally if either side exceeds `max_dim`, keeping both even.
pub fn cap_even_dimensions(width: u32, height: u32, max_dim: u32) -> (u32, u32) {
    let w = width.max(2);
    let h = height.max(2);
    let peak = w.max(h);
    if peak <= max_dim {
        return ((w & !1).max(2), (h & !1).max(2));
    }
    let scale = max_dim as f64 / peak as f64;
    let sw = (((w as f64 * scale).round() as u32) & !1).max(2);
    let sh = (((h as f64 * scale).round() as u32) & !1).max(2);
    (sw, sh)
}

/// Copies a BGRA rect `[x, y, w, h]` out of a game's swapchain `PixelBuffer` into tightly packed BGRA bytes.
fn copy_bgra_rect(buffer: &PixelBuffer, rect: [i32; 4]) -> Option<(u32, u32, Vec<u8>)> {
    let bw = buffer.width();
    let bh = buffer.height();
    if bw == 0 || bh == 0 {
        return None;
    }
    let clamp = |val: i32, max: usize| (val.max(0) as usize).min(max);
    let x0 = clamp(rect[0], bw);
    let y0 = clamp(rect[1], bh);
    let rw = clamp(rect[2], bw - x0);
    let rh = clamp(rect[3], bh - y0);
    let (x0, y0, w, h) = if rw < 2 || rh < 2 { (0, 0, bw, bh) } else { (x0, y0, rw, rh) };
    let row_bytes = w * 4;
    buffer.with_pixels(|data, stride| {
        if stride < (x0 + w) * 4 || data.len() < stride * (y0 + h) {
            return None;
        }
        let mut out = vec![0u8; row_bytes * h];
        for row in 0..h {
            let src_start = (y0 + row) * stride + x0 * 4;
            let dst_start = row * row_bytes;
            out[dst_start..dst_start + row_bytes].copy_from_slice(&data[src_start..src_start + row_bytes]);
        }
        Some((w as u32, h as u32, out))
    })?
}

fn blit_bgra_slice_into_buffer(src_w: u32, src_h: u32, src: &[u8], dst: &mut PixelBuffer) -> bool {
    let dst_w = dst.width();
    let dst_h = dst.height();
    let (sw, sh) = (src_w as usize, src_h as usize);
    if sw == 0 || sh == 0 || src.len() < sw * sh * 4 {
        return false;
    }
    dst.with_bgra_mut(|out, stride| {
        if sw == dst_w && sh == dst_h {
            let row_bytes = dst_w * 4;
            for y in 0..dst_h {
                let s = y * row_bytes;
                let d = y * stride;
                out[d..d + row_bytes].copy_from_slice(&src[s..s + row_bytes]);
            }
        } else {
            for dy in 0..dst_h {
                let sy = (dy * sh / dst_h).min(sh - 1);
                let d_row = dy * stride;
                let s_row = sy * sw * 4;
                for dx in 0..dst_w {
                    let sx = (dx * sw / dst_w).min(sw - 1);
                    let d = d_row + dx * 4;
                    let s = s_row + sx * 4;
                    out[d..d + 4].copy_from_slice(&src[s..s + 4]);
                }
            }
        }
    });
    true
}

fn blit_pixel_buffer_into_bgra(src: &PixelBuffer, crop_uv: [f32; 4], dst: &mut PixelBuffer) -> bool {
    let sw = src.width() as u32;
    let sh = src.height() as u32;
    let [cx, cy, cw, ch] = crop_pixels(sw, sh, crop_uv);
    let dst_w = dst.width();
    let dst_h = dst.height();
    match src.pixel_format() {
        K_CV_PIXEL_FORMAT_32BGRA => src
            .with_pixels(|data, s_stride| {
                dst.with_bgra_mut(|out, d_stride| {
                    if cw as usize == dst_w && ch as usize == dst_h {
                        let row_bytes = dst_w * 4;
                        for y in 0..dst_h {
                            let s = (cy as usize + y) * s_stride + cx as usize * 4;
                            let d = y * d_stride;
                            out[d..d + row_bytes].copy_from_slice(&data[s..s + row_bytes]);
                        }
                    } else {
                        for dy in 0..dst_h {
                            let sy = cy as usize + (dy * ch as usize / dst_h).min(ch as usize - 1);
                            let d_row = dy * d_stride;
                            let s_row = sy * s_stride;
                            for dx in 0..dst_w {
                                let sx = cx as usize + (dx * cw as usize / dst_w).min(cw as usize - 1);
                                out[d_row + dx * 4..d_row + dx * 4 + 4]
                                    .copy_from_slice(&data[s_row + sx * 4..s_row + sx * 4 + 4]);
                            }
                        }
                    }
                });
                true
            })
            .unwrap_or(false),
        K_CV_PIXEL_FORMAT_420_FULL => src
            .with_planes(|y_plane, y_stride, uv_plane, uv_stride| {
                dst.with_bgra_mut(|out, d_stride| {
                    for dy in 0..dst_h {
                        let sy = cy as usize + (dy * ch as usize / dst_h).min(ch as usize - 1);
                        let y_row = sy * y_stride;
                        let uv_row = (sy / 2) * uv_stride;
                        let d_row = dy * d_stride;
                        for dx in 0..dst_w {
                            let sx = cx as usize + (dx * cw as usize / dst_w).min(cw as usize - 1);
                            let [r, g, b] = nv12_pixel_rgb(y_plane[y_row + sx], uv_plane[uv_row + (sx / 2) * 2], uv_plane[uv_row + (sx / 2) * 2 + 1], true);
                            let d = d_row + dx * 4;
                            out[d] = b;
                            out[d + 1] = g;
                            out[d + 2] = r;
                            out[d + 3] = 255;
                        }
                    }
                });
                true
            })
            .unwrap_or(false),
        _ => false,
    }
}

fn blit_nv12_left_eye_into_bgra(
    src: &PixelBuffer,
    eye_w: u32,
    eye_h: u32,
    full_range: bool,
    flip_y: bool,
    dst: &mut PixelBuffer,
) -> bool {
    let dst_w = dst.width();
    let dst_h = dst.height();
    let (ew, eh) = (eye_w as usize, eye_h as usize);
    if ew == 0 || eh == 0 {
        return false;
    }
    let ten_bit = src.is_10bit();
    let sample_u8 = |plane: &[u8], row: usize, idx: usize| -> u8 {
        if ten_bit {
            let off = row + idx * 2;
            (u16::from_le_bytes([plane[off], plane[off + 1]]) >> 8) as u8
        } else {
            plane[row + idx]
        }
    };
    src.with_planes(|y_plane, y_stride, uv_plane, uv_stride| {
        dst.with_bgra_mut(|out, d_stride| {
            for dy in 0..dst_h {
                let raw_sy = (dy * eh / dst_h).min(eh - 1);
                let sy = if flip_y { eh - 1 - raw_sy } else { raw_sy };
                let y_row = sy * y_stride;
                let uv_row = (sy / 2) * uv_stride;
                let d_row = dy * d_stride;
                for dx in 0..dst_w {
                    let sx = (dx * ew / dst_w).min(ew - 1);
                    let [r, g, b] = nv12_pixel_rgb(
                        sample_u8(y_plane, y_row, sx),
                        sample_u8(uv_plane, uv_row, (sx / 2) * 2),
                        sample_u8(uv_plane, uv_row, (sx / 2) * 2 + 1),
                        full_range,
                    );
                    let d = d_row + dx * 4;
                    out[d] = b;
                    out[d + 1] = g;
                    out[d + 2] = r;
                    out[d + 3] = 255;
                }
            }
        });
        true
    })
    .unwrap_or(false)
}

fn blit_pixel_buffer_into_nv12(src: &PixelBuffer, crop_uv: [f32; 4], dst: &mut PixelBuffer) -> bool {
    let sw = src.width() as u32;
    let sh = src.height() as u32;
    let rect = crop_pixels(sw, sh, crop_uv);
    match src.pixel_format() {
        K_CV_PIXEL_FORMAT_420_FULL => blit_nv12_rect_into_nv12(src, rect, false, dst),
        K_CV_PIXEL_FORMAT_32BGRA => {
            let [cx, cy, cw, ch] = rect;
            src.with_pixels(|data, stride| {
                let mut cropped = vec![0u8; cw as usize * ch as usize * 4];
                let row_bytes = cw as usize * 4;
                for y in 0..ch as usize {
                    let s = (cy as usize + y) * stride + cx as usize * 4;
                    cropped[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(&data[s..s + row_bytes]);
                }
                blit_bgra_slice_into_nv12(cw, ch, &cropped, dst)
            })
            .unwrap_or(false)
        }
        _ => false,
    }
}

fn blit_nv12_rect_into_nv12(src: &PixelBuffer, rect: [u32; 4], flip_y: bool, dst: &mut PixelBuffer) -> bool {
    let [cx, cy, cw, ch] = rect;
    let dst_w = dst.width();
    let dst_h = dst.height();
    let (cx, cy, cw, ch) = (cx as usize, cy as usize, cw as usize, ch as usize);
    src.with_planes(|sy, sy_stride, suv, suv_stride| {
        if sy_stride < cx + cw || sy.len() < sy_stride * (cy + ch) {
            return false;
        }
        dst.with_planes_mut(|dy, dy_stride, duv, duv_stride| {
            if cw == dst_w && ch == dst_h {
                for row in 0..dst_h {
                    let srow = if flip_y { dst_h - 1 - row } else { row };
                    let s = (cy + srow) * sy_stride + cx;
                    let d = row * dy_stride;
                    dy[d..d + dst_w].copy_from_slice(&sy[s..s + dst_w]);
                }
                let uv_h = dst_h / 2;
                let uv_cy = cy / 2;
                let uv_cx = cx & !1;
                for row in 0..uv_h {
                    let srow = if flip_y { uv_h - 1 - row } else { row };
                    let s = (uv_cy + srow) * suv_stride + uv_cx;
                    let d = row * duv_stride;
                    duv[d..d + dst_w].copy_from_slice(&suv[s..s + dst_w]);
                }
            } else {
                for y in 0..dst_h {
                    let raw = (y * ch / dst_h).min(ch - 1);
                    let sy_row = (cy + if flip_y { ch - 1 - raw } else { raw }) * sy_stride;
                    let dy_row = y * dy_stride;
                    for x in 0..dst_w {
                        let sx = cx + (x * cw / dst_w).min(cw - 1);
                        dy[dy_row + x] = sy[sy_row + sx];
                    }
                }
                let uv_h = dst_h / 2;
                let uv_w = dst_w / 2;
                let uv_ch = (ch / 2).max(1);
                let uv_cw = (cw / 2).max(1);
                for y in 0..uv_h {
                    let raw = (y * uv_ch / uv_h).min(uv_ch - 1);
                    let suv_row = (cy / 2 + if flip_y { uv_ch - 1 - raw } else { raw }) * suv_stride;
                    let duv_row = y * duv_stride;
                    for x in 0..uv_w {
                        let sx = (cx / 2 + (x * uv_cw / uv_w).min(uv_cw - 1)) * 2;
                        duv[duv_row + x * 2] = suv[suv_row + sx];
                        duv[duv_row + x * 2 + 1] = suv[suv_row + sx + 1];
                    }
                }
            }
        });
        true
    })
    .unwrap_or(false)
}

fn blit_bgra_slice_into_nv12(src_w: u32, src_h: u32, src: &[u8], dst: &mut PixelBuffer) -> bool {
    let dst_w = dst.width();
    let dst_h = dst.height();
    let (sw, sh) = (src_w as usize, src_h as usize);
    if sw == 0 || sh == 0 || src.len() < sw * sh * 4 {
        return false;
    }
    dst.with_planes_mut(|dy, dy_stride, duv, duv_stride| {
        for y in 0..dst_h {
            let sy = (y * sh / dst_h).min(sh - 1);
            let s_row = sy * sw * 4;
            let dy_row = y * dy_stride;
            let duv_row = (y / 2) * duv_stride;
            for x in 0..dst_w {
                let sx = (x * sw / dst_w).min(sw - 1);
                let s = s_row + sx * 4;
                let b = f32::from(src[s]);
                let g = f32::from(src[s + 1]);
                let r = f32::from(src[s + 2]);
                let yv = (0.2126 * r + 0.7152 * g + 0.0722 * b).round().clamp(0.0, 255.0) as u8;
                dy[dy_row + x] = yv;
                if y % 2 == 0 && x % 2 == 0 {
                    let cb = (-0.1146 * r - 0.3854 * g + 0.5 * b + 128.0).round().clamp(0.0, 255.0) as u8;
                    let cr = (0.5 * r - 0.4542 * g - 0.0458 * b + 128.0).round().clamp(0.0, 255.0) as u8;
                    duv[duv_row + x] = cb;
                    duv[duv_row + x + 1] = cr;
                }
            }
        }
    });
    true
}

#[inline]
fn nv12_pixel_rgb(y_raw: u8, cb_raw: u8, cr_raw: u8, full_range: bool) -> [u8; 3] {
    let (y, cb, cr) = if full_range {
        (f32::from(y_raw), f32::from(cb_raw) - 128.0, f32::from(cr_raw) - 128.0)
    } else {
        (
            (f32::from(y_raw) - 16.0) * (255.0 / 219.0),
            (f32::from(cb_raw) - 128.0) * (255.0 / 224.0),
            (f32::from(cr_raw) - 128.0) * (255.0 / 224.0),
        )
    };
    let r = (y + 1.5748 * cr).round().clamp(0.0, 255.0) as u8;
    let g = (y - 0.1873 * cb - 0.4681 * cr).round().clamp(0.0, 255.0) as u8;
    let b = (y + 1.8556 * cb).round().clamp(0.0, 255.0) as u8;
    [r, g, b]
}

/// Encodes a cropped region of `buffer` (BGRA or NV12 full-range) as a lossless RGB PNG and saves
/// it atomically to `out`.
pub fn write_cropped_png(buffer: &PixelBuffer, crop_uv: [f32; 4], out: &Path) -> Result<(u32, u32), String> {
    let bw = buffer.width() as u32;
    let bh = buffer.height() as u32;
    let [cx, cy, cw, ch] = crop_pixels(bw, bh, crop_uv);
    let rgb = match buffer.pixel_format() {
        K_CV_PIXEL_FORMAT_32BGRA => buffer
            .with_pixels(|data, stride| {
                let mut rgb = Vec::with_capacity(cw as usize * ch as usize * 3);
                for y in cy..cy + ch {
                    let row = y as usize * stride;
                    for x in cx..cx + cw {
                        let base = row + x as usize * 4;
                        rgb.extend_from_slice(&[data[base + 2], data[base + 1], data[base]]);
                    }
                }
                rgb
            })
            .ok_or_else(|| "Could not lock display BGRA buffer.".to_string())?,
        K_CV_PIXEL_FORMAT_420_FULL => buffer
            .with_planes(|y_plane, y_stride, uv_plane, uv_stride| {
                let mut rgb = Vec::with_capacity(cw as usize * ch as usize * 3);
                for y in cy..cy + ch {
                    let y_row = y as usize * y_stride;
                    let uv_row = (y as usize / 2) * uv_stride;
                    for x in cx..cx + cw {
                        let [r, g, b] = nv12_pixel_rgb(
                            y_plane[y_row + x as usize],
                            uv_plane[uv_row + (x as usize / 2) * 2],
                            uv_plane[uv_row + (x as usize / 2) * 2 + 1],
                            true,
                        );
                        rgb.extend_from_slice(&[r, g, b]);
                    }
                }
                rgb
            })
            .ok_or_else(|| "Could not lock display NV12 buffer.".to_string())?,
        other => return Err(format!("Unsupported pixel format {other:#010x}.")),
    };
    write_rgb_png_atomic(cw, ch, &rgb, out)?;
    Ok((cw, ch))
}

fn encode_bgra_png_to_file(width: u32, height: u32, bgra: &[u8], out: &Path) -> Result<(), String> {
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for px in bgra.as_chunks::<4>().0 {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    write_rgb_png_atomic(width, height, &rgb, out)
}

fn write_rgb_png_atomic(width: u32, height: u32, rgb: &[u8], out: &Path) -> Result<(), String> {
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let name = out.file_name().and_then(|n| n.to_str()).unwrap_or("cranvr-mac.png");
    let tmp = out.with_file_name(format!(".{name}.part"));
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().map_err(|e| format!("PNG header: {e}"))?;
        writer.write_image_data(rgb).map_err(|e| format!("PNG encode: {e}"))?;
    }
    fs::write(&tmp, &png_bytes).map_err(|e| format!("Could not write screenshot: {e}"))?;
    if let Err(e) = fs::rename(&tmp, out) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not finalize screenshot: {e}"));
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/mac_capture.rs"]
mod tests;
