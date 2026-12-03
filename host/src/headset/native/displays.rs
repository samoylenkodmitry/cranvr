//! The Mac's displays as panels in the headset.
//!
//! The client shows each display as a panel of its own. Each display is one video stream with the
//! pictures of one capture (see `desktop.rs`). The first display, the Mac's main display or the
//! virtual display that the host was started with, exists from the start. The client can add more:
//! the host then makes a virtual display of 1920 x 1080 points, to the right of the Mac's others,
//! and removes it when the client asks, or when the client leaves. Four displays at most.
//!
//! A display costs only while a client shows it. The client names the displays that it shows with
//! `ClientMsg::DisplayWish`. A display with no wish has no capture, no encoder and sends nothing,
//! not even its cursor. This file counts, for each look at the displays, what they captured, encoded
//! and sent, and writes the sums to the log, so a run can prove that a game with no display shown
//! costs the Mac nothing.
//!
//! Each added display lives in a helper process (see `virtual_display.rs`). Making one takes
//! seconds, so a request for one runs on a thread of its own.

use super::{
    desktop::{CropRequest, Desktop, DisplayCounts, Options},
    Session,
};
use crate::{
    desktop_layer::LayerState,
    virtual_display::{self, DisplayProcess},
    window_list::{self, DisplayRect},
};
use cranvr_proto::message::{
    display_index, display_stream, window_index, window_stream, CutoutImage, CutoutRequest, DesktopWish, DisplayInfo, DisplayList, DisplayRequest,
    HostMsg, LiftedWindow, Mouse, WindowRequest, WindowTarget, DESKTOP_STREAM, MAX_DISPLAYS, MAX_WINDOWS,
};
use log::{info, warn};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};

/// The size in points of a display that the client adds. With HiDPI it has 3840 x 2160 pixels.
const ADDED_SIZE: [u32; 2] = [1920, 1080];
/// How often the manager looks at the layer's flags, the game and the list
const LOOK_EVERY: Duration = Duration::from_millis(50);
/// How often it checks that the added displays still exist
const ALIVE_EVERY: Duration = Duration::from_secs(1);
/// How often lifted window bounds are polled via `CGWindowListCopyWindowInfo` (only while at least
/// one lifted window is shown: its parent display runs or its crop wish is on).
const WINDOWS_EVERY: Duration = Duration::from_millis(100);
/// How often it writes what the displays did into the log. `CRANVR_DISPLAYS_LOG_SECS` changes it, so a
/// test can look at short windows.
fn log_every() -> Duration {
    std::env::var("CRANVR_DISPLAYS_LOG_SECS").ok().and_then(|v| v.parse::<f64>().ok()).filter(|s| *s >= 0.2).map_or(Duration::from_secs(5), Duration::from_secs_f64)
}

/// One display and what belongs to it.
struct Slot {
    desktop: Desktop,
    /// What the display's own loops share with the manager. The manager copies it to the host's
    /// shared layer state, because the frame loop wants one answer for all the displays.
    layer: Arc<LayerState>,
    /// The helper that holds an added display. The first display has none, and nor has a display of
    /// a test (`CRANVR_DISPLAY_TEST=main`), which shows the main display again.
    process: Option<DisplayProcess>,
    /// The client added this display and can remove it
    removable: bool,
    name: String,
    /// The display's ID when the host knows it, for the size and for the check that it still exists
    display_id: Option<u32>,
    /// Checks in a row that found the display gone
    missing: u8,
}

/// One lifted Mac window tracked by the host.
#[derive(Clone, Debug, PartialEq)]
struct TrackedWindow {
    window_id: u32,
    pid: i32,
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

#[derive(Default)]
struct LiftedWindows {
    entries: Vec<TrackedWindow>,
    wishes: [Option<DesktopWish>; MAX_WINDOWS as usize],
}

impl LiftedWindows {
    fn is_entry_shown(&self, entry: &TrackedWindow, running_displays: &[u8]) -> bool {
        running_displays.contains(&entry.parent_stream)
            || window_index(entry.crop_stream)
                .and_then(|idx| self.wishes[usize::from(idx)])
                .is_some_and(|w| w.enabled)
    }

    fn any_shown(&self, running_displays: &[u8]) -> bool {
        self.entries.iter().any(|entry| self.is_entry_shown(entry, running_displays))
    }

