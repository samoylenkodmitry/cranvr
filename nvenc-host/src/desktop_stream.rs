//! Manages host desktop panel streams (`DESKTOP_STREAM..`), lifted window panels
//! (`WINDOW_STREAM..`), freehand screen cutouts, pointer/cursor routing and keyboard input.
//!
//! Hidden displays and hidden lifted windows perform zero captures, zero encodes and zero
//! window-list polls.

use crate::annex_b::{inspect_access_unit, ParameterSets};
use crate::capture_controller::{CaptureController, EncodedVideoUnit};
use crate::desktop_backend::{
    DesktopBackend, DesktopEncoder, DesktopEncoderConfig, DesktopFrame,
};
use crate::nvenc_client::NvencCodec;
use cranvr_host_core::{
    crop_rect_for_capture, cut_from_packed, locate_window, pick_at, save_png,
};
use cranvr_proto::{
    clock::now_ns,
    fec::ParityController,
    link::HostLink,
    media::FrameMeta,
    message::{
        display_index, window_index, window_stream, Cursor, CutoutImage, CutoutRequest,
        DesktopParams, DesktopWish, HostDatagram, HostMsg, KeyCode, KeyModifiers, LiftedWindow,
        Mouse, WindowRequest, WindowTarget, MAX_DISPLAYS, MAX_WINDOWS,
    },
    wire::{Pose, Rect},
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TICK_INTERVAL: Duration = Duration::from_millis(16);
const WINDOW_POLL_INTERVAL: Duration = Duration::from_millis(100);
const POINTER_SILENCE_RELEASE: Duration = Duration::from_millis(250);
const DEFAULT_DESKTOP_BITRATE_BPS: u64 = 20_000_000;

struct DisplaySlot {
    wish: Option<DesktopWish>,
    encoder: Option<Box<dyn DesktopEncoder>>,
    configured: Option<(u32, u32, u32)>,
    params: ParameterSets,
    param_scratch: Vec<u8>,
    bitstream: Vec<u8>,
    last_content_seq: u64,
    frame_index: u32,
    force_idr: bool,
    last_cursor: Option<Cursor>,
    cursor_seq: u32,
    latest_frame: Option<DesktopFrame>,
    last_send: Option<Instant>,
}

impl DisplaySlot {
    fn new() -> Self {
        Self {
            wish: None,
            encoder: None,
            configured: None,
            params: ParameterSets::default(),
            param_scratch: Vec::with_capacity(256),
            bitstream: Vec::with_capacity(256 * 1024),
            last_content_seq: 0,
            frame_index: 0,
            force_idr: true,
            last_cursor: None,
            cursor_seq: 0,
            latest_frame: None,
            last_send: None,
        }
    }

    fn stop(&mut self) {
        self.encoder = None;
        self.configured = None;
        self.params = ParameterSets::default();
        self.last_content_seq = 0;
        self.force_idr = true;
        self.last_cursor = None;
        self.latest_frame = None;
        self.last_send = None;
    }
}

struct TrackedWindow {
    window_id: u32,
    parent_stream: u8,
    crop_stream: u8,
    title: String,
    bounds_uv: [f32; 4],
    size_px: [u32; 2],
    points: [u32; 2],
}

impl TrackedWindow {
    fn to_proto(&self) -> LiftedWindow {
        LiftedWindow {
            window_id: self.window_id,
            parent_stream: self.parent_stream,
            crop_stream: self.crop_stream,
            title: self.title.clone(),
            bounds_uv: self.bounds_uv,
            size_px: self.size_px,
            points: self.points,
        }
    }
}

struct PointerTracker {
    last_seq: Option<u32>,
    buttons_held: bool,
    last_event_at: Option<Instant>,
}

impl PointerTracker {
    fn new() -> Self {
        Self {
            last_seq: None,
            buttons_held: false,
            last_event_at: None,
        }
    }
}

struct SharedState {
    displays: Vec<DisplaySlot>,
    window_slots: Vec<DisplaySlot>,
    lifted: Vec<TrackedWindow>,
    pointer: PointerTracker,
}

/// Runs desktop panel streaming, lifted-window tracking, cutouts and input injection for one
/// connected headset session.
pub struct DesktopSession {
    link: Arc<HostLink>,
    backend: Arc<dyn DesktopBackend>,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<SharedState>>,
    worker: Option<JoinHandle<()>>,
}

impl DesktopSession {
    /// Starts the desktop manager for `link` and immediately advertises `backend.displays()`.
    pub fn start(
        link: Arc<HostLink>,
        backend: Arc<dyn DesktopBackend>,
        capture: Arc<CaptureController>,
        codec: NvencCodec,
    ) -> Self {
        let displays: Vec<DisplaySlot> = (0..MAX_DISPLAYS).map(|_| DisplaySlot::new()).collect();
        let window_slots: Vec<DisplaySlot> = (0..MAX_WINDOWS).map(|_| DisplaySlot::new()).collect();
        let state = Arc::new(Mutex::new(SharedState {
            displays,
            window_slots,
            lifted: Vec::new(),
            pointer: PointerTracker::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));

        let list = backend.displays();
        let _ = link.duplex.send_control(&HostMsg::Displays(list));

        let link_w = Arc::clone(&link);
        let backend_w = Arc::clone(&backend);
        let stop_w = Arc::clone(&stop);
        let state_w = Arc::clone(&state);
        let worker = thread::Builder::new()
            .name("cranvr-desktop-pump".into())
            .spawn(move || {
                pump_loop(link_w, backend_w, capture, codec, stop_w, state_w);
            })
            .ok();

        Self {
            link,
            backend,
            stop,
            state,
            worker,
        }
    }

    /// Reports whether any primary desktop display stream is currently wished by the headset.
    pub fn any_display_active(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .displays
            .iter()
            .any(|s| s.wish.is_some_and(|w| w.enabled))
    }

    /// Returns a cloned copy of the newest cached frame on the first shown display, if any.
    pub fn latest_display_frame(&self) -> Option<DesktopFrame> {
        self.state
            .lock()
            .unwrap()
            .displays
            .iter()
            .find_map(|s| s.latest_frame.clone())
    }

    /// Applies an incoming `ClientMsg::DisplayWish` for a display or lifted-window crop stream.
    pub fn on_display_wish(&self, stream: u8, wish: DesktopWish) {
        let mut notify_off = false;
        {
            let mut guard = self.state.lock().unwrap();
            let slot = if let Some(idx) = display_index(stream) {
                guard.displays.get_mut(usize::from(idx))
            } else if let Some(idx) = window_index(stream) {
                guard.window_slots.get_mut(usize::from(idx))
            } else {
                None
            };
            if let Some(slot) = slot {
                if wish.enabled {
                    slot.wish = Some(wish);
                    slot.force_idr = true;
                } else {
                    slot.wish = None;
                    slot.stop();
                    notify_off = true;
                }
            }
        }
        if notify_off {
            let _ = self.link.duplex.send_control(&HostMsg::DisplayStream {
                stream,
                params: None,
            });
        }
    }

    /// Forces an IDR keyframe on display or lifted-window stream `stream`.
    pub fn request_keyframe(&self, stream: u8) {
        let mut guard = self.state.lock().unwrap();
        if let Some(idx) = display_index(stream) {
            if let Some(slot) = guard.displays.get_mut(usize::from(idx)) {
                slot.force_idr = true;
            }
        } else if let Some(idx) = window_index(stream) {
            if let Some(slot) = guard.window_slots.get_mut(usize::from(idx)) {
                slot.force_idr = true;
            }
        }
    }

    /// Routes a `ClientDatagram::DisplayMouse` datagram to the host desktop backend.
    pub fn on_mouse(&self, stream: u8, mouse: Mouse) {
        let should_release;
        {
            let mut guard = self.state.lock().unwrap();
            if let Some(prev) = guard.pointer.last_seq {
                if mouse.seq.wrapping_sub(prev) == 0 || mouse.seq.wrapping_sub(prev) > (u32::MAX / 2)
                {
                    return;
                }
            }
            guard.pointer.last_seq = Some(mouse.seq);
            let exited = mouse.hit.is_none();
            should_release = exited && guard.pointer.buttons_held;
            guard.pointer.buttons_held = !exited && mouse.buttons != 0;
            guard.pointer.last_event_at = Some(Instant::now());
        }
        if should_release {
            self.backend.release_inputs();
        }
        self.backend.inject_mouse(stream, mouse);
    }

    /// Routes Unicode text typed on the VR keyboard to the host desktop.
    pub fn on_key_text(&self, text: &str) {
        self.backend.inject_key_text(text);
    }

    /// Routes a physical US ANSI key press and release with modifiers to the host desktop.
    pub fn on_key(&self, code: KeyCode, modifiers: KeyModifiers) {
        self.backend.inject_key(code, modifiers);
    }

    /// Handles `ClientMsg::Window` (`Probe`, `Lift`, `Drop`, `Focus`) against live host windows.
    pub fn on_window_request(&self, request: WindowRequest) {
        match request {
            WindowRequest::Probe { stream, at } => {
                let target = self.probe_window(stream, at);
                let _ = self
                    .link
                    .duplex
                    .send_control(&HostMsg::WindowTarget(target));
            }
            WindowRequest::Lift { stream, at } => {
                if let Some(target) = self.probe_window(stream, at) {
                    let displays = self.backend.display_rects();
                    let windows = self.backend.windows();
                    if let Some((win, disp, clipped)) =
                        locate_window(&windows, target.window_id, &displays, stream)
                    {
                        let list = {
                            let mut guard = self.state.lock().unwrap();
                            if !guard.lifted.iter().any(|w| w.window_id == win.id) {
                                if let Some(crop_stream) = free_crop_stream(&guard.lifted) {
                                    guard.lifted.push(TrackedWindow {
                                        window_id: win.id,
                                        parent_stream: disp.stream,
                                        crop_stream,
                                        title: win.title.clone(),
                                        bounds_uv: clipped.bounds_uv,
                                        size_px: clipped.size_px,
                                        points: clipped.points,
                                    });
                                }
                            }
                            guard.lifted.iter().map(TrackedWindow::to_proto).collect()
                        };
                        let _ = self.link.duplex.send_control(&HostMsg::Windows(list));
                    }
                }
            }
            WindowRequest::Drop { window_id } => {
                let (removed_stream, list) = {
                    let mut guard = self.state.lock().unwrap();
                    let mut stream = None;
                    guard.lifted.retain(|w| {
                        if w.window_id == window_id {
                            stream = Some(w.crop_stream);
                            false
                        } else {
                            true
                        }
                    });
                    if let Some(idx) = stream.and_then(window_index) {
                        if let Some(slot) = guard.window_slots.get_mut(usize::from(idx)) {
                            slot.wish = None;
                            slot.stop();
                        }
                    }
                    (
                        stream,
                        guard.lifted.iter().map(TrackedWindow::to_proto).collect(),
                    )
                };
                if let Some(stream) = removed_stream {
                    let _ = self.link.duplex.send_control(&HostMsg::DisplayStream {
                        stream,
                        params: None,
                    });
                }
                let _ = self.link.duplex.send_control(&HostMsg::Windows(list));
            }
            WindowRequest::Focus { window_id } => {
                let known = self
                    .state
                    .lock()
                    .unwrap()
                    .lifted
                    .iter()
                    .any(|w| w.window_id == window_id);
                if known {
                    let _ = self.backend.focus_window(window_id);
                }
            }
        }
    }

    /// Handles a free-style polygon screen cutout (`ClientMsg::ScreenCutout`).
    pub fn on_screen_cutout(&self, req: CutoutRequest) {
        let cached = display_index(req.stream).and_then(|idx| {
            self.state
                .lock()
                .unwrap()
                .displays
                .get(usize::from(idx))
                .and_then(|s| s.latest_frame.clone())
        });
        let frame = cached.or_else(|| self.backend.capture_display(req.stream, 0));
        let reply = match frame {
            Some(frame) => match cut_from_packed(frame.as_packed(), &req.polygon_uv) {
                Ok(out) => {
                    let (shots_dir, _) = self.backend.media_dirs();
                    let saved_path = match save_png(&shots_dir, req.id, &out.png) {
                        Ok(path) => {
                            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                                self.backend.notify(&format!("Saved: {name}"));
                            }
                            Some(path.to_string_lossy().into_owned())
                        }
                        Err(_) => None,
                    };
                    CutoutImage {
                        id: req.id,
                        size_px: out.size_px,
                        bounds_uv: out.bounds_uv,
                        png: out.png,
                        saved_path,
                        error: None,
                    }
                }
                Err(err) => CutoutImage {
                    id: req.id,
                    size_px: [0, 0],
                    bounds_uv: [0.0; 4],
                    png: Vec::new(),
                    saved_path: None,
                    error: Some(err),
                },
            },
            None => CutoutImage {
                id: req.id,
                size_px: [0, 0],
                bounds_uv: [0.0; 4],
                png: Vec::new(),
                saved_path: None,
                error: Some("No display frame is available for cutout.".into()),
            },
        };
        let _ = self.link.duplex.send_control(&HostMsg::ScreenCutout(reply));
    }

    /// Releases any held inputs and stops the background desktop pump cleanly.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        self.backend.release_inputs();
    }

    fn probe_window(&self, stream: u8, at: [f32; 2]) -> Option<WindowTarget> {
        let displays = self.backend.display_rects();
        let disp = displays.iter().find(|d| d.stream == stream)?;
        let windows = self.backend.windows();
        let (win, clipped) = pick_at(&windows, disp, at)?;
        Some(WindowTarget {
            stream,
            at,
            window_id: win.id,
            title: win.title.clone(),
            size_px: clipped.size_px,
        })
    }
}