    /// Reconciles currently shown lifted windows against a fresh `CGWindowListCopyWindowInfo`
    /// snapshot, leaving hidden windows untouched until they show again.
    fn apply_poll(&mut self, all: &[window_list::WindowInfo], displays: &[DisplayRect], running_displays: &[u8]) -> Option<Vec<LiftedWindow>> {
        let mut changed = false;
        let mut kept = Vec::with_capacity(self.entries.len());
        let entries = std::mem::take(&mut self.entries);
        for mut entry in entries {
            if !self.is_entry_shown(&entry, running_displays) {
                kept.push(entry);
                continue;
            }
            match window_list::locate_window(all, entry.window_id, displays, entry.parent_stream) {
                Some((win, disp, clipped)) => {
                    let moved_or_resized = entry.parent_stream != disp.stream
                        || entry.bounds_uv != clipped.bounds_uv
                        || entry.size_px != clipped.size_px
                        || entry.points != clipped.points
                        || entry.title != win.title;
                    if moved_or_resized {
                        entry.parent_stream = disp.stream;
                        entry.bounds_uv = clipped.bounds_uv;
                        entry.size_px = clipped.size_px;
                        entry.points = clipped.points;
                        entry.title.clone_from(&win.title);
                        entry.pid = win.pid;
                        info!(
                            "Native window {} ({:?}): bounds uv=[{:.3},{:.3},{:.3},{:.3}] px={}x{} pts={}x{} on display {}",
                            entry.window_id,
                            entry.title,
                            entry.bounds_uv[0],
                            entry.bounds_uv[1],
                            entry.bounds_uv[2],
                            entry.bounds_uv[3],
                            entry.size_px[0],
                            entry.size_px[1],
                            entry.points[0],
                            entry.points[1],
                            entry.parent_stream - DESKTOP_STREAM + 1,
                        );
                        changed = true;
                    }
                    kept.push(entry);
                }
                None => {
                    info!("Native window {} ({:?}): closed, removing panel", entry.window_id, entry.title);
                    if let Some(idx) = window_index(entry.crop_stream).map(usize::from) {
                        self.wishes[idx] = None;
                    }
                    changed = true;
                }
            }
        }
        self.entries = kept;
        changed.then(|| self.entries.iter().map(TrackedWindow::to_proto).collect())
    }
}

/// The displays of one session.
pub(super) struct Displays {
    base: Options,
    session: Weak<Session>,
    slots: Mutex<Vec<Slot>>,
    windows: Mutex<LiftedWindows>,
    /// Number of `CGWindowListCopyWindowInfo` polls done by `refresh_windows`
    window_polls: AtomicU64,
    /// A request to add a display is in progress
    adding: AtomicBool,
    /// What went wrong with the last request, in plain words, until the next request
    notice: Mutex<Option<String>>,
    /// What the displays that were removed had done
    retired: Mutex<DisplayCounts>,
    stop: AtomicBool,
}

/// Each display of this host that macOS keeps apart needs its own serial number. Two hosts that run
/// together (a test host beside the app's) must not share one, so the number starts from the
/// process's own.
fn next_serial() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    1000 + (std::process::id() % 40_000) * 16 + NEXT.fetch_add(1, Ordering::Relaxed) % 16
}

impl Displays {
    /// Makes the first display and starts the manager's thread. It ends with the session or with
    /// `stop`.
    pub(super) fn start(options: Options, session: Arc<Session>) -> Arc<Self> {
        let first = Slot::new(&options, &session, None, if options.display_id.is_some() { "Virtual display" } else { "Mac display" }.to_string());
        let displays = Arc::new(Self {
            base: options,
            session: Arc::downgrade(&session),
            slots: Mutex::new(vec![first]),
            windows: Mutex::new(LiftedWindows::default()),
            window_polls: AtomicU64::new(0),
            adding: AtomicBool::new(false),
            notice: Mutex::new(None),
            retired: Mutex::new(DisplayCounts::default()),
            stop: AtomicBool::new(false),
        });
        let (d, s) = (Arc::clone(&displays), session);
        thread::Builder::new().name("native-displays".into()).spawn(move || manage(&d, &s)).ok();
        displays
    }