impl Drop for DesktopSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn free_crop_stream(lifted: &[TrackedWindow]) -> Option<u8> {
    (0..MAX_WINDOWS)
        .map(window_stream)
        .find(|&s| !lifted.iter().any(|w| w.crop_stream == s))
}

struct PumpContext<'a> {
    link: &'a HostLink,
    backend: &'a dyn DesktopBackend,
    capture: &'a CaptureController,
    codec: NvencCodec,
    parity: &'a ParityController,
    state: &'a Mutex<SharedState>,
}

struct WindowJob {
    slot_idx: usize,
    window_id: u32,
    parent_stream: u8,
    bounds_uv: [f32; 4],
    wish: DesktopWish,
}

fn pump_loop(
    link: Arc<HostLink>,
    backend: Arc<dyn DesktopBackend>,
    capture: Arc<CaptureController>,
    codec: NvencCodec,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<SharedState>>,
) {
    let parity = ParityController::new(0.05, 0.25);
    let ctx = PumpContext {
        link: &link,
        backend: &*backend,
        capture: &capture,
        codec,
        parity: &parity,
        state: &state,
    };
    let mut last_window_poll = Instant::now() - WINDOW_POLL_INTERVAL;

    while !stop.load(Ordering::Acquire) && !link.duplex.is_closed() {
        // Release held mouse buttons if the headset fell silent for 250 ms.
        let timed_out_buttons = {
            let mut guard = state.lock().unwrap();
            if guard.pointer.buttons_held
                && guard
                    .pointer
                    .last_event_at
                    .is_some_and(|t| t.elapsed() >= POINTER_SILENCE_RELEASE)
            {
                guard.pointer.buttons_held = false;
                true
            } else {
                false
            }
        };
        if timed_out_buttons {
            backend.release_inputs();
        }

        // Poll display streams ONLY when wished.
        let mut active_display_streams = Vec::new();
        for idx in 0..usize::from(MAX_DISPLAYS) {
            let wish = { state.lock().unwrap().displays[idx].wish };
            let Some(wish) = wish.filter(|w| w.enabled) else {
                continue;
            };
            let stream = cranvr_proto::message::display_stream(idx as u8);
            active_display_streams.push(stream);
            pump_display_slot(&ctx, idx, wish);
        }

        // Poll lifted window standalone crop streams ONLY when wished (parent display hidden).
        let lifted_jobs: Vec<WindowJob> = {
            let guard = state.lock().unwrap();
            guard
                .lifted
                .iter()
                .filter_map(|w| {
                    let slot_idx = usize::from(window_index(w.crop_stream)?);
                    let wish = guard.window_slots[slot_idx].wish.filter(|wi| wi.enabled)?;
                    Some(WindowJob {
                        slot_idx,
                        window_id: w.window_id,
                        parent_stream: w.parent_stream,
                        bounds_uv: w.bounds_uv,
                        wish,
                    })
                })
                .collect()
        };
        for job in &lifted_jobs {
            pump_window_slot(&ctx, job);
        }

        // Poll host window list at 10 Hz ONLY while at least one lifted window is shown.
        let any_lifted_shown = {
            let guard = state.lock().unwrap();
            guard.lifted.iter().any(|w| {
                active_display_streams.contains(&w.parent_stream)
                    || lifted_jobs.iter().any(|j| j.window_id == w.window_id)
            })
        };
        if any_lifted_shown && last_window_poll.elapsed() >= WINDOW_POLL_INTERVAL {
            last_window_poll = Instant::now();
            reconcile_lifted_windows(&link, &*backend, &state, &active_display_streams);
        }

        thread::sleep(TICK_INTERVAL);
    }
}

fn pump_display_slot(ctx: &PumpContext<'_>, slot_idx: usize, wish: DesktopWish) {
    let stream = cranvr_proto::message::display_stream(slot_idx as u8);
    let min_gap = Duration::from_millis(1000 / u64::from(wish.max_fps.clamp(1, 120)));

    // Cursor datagrams are sent independently of content changes.
    if let Some(mut cur) = ctx.backend.cursor(stream) {
        let send_cursor = {
            let mut guard = ctx.state.lock().unwrap();
            let slot = &mut guard.displays[slot_idx];
            let changed = slot.last_cursor.is_none_or(|prev| {
                prev.on != cur.on || (prev.u - cur.u).abs() > 1e-4 || (prev.v - cur.v).abs() > 1e-4
            });
            if changed {
                slot.cursor_seq = slot.cursor_seq.wrapping_add(1);
                cur.seq = slot.cursor_seq;
                slot.last_cursor = Some(cur);
                true
            } else {
                false
            }
        };
        if send_cursor {
            let _ = ctx
                .link
                .duplex
                .send_datagram(&HostDatagram::DisplayCursor { stream, cursor: cur });
        }
    }

    let (after_seq, ready_for_frame, force_idr) = {
        let guard = ctx.state.lock().unwrap();
        let slot = &guard.displays[slot_idx];
        let ready = slot.last_send.is_none_or(|t| t.elapsed() >= min_gap);
        let after = if slot.force_idr { 0 } else { slot.last_content_seq };
        (after, ready, slot.force_idr)
    };
    if !ready_for_frame && !force_idr {
        return;
    }

    let Some(frame) = ctx.backend.capture_display(stream, after_seq) else {
        return;
    };

    let mut guard = ctx.state.lock().unwrap();
    let slot = &mut guard.displays[slot_idx];
    if !slot.wish.is_some_and(|w| w.enabled) {
        return;
    }
    let fps = u32::from(wish.max_fps.clamp(1, 120));
    let bitrate_bps = desktop_bitrate_bps(frame.width, frame.height, fps);
    if slot.encoder.is_none() {
        let Some(enc) = ctx.backend.create_encoder() else {
            return;
        };
        slot.encoder = Some(enc);
    }
    let needs_config = slot.configured != Some((frame.width, frame.height, fps));
    if needs_config {
        let Some(enc) = slot.encoder.as_mut() else {
            return;
        };
        if enc
            .configure(DesktopEncoderConfig {
                width: frame.width,
                height: frame.height,
                fps,
                bitrate_bps,
                codec: ctx.codec,
                format: frame.format,
            })
            .is_err()
        {
            return;
        }
        slot.configured = Some((frame.width, frame.height, fps));
        slot.force_idr = true;
        slot.params = ParameterSets::default();
        let params = DesktopParams {
            stream,
            codec: ctx.codec.kind().into_wire(),
            size: [frame.width, frame.height],
            points: [frame.width as f32, frame.height as f32],
            max_fps: fps as f32,
            bitrate_bps,
            full_range: true,
            flipped: false,
            cursor_in_video: frame.cursor_in_video,
        };
        let _ = ctx.link.duplex.send_control(&HostMsg::DisplayStream {
            stream,
            params: Some(params),
        });
    }

    let force_idr_now = slot.force_idr;
    slot.bitstream.clear();
    let Some(enc) = slot.encoder.as_mut() else {
        return;
    };
    if enc
        .encode_frame(&frame, None, force_idr_now, &mut slot.bitstream)
        .is_err()
    {
        return;
    }
    slot.force_idr = false;
    slot.last_content_seq = frame.content_seq;
    slot.last_send = Some(Instant::now());

    let split = inspect_access_unit(
        ctx.codec.kind(),
        &slot.bitstream,
        &mut slot.params,
        &mut slot.param_scratch,
    );
    if split.params_changed {
        let _ = ctx.link.duplex.send_control(&HostMsg::DecoderConfig {
            stream,
            codec: ctx.codec.kind().into_wire(),
            config: slot.params.as_bytes().to_vec(),
        });
    }
    let frame_num = slot.frame_index;
    slot.frame_index = slot.frame_index.wrapping_add(1);
    let sent = now_ns();
    ctx.capture.on_encoded_video(EncodedVideoUnit {
        stream,
        pts_ns: sent,
        width: frame.width,
        height: frame.height,
        fps,
        codec: ctx.codec.kind(),
        keyframe: split.keyframe,
        annex_b: &slot.bitstream,
    });
    let meta = FrameMeta {
        stream,
        frame: frame_num,
        slice: 0,
        key: split.keyframe,
        tracking_sample: 0,
        target_display: 0,
        sent,
        eye_poses: [Pose::IDENTITY, Pose::IDENTITY],
        slices: vec![Rect {
            x: 0,
            y: 0,
            w: frame.width,
            h: frame.height,
        }],
    };
    let _ = ctx.link.send_unit(&meta, &slot.bitstream, ctx.parity);
    slot.latest_frame = Some(frame);
}