    /// Ends the displays: every capture stops and each added display goes away.
    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let slots = std::mem::take(&mut *self.slots.lock().unwrap());
        for slot in slots {
            slot.retire(&mut self.retired.lock().unwrap());
        }
        self.base.layer.active.store(false, Ordering::Relaxed);
    }

    /// The client asks for the video of a display or standalone lifted-window crop stream, or stops it.
    pub(super) fn on_wish(&self, stream: u8, wish: DesktopWish, session: &Session) {
        if display_index(stream).is_some() {
            let turned_on = {
                let slots = self.slots.lock().unwrap();
                match slots.iter().find(|slot| slot.desktop.stream() == stream) {
                    Some(slot) => {
                        let was_wished = slot.desktop.is_display_wished();
                        slot.desktop.on_wish(wish, session);
                        wish.enabled && !was_wished
                    }
                    None => {
                        info!("Native displays: the client wishes the video of stream {stream}, and no display has it");
                        false
                    }
                }
            };
            if turned_on {
                // Refresh lifted windows on this display immediately so panels never show stale
                // bounds for up to WINDOWS_EVERY after returning from hidden state or a game.
                self.refresh_windows(session, Some(stream));
            }
            return;
        }
        if let Some(idx) = window_index(stream).map(usize::from) {
            if !self.base.enabled {
                session.link.duplex.send_control(&HostMsg::DisplayStream { stream, params: None }).ok();
                return;
            }
            info!(
                "Native window stream {stream}: the client {} the crop stream at up to {} pixels across and {} pictures a second",
                if wish.enabled { "asks for" } else { "stops" },
                wish.max_width,
                wish.max_fps
            );
            let (exists, turned_on) = {
                let mut windows = self.windows.lock().unwrap();
                let was_enabled = windows.wishes[idx].is_some_and(|w| w.enabled);
                windows.wishes[idx] = wish.enabled.then_some(wish);
                (windows.entries.iter().any(|w| w.crop_stream == stream), wish.enabled && !was_enabled)
            };
            if turned_on && exists {
                self.refresh_windows(session, None);
            }
            let still_exists = self.windows.lock().unwrap().entries.iter().any(|w| w.crop_stream == stream);
            if !still_exists {
                session.link.duplex.send_control(&HostMsg::DisplayStream { stream, params: None }).ok();
            }
            self.sync_crops();
        }
    }

    pub(super) fn on_mouse(&self, stream: u8, mouse: Mouse) {
        if let Some(slot) = self.slots.lock().unwrap().iter().find(|slot| slot.desktop.stream() == stream) {
            slot.desktop.on_mouse(mouse);
        }
    }

    pub(super) fn request_key_frame(&self, stream: u8) {
        if display_index(stream).is_some() {
            if let Some(slot) = self.slots.lock().unwrap().iter().find(|slot| slot.desktop.stream() == stream) {
                slot.desktop.request_key_frame();
            }
            return;
        }
        if window_index(stream).is_some() {
            let parent = self.windows.lock().unwrap().entries.iter().find(|w| w.crop_stream == stream).map(|w| w.parent_stream);
            if let Some(parent_stream) = parent {
                if let Some(slot) = self.slots.lock().unwrap().iter().find(|slot| slot.desktop.stream() == parent_stream) {
                    slot.desktop.request_crop_key_frame(stream);
                }
            }
        }
    }

    /// Every display's and crop stream's next picture is a key frame, as after the headset's app returned.
    pub(super) fn request_key_frames(&self) {
        let crop_pairs: Vec<(u8, u8)> = self.windows.lock().unwrap().entries.iter().map(|w| (w.parent_stream, w.crop_stream)).collect();
        let slots = self.slots.lock().unwrap();
        for slot in slots.iter() {
            slot.desktop.request_key_frame();
            for &(parent, crop) in &crop_pairs {
                if parent == slot.desktop.stream() {
                    slot.desktop.request_crop_key_frame(crop);
                }
            }
        }
    }

    /// Handles a client lifted-window request: probe under the ray, lift, drop or raise/focus.
    pub(super) fn on_window_request(&self, request: WindowRequest, session: &Session) {
        if !self.base.enabled {
            if matches!(request, WindowRequest::Probe { .. }) {
                session.link.duplex.send_control(&HostMsg::WindowTarget(None)).ok();
            }
            return;
        }
        match request {
            WindowRequest::Probe { stream, at } => {
                let target = self.probe_window(stream, at);
                session.link.duplex.send_control(&HostMsg::WindowTarget(target)).ok();
            }
            WindowRequest::Lift { stream, at } => {
                let Some(display) = self.display_rects().into_iter().find(|d| d.stream == stream) else {
                    info!("Native displays: lift on unknown display stream {stream}");
                    return;
                };
                let all = window_list::on_screen_windows();
                let Some((win, clipped)) = window_list::pick_at(&all, &display, at) else {
                    info!("Native displays: no liftable window at ({:.3}, {:.3}) on display {}", at[0], at[1], stream - DESKTOP_STREAM + 1);
                    return;
                };
                let mut windows = self.windows.lock().unwrap();
                if let Some(existing) = windows.entries.iter().find(|w| w.window_id == win.id) {
                    let (id, pid, title) = (existing.window_id, existing.pid, existing.title.clone());
                    let proto: Vec<LiftedWindow> = windows.entries.iter().map(TrackedWindow::to_proto).collect();
                    drop(windows);
                    window_list::raise_window(id, pid, &title);
                    session.link.duplex.send_control(&HostMsg::Windows(proto)).ok();
                    return;
                }
                let Some(crop_stream) = (0..MAX_WINDOWS)
                    .map(window_stream)
                    .find(|s| !windows.entries.iter().any(|w| w.crop_stream == *s))
                else {
                    info!("Native displays: cannot lift {:?}: at most {MAX_WINDOWS} lifted windows at once", win.title);
                    return;
                };
                let tracked = TrackedWindow {
                    window_id: win.id,
                    pid: win.pid,
                    parent_stream: stream,
                    crop_stream,
                    title: win.title.clone(),
                    bounds_uv: clipped.bounds_uv,
                    size_px: clipped.size_px,
                    points: clipped.points,
                };
                info!(
                    "Native window {}: lifted {:?} (stream {}, display {}, bounds uv=[{:.3},{:.3},{:.3},{:.3}] px={}x{} pts={}x{})",
                    tracked.window_id,
                    tracked.title,
                    tracked.crop_stream,
                    tracked.parent_stream - DESKTOP_STREAM + 1,
                    tracked.bounds_uv[0],
                    tracked.bounds_uv[1],
                    tracked.bounds_uv[2],
                    tracked.bounds_uv[3],
                    tracked.size_px[0],
                    tracked.size_px[1],
                    tracked.points[0],
                    tracked.points[1],
                );
                let (id, pid, title) = (tracked.window_id, tracked.pid, tracked.title.clone());
                windows.entries.push(tracked);
                let proto: Vec<LiftedWindow> = windows.entries.iter().map(TrackedWindow::to_proto).collect();
                drop(windows);
                window_list::raise_window(id, pid, &title);
                self.sync_crops();
                session.link.duplex.send_control(&HostMsg::Windows(proto)).ok();
            }
            WindowRequest::Drop { window_id } => {
                let mut windows = self.windows.lock().unwrap();
                let Some(pos) = windows.entries.iter().position(|w| w.window_id == window_id) else {
                    return;
                };
                let removed = windows.entries.remove(pos);
                if let Some(idx) = window_index(removed.crop_stream).map(usize::from) {
                    windows.wishes[idx] = None;
                }
                info!("Native window {}: dropped {:?}", removed.window_id, removed.title);
                let proto: Vec<LiftedWindow> = windows.entries.iter().map(TrackedWindow::to_proto).collect();
                drop(windows);
                self.sync_crops();
                session.link.duplex.send_control(&HostMsg::Windows(proto)).ok();
            }
            WindowRequest::Focus { window_id } => {
                let target = self.windows.lock().unwrap().entries.iter().find(|w| w.window_id == window_id).map(|w| (w.pid, w.title.clone()));
                if let Some((pid, title)) = target {
                    info!("Native window {window_id}: focusing {title:?}");
                    window_list::raise_window(window_id, pid, &title);
                }
            }
        }
    }

    fn probe_window(&self, stream: u8, at: [f32; 2]) -> Option<WindowTarget> {
        let display = self.display_rects().into_iter().find(|d| d.stream == stream)?;
        let all = window_list::on_screen_windows();
        let (win, clipped) = window_list::pick_at(&all, &display, at)?;
        let windows = self.windows.lock().unwrap();
        if windows.entries.iter().any(|w| w.window_id == win.id) || windows.entries.len() >= usize::from(MAX_WINDOWS) {
            return None;
        }
        Some(WindowTarget { stream, at, window_id: win.id, title: win.title.clone(), size_px: clipped.size_px })
    }

    fn display_rects(&self) -> Vec<DisplayRect> {
        self.slots
            .lock()
            .unwrap()
            .iter()
            .map(|slot| {
                let display_id = slot.display_id.unwrap_or_else(virtual_display::main_display_id);
                let bounds = window_list::display_bounds(display_id);
                let pixels = window_list::display_pixel_size(display_id, bounds);
                DisplayRect { stream: slot.desktop.stream(), display_id, bounds, pixels }
            })
            .collect()
    }

    /// Pushes each display slot's currently wished standalone window crops into its `Desktop`.
    fn sync_crops(&self) {
        let active: Vec<(u8, CropRequest)> = {
            let windows = self.windows.lock().unwrap();
            windows
                .entries
                .iter()
                .filter_map(|w| {
                    let idx = usize::from(window_index(w.crop_stream)?);
                    let wish = windows.wishes[idx].filter(|wish| wish.enabled)?;
                    Some((
                        w.parent_stream,
                        CropRequest {
                            window_id: w.window_id,
                            stream: w.crop_stream,
                            title: w.title.clone(),
                            bounds_uv: w.bounds_uv,
                            points: w.points,
                            wish,
                        },
                    ))
                })
                .collect()
        };
        let slots = self.slots.lock().unwrap();
        for slot in slots.iter() {
            let stream = slot.desktop.stream();
            let crops: Vec<CropRequest> = active.iter().filter(|(parent, _)| *parent == stream).map(|(_, req)| req.clone()).collect();
            slot.desktop.set_crops(crops);
        }
    }

    fn running_displays(&self, force_parent: Option<u8>) -> Vec<u8> {
        let mut streams: Vec<u8> = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .filter(|slot| slot.desktop.is_running() && slot.desktop.is_display_wished())
            .map(|slot| slot.desktop.stream())
            .collect();
        if let Some(stream) = force_parent {
            if !streams.contains(&stream) {
                streams.push(stream);
            }
        }
        streams
    }

    /// Polls `CGWindowListCopyWindowInfo` only while at least one lifted window is shown (its
    /// parent display runs or its crop wish is on) to follow moves, resizes, display changes and
    /// closed windows. Makes zero window-list calls while all lifted windows are hidden.
    fn refresh_windows(&self, session: &Session, force_parent: Option<u8>) {
        let running = self.running_displays(force_parent);
        if !self.windows.lock().unwrap().any_shown(&running) {
            return;
        }
        self.window_polls.fetch_add(1, Ordering::Relaxed);
        let displays = self.display_rects();
        let all = window_list::on_screen_windows();
        let proto = self.windows.lock().unwrap().apply_poll(&all, &displays, &running);
        if let Some(proto) = proto {
            self.sync_crops();
            session.link.duplex.send_control(&HostMsg::Windows(proto)).ok();
        }
    }

    /// Cuts a free-style polygon from one display's full-resolution 4:4:4 capture (falling back to
    /// its newest stream frame), saves the PNG on the Mac, and sends the transparent PNG back to
    /// the headset on a worker thread.
    pub(super) fn on_cutout_request(&self, request: CutoutRequest) {
        let Some(session) = self.session.upgrade() else { return };
        let target = {
            let slots = self.slots.lock().unwrap();
            slots
                .iter()
                .find(|s| s.desktop.stream() == request.stream)
                .map(|s| (s.display_id, s.desktop.latest_frame()))
        };
        let Some((display_id, fallback_frame)) = target else {
            warn!("Native cutout {}: unknown display stream {}", request.id, request.stream);
            session
                .link
                .duplex
                .send_control(&HostMsg::ScreenCutout(CutoutImage {
                    id: request.id,
                    size_px: [0, 0],
                    bounds_uv: [0.0; 4],
                    png: Vec::new(),
                    saved_path: None,
                    error: Some("The display is not available to cut.".to_string()),
                }))
                .ok();
            return;
        };
        thread::Builder::new()
            .name("native-cutout".into())
            .spawn(move || {
                let (buffer, source) = match crate::screen_capture::capture_still_bgra(display_id) {
                    Ok(still) => (Some(still), "4:4:4 BGRA"),
                    Err(e) => {
                        info!("Native cutout {}: still capture fell back to stream frame ({e})", request.id);
                        (fallback_frame, "stream frame")
                    }
                };
                let Some(buffer) = buffer else {
                    warn!("Native cutout {}: display stream {} has no captured frame", request.id, request.stream);
                    session
                        .link
                        .duplex
                        .send_control(&HostMsg::ScreenCutout(CutoutImage {
                            id: request.id,
                            size_px: [0, 0],
                            bounds_uv: [0.0; 4],
                            png: Vec::new(),
                            saved_path: None,
                            error: Some("The display has no active frame to cut.".to_string()),
                        }))
                        .ok();
                    return;
                };
                let result = match crate::cutout::cut_from_pixel_buffer(&buffer, &request.polygon_uv) {
                    Ok(out) => {
                        let dir = crate::cutout::screenshots_dir();
                        let saved_path = match crate::cutout::save_png(&dir, request.id, &out.png) {
                            Ok(path) => {
                                info!(
                                    "Native cutout {}: {}x{} px ({} KB, {source}), saved to {}",
                                    request.id,
                                    out.size_px[0],
                                    out.size_px[1],
                                    out.png.len() / 1024,
                                    path.display()
                                );
                                let path_str = path.to_string_lossy().into_owned();
                                crate::status::emit(serde_json::json!({"type": "saved", "path": path_str}));
                                Some(path_str)
                            }
                            Err(e) => {
                                warn!("Native cutout {}: save failed: {e}", request.id);
                                None
                            }
                        };
                        CutoutImage {
                            id: request.id,
                            size_px: out.size_px,
                            bounds_uv: out.bounds_uv,
                            png: out.png,
                            saved_path,
                            error: None,
                        }
                    }
                    Err(e) => {
                        warn!("Native cutout {} failed: {e}", request.id);
                        CutoutImage {
                            id: request.id,
                            size_px: [0, 0],
                            bounds_uv: [0.0; 4],
                            png: Vec::new(),
                            saved_path: None,
                            error: Some(e),
                        }
                    }
                };
                if let Err(e) = session.link.duplex.send_control(&HostMsg::ScreenCutout(result)) {
                    warn!("Native cutout {}: send failed: {e}", request.id);
                    if matches!(e, cranvr_proto::wire::Error::TooLarge(_)) {
                        session
                            .link
                            .duplex
                            .send_control(&HostMsg::ScreenCutout(CutoutImage {
                                id: request.id,
                                size_px: [0, 0],
                                bounds_uv: [0.0; 4],
                                png: Vec::new(),
                                saved_path: None,
                                error: Some("The cutout image exceeded the protocol size limit.".to_string()),
                            }))
                            .ok();
                    }
                }
            })
            .ok();
    }

    /// The client adds a display or removes one.
    pub(super) fn on_request(self: &Arc<Self>, request: DisplayRequest) {
        *self.notice.lock().unwrap() = None;
        match request {
            DisplayRequest::Add => {
                if self.adding.swap(true, Ordering::SeqCst) {
                    return;
                }
                let displays = Arc::clone(self);
                thread::Builder::new()
                    .name("native-display-add".into())
                    .spawn(move || {
                        displays.add();
                        displays.adding.store(false, Ordering::SeqCst);
                    })
                    .ok();
            }
            DisplayRequest::Remove { stream } => self.remove(stream),
        }
    }

    fn add(&self) {
        let Some(session) = self.session.upgrade() else { return };
        let fail = |text: String| {
            warn!("Native displays: {text}");
            *self.notice.lock().unwrap() = Some(text);
        };
        if !self.base.enabled {
            return fail("This Mac's cranvr runs without the desktop, so it adds no display.".to_string());
        }
        if !virtual_display::is_supported() {
            return fail("This version of macOS cannot make a display for the headset.".to_string());
        }
        // A test that must not rearrange the Mac's displays: the added display shows the main display
        // again, so the streams, the wishes and the pictures run as they do for a virtual display
        if std::env::var("CRANVR_DISPLAY_TEST").is_ok_and(|v| v == "main") {
            let Some(stream) = self.free_stream() else { return fail(format!("The Mac shows {MAX_DISPLAYS} displays at most. Remove one first.")) };
            let name = format!("Display {}", stream - DESKTOP_STREAM + 1);
            info!("Native displays: {name} is a test display: the main display again");
            let slot = Slot::new(&self.base, &session, Some((stream, None)), name);
            self.slots.lock().unwrap().push(slot);
            return;
        }
        let Some(stream) = (1..MAX_DISPLAYS)
            .map(display_stream)
            .find(|stream| !self.slots.lock().unwrap().iter().any(|slot| slot.desktop.stream() == *stream))
        else {
            return fail(format!("The Mac shows {MAX_DISPLAYS} displays at most. Remove one first."));
        };
        match DisplayProcess::start(ADDED_SIZE[0], ADDED_SIZE[1], next_serial()) {
            Ok(process) => {
                info!("Native displays: display {} is new on the Mac: {}", stream - DESKTOP_STREAM + 1, process.describe());
                let name = format!("Display {}", stream - DESKTOP_STREAM + 1);
                let slot = Slot::new(&self.base, &session, Some((stream, Some(process))), name);
                self.slots.lock().unwrap().push(slot);
            }
            Err(e) => fail(format!("The Mac made no display: {e}")),
        }
    }

    /// The lowest stream after the first that no display has.
    fn free_stream(&self) -> Option<u8> {
        (1..MAX_DISPLAYS).map(display_stream).find(|stream| !self.slots.lock().unwrap().iter().any(|slot| slot.desktop.stream() == *stream))
    }

    fn remove(&self, stream: u8) {
        let slot = {
            let mut slots = self.slots.lock().unwrap();
            match slots.iter().position(|slot| slot.desktop.stream() == stream && slot.removable) {
                Some(index) => slots.remove(index),
                None => {
                    info!("Native displays: the client removes stream {stream}, and no added display has it");
                    return;
                }
            }
        };
        info!("Native displays: {} removed at the client's request", slot.name);
        slot.retire(&mut self.retired.lock().unwrap());
    }

    /// The list that the client gets.
    fn list(&self) -> DisplayList {
        let slots = self.slots.lock().unwrap();
        let displays = if self.base.enabled {
            slots
                .iter()
                .map(|slot| DisplayInfo {
                    stream: slot.desktop.stream(),
                    name: slot.name.clone(),
                    points: virtual_display::points_of(slot.display_id.unwrap_or_else(virtual_display::main_display_id)),
                    removable: slot.removable,
                })
                .collect()
        } else {
            Vec::new()
        };
        DisplayList {
            can_add: self.base.enabled && slots.len() < usize::from(MAX_DISPLAYS) && virtual_display::is_supported(),
            displays,
            notice: self.notice.lock().unwrap().clone(),
        }
    }

    /// Removes an added display that macOS no longer has, as when the user removes it in the
    /// system's settings. A capture of a display that left fails for good. A display counts as gone
    /// when two checks in a row miss it: a new display can take a moment to draw.
    fn drop_gone(&self) {
        let active = virtual_display::active_displays();
        if active.is_empty() {
            return;
        }
        let gone: Vec<Slot> = {
            let mut slots = self.slots.lock().unwrap();
            for slot in slots.iter_mut().filter(|slot| slot.process.is_some()) {
                match slot.display_id {
                    Some(id) if !active.contains(&id) => slot.missing = slot.missing.saturating_add(1),
                    _ => slot.missing = 0,
                }
            }
            let (gone, kept): (Vec<Slot>, Vec<Slot>) = std::mem::take(&mut *slots).into_iter().partition(|slot| slot.missing >= 2);
            *slots = kept;
            gone
        };
        for slot in gone {
            warn!("Native displays: {} left the Mac", slot.name);
            *self.notice.lock().unwrap() = Some(format!("{} left the Mac.", slot.name));
            slot.retire(&mut self.retired.lock().unwrap());
        }
    }

    /// What the displays did in all, the removed ones included.
    fn totals(&self) -> (DisplayCounts, usize, usize) {
        let slots = self.slots.lock().unwrap();
        let mut sum = *self.retired.lock().unwrap();
        for slot in slots.iter() {
            let c = slot.desktop.counts();
            sum = DisplayCounts { captured: sum.captured + c.captured, encoded: sum.encoded + c.encoded, sent: sum.sent + c.sent, cursors: sum.cursors + c.cursors };
        }
        (sum, slots.len(), slots.iter().filter(|slot| slot.desktop.is_running()).count())
    }

    /// Copies what the displays tell the host's frame loop: whether any display shows and how many
    /// pictures went out. `owns_panels` is true while the host has displays at all: the client owns
    /// their panels, so the frame loop draws no screen of its own into the eye stream and moves no
    /// mouse with a controller, also while the client shows no display.
    fn mirror(&self, owns_panels: bool) {
        let slots = self.slots.lock().unwrap();
        let mut active = false;
        let mut frames = 0;
        for slot in slots.iter() {
            active |= slot.layer.active.load(Ordering::Relaxed);
            frames += slot.layer.frames.swap(0, Ordering::Relaxed);
        }
        self.base.layer.active.store(active || owns_panels, Ordering::Relaxed);
        self.base.layer.frames.fetch_add(frames, Ordering::Relaxed);
    }
}

impl Slot {
    /// Starts the display's loops. An added display brings its stream and its helper.
    fn new(base: &Options, session: &Arc<Session>, added: Option<(u8, Option<DisplayProcess>)>, name: String) -> Self {
        let layer: Arc<LayerState> = Arc::default();
        let removable = added.is_some();
        let (stream, display_id, process) = match added {
            Some((stream, Some(process))) => (stream, Some(process.id), Some(process)),
            // A test display shows the main display again
            Some((stream, None)) => (stream, base.display_id, None),
            None => (DESKTOP_STREAM, base.display_id, None),
        };
        let options = Options { layer: Arc::clone(&layer), stream, display_id, ..base.clone() };
        Self { desktop: Desktop::start(options, Arc::clone(session)), layer, process, removable, name, display_id, missing: 0 }
    }

    /// The display is gone: its loops end, its helper ends and its counts stay in `retired`.
    fn retire(self, retired: &mut DisplayCounts) {
        self.desktop.stop();
        let c = self.desktop.counts();
        *retired = DisplayCounts { captured: retired.captured + c.captured, encoded: retired.encoded + c.encoded, sent: retired.sent + c.sent, cursors: retired.cursors + c.cursors };
    }
}

/// The manager's loop: the game's state and the list go to the client when they change, the added
/// displays are checked and the counts go to the log.
/// How many displays a session of a test host starts with, the first included. A headset on a desk
/// has no hand to press Add display, so a test of several displays sets `CRANVR_DISPLAY_TEST_COUNT`.
/// It counts only beside `CRANVR_DISPLAY_TEST=main`, whose displays show the main display again: a
/// test never makes a real display this way.
fn test_display_count() -> usize {
    if !std::env::var("CRANVR_DISPLAY_TEST").is_ok_and(|v| v == "main") {
        return 1;
    }
    std::env::var("CRANVR_DISPLAY_TEST_COUNT").ok().and_then(|v| v.parse().ok()).map_or(1, |count: usize| count.clamp(1, usize::from(MAX_DISPLAYS)))
}