fn pump_window_slot(ctx: &PumpContext<'_>, job: &WindowJob) {
    let stream = window_stream(job.slot_idx as u8);
    let min_gap = Duration::from_millis(1000 / u64::from(job.wish.max_fps.clamp(1, 60)));
    let (after_seq, ready, force_idr) = {
        let guard = ctx.state.lock().unwrap();
        let slot = &guard.window_slots[job.slot_idx];
        let ready = slot.last_send.is_none_or(|t| t.elapsed() >= min_gap);
        let after = if slot.force_idr { 0 } else { slot.last_content_seq };
        (after, ready, slot.force_idr)
    };
    if !ready && !force_idr {
        return;
    }

    // Prefer an isolated per-window surface capture so overlapping desktop windows never leak
    // into a lifted panel. Fall back to display cropping only when the backend supplies none.
    let (frame, crop) = match ctx.backend.capture_window(job.window_id, after_seq) {
        Some(win_frame) => (win_frame, None),
        None => {
            let Some(disp_frame) = ctx.backend.capture_display(job.parent_stream, after_seq) else {
                return;
            };
            let Some(rect) =
                crop_rect_for_capture(job.bounds_uv, [disp_frame.width, disp_frame.height])
            else {
                return;
            };
            (disp_frame, Some(rect))
        }
    };
    let (out_w, out_h) = match crop {
        Some([_, _, w, h]) => (w, h),
        None => (frame.width & !1, frame.height & !1),
    };
    if out_w < 2 || out_h < 2 {
        return;
    }

    let mut guard = ctx.state.lock().unwrap();
    let slot = &mut guard.window_slots[job.slot_idx];
    if !slot.wish.is_some_and(|w| w.enabled) {
        return;
    }
    let fps = u32::from(job.wish.max_fps.clamp(1, 60));
    let bitrate_bps = desktop_bitrate_bps(out_w, out_h, fps);
    if slot.encoder.is_none() {
        let Some(enc) = ctx.backend.create_encoder() else {
            return;
        };
        slot.encoder = Some(enc);
    }
    if slot.configured != Some((out_w, out_h, fps)) {
        let Some(enc) = slot.encoder.as_mut() else {
            return;
        };
        if enc
            .configure(DesktopEncoderConfig {
                width: out_w,
                height: out_h,
                fps,
                bitrate_bps,
                codec: ctx.codec,
                format: frame.format,
            })
            .is_err()
        {
            return;
        }
        slot.configured = Some((out_w, out_h, fps));
        slot.force_idr = true;
        slot.params = ParameterSets::default();
        let params = DesktopParams {
            stream,
            codec: ctx.codec.kind().into_wire(),
            size: [out_w, out_h],
            points: [out_w as f32, out_h as f32],
            max_fps: fps as f32,
            bitrate_bps,
            full_range: true,
            flipped: false,
            cursor_in_video: frame.cursor_in_video,
        };
        let _ = ctx.link.duplex.send_control(&HostMsg::DisplayStream {
            stream,
            params: Some(params),
        });
    }

    let force_idr_now = slot.force_idr;
    slot.bitstream.clear();
    let Some(enc) = slot.encoder.as_mut() else {
        return;
    };
    if enc
        .encode_frame(&frame, crop, force_idr_now, &mut slot.bitstream)
        .is_err()
    {
        return;
    }
    slot.force_idr = false;
    slot.last_content_seq = frame.content_seq;
    slot.last_send = Some(Instant::now());

    let split = inspect_access_unit(
        ctx.codec.kind(),
        &slot.bitstream,
        &mut slot.params,
        &mut slot.param_scratch,
    );
    if split.params_changed {
        let _ = ctx.link.duplex.send_control(&HostMsg::DecoderConfig {
            stream,
            codec: ctx.codec.kind().into_wire(),
            config: slot.params.as_bytes().to_vec(),
        });
    }
    let frame_num = slot.frame_index;
    slot.frame_index = slot.frame_index.wrapping_add(1);
    let meta = FrameMeta {
        stream,
        frame: frame_num,
        slice: 0,
        key: split.keyframe,
        tracking_sample: 0,
        target_display: 0,
        sent: now_ns(),
        eye_poses: [Pose::IDENTITY, Pose::IDENTITY],
        slices: vec![Rect {
            x: 0,
            y: 0,
            w: out_w,
            h: out_h,
        }],
    };
    let _ = ctx.link.send_unit(&meta, &slot.bitstream, ctx.parity);
}