fn manage(displays: &Displays, session: &Session) {
    for _ in 1..test_display_count() {
        displays.add();
    }
    let mut game_sent: Option<bool> = None;
    let mut list_sent: Option<DisplayList> = None;
    let (mut alive_at, mut windows_at, mut log_at) = (Instant::now(), Instant::now(), Instant::now());
    let mut seen = DisplayCounts::default();
    let mut seen_polls = 0u64;
    let log_every = log_every();
    let send = |message: &HostMsg| session.link.duplex.send_control(message).ok();
    while !displays.stop.load(Ordering::Relaxed) && !*session.stopped.lock().unwrap() {
        thread::sleep(LOOK_EVERY);
        let game = displays.base.layer.game.load(Ordering::Relaxed);
        displays.mirror(displays.base.enabled);
        if game_sent != Some(game) {
            game_sent = Some(game);
            send(&HostMsg::GameRuns(game));
        }
        let list = displays.list();
        if list_sent.as_ref() != Some(&list) {
            send(&HostMsg::Displays(list.clone()));
            list_sent = Some(list);
        }
        if windows_at.elapsed() >= WINDOWS_EVERY {
            windows_at = Instant::now();
            displays.refresh_windows(session, None);
        }
        if alive_at.elapsed() >= ALIVE_EVERY {
            alive_at = Instant::now();
            displays.drop_gone();
        }
        if log_at.elapsed() >= log_every {
            log_at = Instant::now();
            let (now, known, shown) = displays.totals();
            let polls = displays.window_polls.load(Ordering::Relaxed);
            let d = |a: u64, b: u64| a.saturating_sub(b);
            info!(
                "Native displays: {known} known, {shown} shown, {}; in the last {:.1} s: {} pictures captured, {} encoded, {} sent, {} cursor datagrams sent, {} window polls",
                if game { "a game runs" } else { "no game runs" },
                log_every.as_secs_f64(),
                d(now.captured, seen.captured),
                d(now.encoded, seen.encoded),
                d(now.sent, seen.sent),
                d(now.cursors, seen.cursors),
                d(polls, seen_polls),
            );
            seen = now;
            seen_polls = polls;
        }
    }
}

impl crate::mac_capture::DisplayLookup for Displays {
    fn display_for_stream(&self, stream: u8) -> Option<crate::mac_capture::DisplaySource> {
        let slots = self.slots.lock().unwrap();
        slots.iter().find(|s| s.desktop.stream() == stream).map(|s| crate::mac_capture::DisplaySource {
            display_id: s.display_id,
            latest_frame: s.desktop.latest_frame(),
        })
    }

    fn active_display(&self) -> Option<(u8, crate::mac_capture::DisplaySource)> {
        let slots = self.slots.lock().unwrap();
        let chosen = slots.iter().find(|s| s.desktop.is_running()).or_else(|| slots.first())?;
        Some((
            chosen.desktop.stream(),
            crate::mac_capture::DisplaySource {
                display_id: chosen.display_id,
                latest_frame: chosen.desktop.latest_frame(),
            },
        ))
    }
}

#[cfg(test)]
#[path = "../../tests/native_displays.rs"]
mod tests;