fn reconcile_lifted_windows(
    link: &HostLink,
    backend: &dyn DesktopBackend,
    state: &Mutex<SharedState>,
    active_display_streams: &[u8],
) {
    let displays = backend.display_rects();
    let windows = backend.windows();
    let (changed_list, dropped_streams) = {
        let mut guard = state.lock().unwrap();
        let mut changed = false;
        let mut dropped = Vec::new();
        let mut kept = Vec::with_capacity(guard.lifted.len());
        let entries = std::mem::take(&mut guard.lifted);
        for mut entry in entries {
            let shown = active_display_streams.contains(&entry.parent_stream)
                || window_index(entry.crop_stream)
                    .and_then(|idx| guard.window_slots.get(usize::from(idx)))
                    .is_some_and(|s| s.wish.is_some_and(|w| w.enabled));
            if !shown {
                kept.push(entry);
                continue;
            }
            match locate_window(&windows, entry.window_id, &displays, entry.parent_stream) {
                Some((win, disp, clipped)) => {
                    if entry.parent_stream != disp.stream
                        || entry.bounds_uv != clipped.bounds_uv
                        || entry.size_px != clipped.size_px
                        || entry.points != clipped.points
                        || entry.title != win.title
                    {
                        entry.parent_stream = disp.stream;
                        entry.bounds_uv = clipped.bounds_uv;
                        entry.size_px = clipped.size_px;
                        entry.points = clipped.points;
                        entry.title.clone_from(&win.title);
                        changed = true;
                    }
                    kept.push(entry);
                }
                None => {
                    changed = true;
                    dropped.push(entry.crop_stream);
                    if let Some(idx) = window_index(entry.crop_stream) {
                        if let Some(slot) = guard.window_slots.get_mut(usize::from(idx)) {
                            slot.wish = None;
                            slot.stop();
                        }
                    }
                }
            }
        }
        guard.lifted = kept;
        let list = changed.then(|| {
            guard
                .lifted
                .iter()
                .map(TrackedWindow::to_proto)
                .collect::<Vec<_>>()
        });
        (list, dropped)
    };
    for stream in dropped_streams {
        let _ = link.duplex.send_control(&HostMsg::DisplayStream {
            stream,
            params: None,
        });
    }
    if let Some(list) = changed_list {
        let _ = link.duplex.send_control(&HostMsg::Windows(list));
    }
}

fn desktop_bitrate_bps(width: u32, height: u32, fps: u32) -> u64 {
    let pixels_per_sec = u64::from(width) * u64::from(height) * u64::from(fps.max(1));
    let ref_pps = 3840u64 * 2160 * 60;
    let scaled = (40_000_000u128 * u128::from(pixels_per_sec) / u128::from(ref_pps)) as u64;
    scaled.clamp(6_000_000, DEFAULT_DESKTOP_BITRATE_BPS.max(40_000_000))
}
