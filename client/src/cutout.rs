//! Free-style screen cutout selection, geometry, PNG decoding and session store.
//!
//! A user enters cutout mode on any shown virtual display from its pointer menu or the hand menu,
//! drags a freehand lasso or rectangle directly over the flat or curved display, and releases to
//! request a masked transparent PNG from the host (`ClientMsg::ScreenCutout`). When the host
//! replies (`HostMsg::ScreenCutout`), this module decodes the PNG into a Cranpose [`ImageBitmap`]
//! and exposes the floating piece for [`crate::cutout_panel`].

use crate::display_panel;
use cranpose::prelude::ImageBitmap;
use cranpose_xr::Pose;
use cranvr_proto::message::{CutoutImage, CutoutRequest, MAX_CUTOUT_POINTS};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Mutex, OnceLock,
    },
};

/// Maximum number of floating cutout pieces kept in VR at one time (bounded for OpenXR layer budgets).
pub const MAX_CUTOUTS: usize = 8;
/// Minimum normalized width or height of a completed selection so accidental clicks are ignored.
pub const MIN_SELECTION_SPAN: f32 = 0.015;
/// Minimum UV distance between consecutive freehand points during drag.
const MIN_FREEHAND_STEP: f32 = 0.004;
/// How far in front of the display a newly cut piece spawns, in meters (8 cm).
pub const CUTOUT_SPAWN_LIFT_M: f32 = 0.08;
/// Physical width bounds for a floating cutout piece, in meters.
pub const CUTOUT_WIDTH_RANGE: [f32; 2] = [0.16, 3.0];
/// Maximum default height on spawn so tall vertical cutouts stay comfortable to read, in meters.
const DEFAULT_MAX_SPAWN_HEIGHT_M: f32 = 1.4;
const DEFAULT_MIN_SPAWN_WIDTH_M: f32 = 0.24;
const DEFAULT_MAX_SPAWN_WIDTH_M: f32 = 2.0;

/// Selection tool used while cutting or recording a region from a virtual display.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShapeMode {
    /// Drag any free-style closed loop to cut out a floating PNG.
    #[default]
    Freehand,
    /// Drag opposite corners of an axis-aligned rectangle to cut out a floating PNG.
    Rectangle,
    /// Drag opposite corners of an axis-aligned rectangle to record a cropped MP4 video on Mac.
    RecordCrop,
}

/// Completed, validated selection ready to send to the host.
#[derive(Clone, Debug, PartialEq)]
pub struct FinishedSelection {
    pub polygon_uv: Vec<[f32; 2]>,
    pub bounds_uv: [f32; 4],
}

/// In-progress pointer selection on one virtual display.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SelectionDraft {
    pub mode: ShapeMode,
    pub drawing: bool,
    anchor: Option<[f32; 2]>,
    current: Option<[f32; 2]>,
    points: Vec<[f32; 2]>,
}

impl SelectionDraft {
    /// Starts a new stroke at normalized display coordinates `uv`.
    pub fn begin(&mut self, uv: [f32; 2]) {
        let p = clamp_uv(uv);
        self.drawing = true;
        self.anchor = Some(p);
        self.current = Some(p);
        self.points.clear();
        self.points.push(p);
    }

    /// Extends the active stroke to normalized display coordinates `uv`.
    pub fn drag(&mut self, uv: [f32; 2]) {
        if !self.drawing {
            return;
        }
        let p = clamp_uv(uv);
        self.current = Some(p);
        if self.mode == ShapeMode::Freehand {
            let far_enough = self.points.last().is_none_or(|last| dist_sq(*last, p) >= MIN_FREEHAND_STEP * MIN_FREEHAND_STEP);
            if far_enough && self.points.len() < 4096 {
                self.points.push(p);
            }
        }
    }

    /// Cancels the current in-progress stroke without leaving cutout mode.
    pub fn reset_stroke(&mut self) {
        self.drawing = false;
        self.anchor = None;
        self.current = None;
        self.points.clear();
    }

    /// Returns the live preview vertices in normalized `[u, v]` coordinates for rendering.
    pub fn preview_polygon(&self) -> Vec<[f32; 2]> {
        if !self.drawing {
            return Vec::new();
        }
        match self.mode {
            ShapeMode::Freehand => self.points.clone(),
            ShapeMode::Rectangle | ShapeMode::RecordCrop => match (self.anchor, self.current) {
                (Some(a), Some(b)) => rect_polygon(a, b).to_vec(),
                _ => Vec::new(),
            },
        }
    }

    /// Finishes the current stroke, returning a simplified closed polygon when large enough.
    pub fn finish(&mut self) -> Option<FinishedSelection> {
        if !self.drawing {
            return None;
        }
        let raw = match self.mode {
            ShapeMode::Freehand => self.points.clone(),
            ShapeMode::Rectangle | ShapeMode::RecordCrop => match (self.anchor, self.current) {
                (Some(a), Some(b)) => rect_polygon(a, b).to_vec(),
                _ => Vec::new(),
            },
        };
        self.reset_stroke();
        if raw.len() < 3 {
            return None;
        }
        let bounds = bounds_of(&raw)?;
        if (bounds[2] - bounds[0]) < MIN_SELECTION_SPAN || (bounds[3] - bounds[1]) < MIN_SELECTION_SPAN {
            return None;
        }
        let polygon_uv = simplify_to_limit(&raw, MAX_CUTOUT_POINTS);
        if polygon_uv.len() < 3 {
            return None;
        }
        Some(FinishedSelection { polygon_uv, bounds_uv: bounds })
    }
}

fn clamp_uv(uv: [f32; 2]) -> [f32; 2] {
    [uv[0].clamp(0.0, 1.0), uv[1].clamp(0.0, 1.0)]
}

fn dist_sq(a: [f32; 2], b: [f32; 2]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    dx * dx + dy * dy
}

fn rect_polygon(a: [f32; 2], b: [f32; 2]) -> [[f32; 2]; 4] {
    let u0 = a[0].min(b[0]);
    let v0 = a[1].min(b[1]);
    let u1 = a[0].max(b[0]);
    let v1 = a[1].max(b[1]);
    [[u0, v0], [u1, v0], [u1, v1], [u0, v1]]
}

fn bounds_of(points: &[[f32; 2]]) -> Option<[f32; 4]> {
    let mut iter = points.iter().copied();
    let first = iter.next()?;
    let (mut u0, mut v0, mut u1, mut v1) = (first[0], first[1], first[0], first[1]);
    for [u, v] in iter {
        u0 = u0.min(u);
        v0 = v0.min(v);
        u1 = u1.max(u);
        v1 = v1.max(v);
    }
    Some([u0, v0, u1, v1])
}

/// Simplifies a polyline with Ramer-Douglas-Peucker until its length fits within `max_points`.
pub fn simplify_to_limit(points: &[[f32; 2]], max_points: usize) -> Vec<[f32; 2]> {
    let max_points = max_points.max(3);
    if points.len() <= max_points {
        return points.to_vec();
    }
    let mut eps = 0.001_f32;
    for _ in 0..16 {
        let reduced = rdp(points, eps);
        if reduced.len() <= max_points {
            return reduced;
        }
        eps *= 1.6;
    }
    // Uniform stride fallback if a noisy path still exceeds the vertex cap.
    let step = points.len() as f32 / max_points as f32;
    (0..max_points).map(|i| points[((i as f32 * step).floor() as usize).min(points.len() - 1)]).collect()
}

fn rdp(points: &[[f32; 2]], eps: f32) -> Vec<[f32; 2]> {
    if points.len() <= 2 {
        return points.to_vec();
    }
    let first = points[0];
    let last = points[points.len() - 1];
    let mut best_idx = 0usize;
    let mut best_dist = -1.0_f32;
    for (i, &pt) in points.iter().enumerate().skip(1).take(points.len() - 2) {
        let d = point_segment_dist(pt, first, last);
        if d > best_dist {
            best_dist = d;
            best_idx = i;
        }
    }
    if best_dist > eps {
        let mut left = rdp(&points[..=best_idx], eps);
        let right = rdp(&points[best_idx..], eps);
        left.pop();
        left.extend_from_slice(&right);
        left
    } else {
        vec![first, last]
    }
}

fn point_segment_dist(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 1e-12 {
        return dist_sq(p, a).sqrt();
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len_sq).clamp(0.0, 1.0);
    let proj = [a[0] + t * dx, a[1] + t * dy];
    dist_sq(p, proj).sqrt()
}

/// Computes the initial 3D pose and physical width in meters for a cutout taken from `bounds_uv`
/// (in the display panel's visible UV space) on a flat or curved display panel, lifted 8 cm
/// toward the viewer so it peels off the screen.
pub fn spawn_pose_and_width(
    panel_pose: &Pose,
    panel_size_m: [f32; 2],
    curve_radius: Option<f32>,
    bounds_uv: [f32; 4],
) -> (Pose, f32) {
    let center = [(bounds_uv[0] + bounds_uv[2]) * 0.5, (bounds_uv[1] + bounds_uv[3]) * 0.5];
    let pose = display_panel::surface_point_pose(panel_pose, panel_size_m, center, curve_radius, CUTOUT_SPAWN_LIFT_M);
    let raw_w = (bounds_uv[2] - bounds_uv[0]).abs() * panel_size_m[0];
    let raw_h = ((bounds_uv[3] - bounds_uv[1]).abs() * panel_size_m[1]).max(1e-4);
    let aspect = (raw_w / raw_h).max(0.15);
    let width = raw_w
        .clamp(DEFAULT_MIN_SPAWN_WIDTH_M, DEFAULT_MAX_SPAWN_WIDTH_M)
        .min(DEFAULT_MAX_SPAWN_HEIGHT_M * aspect)
        .clamp(CUTOUT_WIDTH_RANGE[0], CUTOUT_WIDTH_RANGE[1]);
    (pose, width)
}

/// Optional launch extra `cutout_test` (`star` or `U1,V1;U2,V2;U3,V3...`) for automated desk
/// headset proofs: requests a free-style cutout on Display 1 once its video stream is visible.
pub fn cutout_on_launch() -> Option<FinishedSelection> {
    let args = crate::launch::args();
    let raw = args.string("cutout_test")?.trim();
    let poly: Vec<[f32; 2]> = if raw == "star" {
        // 5-point star centered on the display to prove non-convex free-style transparency.
        (0..10)
            .map(|i| {
                let angle = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                let r = if i % 2 == 0 { 0.30 } else { 0.13 };
                [0.5 + r * angle.cos(), 0.5 + r * 1.45 * angle.sin()]
            })
            .collect()
    } else {
        raw.split(';')
            .map(|pair| {
                let (u, v) = pair.split_once(',')?;
                let (u, v) = (u.trim().parse::<f32>().ok()?, v.trim().parse::<f32>().ok()?);
                (u.is_finite() && v.is_finite()).then(|| [u.clamp(0.0, 1.0), v.clamp(0.0, 1.0)])
            })
            .collect::<Option<Vec<_>>>()?
    };
    if poly.len() < 3 {
        return None;
    }
    let bounds_uv = bounds_of(&poly)?;
    Some(FinishedSelection { polygon_uv: poly, bounds_uv })
}

/// Concentric cylinder radius and arc width for an overlay panel lifted `lift_m` inward in front
/// of a display of `width_m` meters and optional `curve_radius` meters, keeping identical angular
/// span from edge to edge.
pub fn overlay_geometry(width_m: f32, curve_radius: Option<f32>, lift_m: f32) -> (f32, Option<f32>) {
    match curve_radius.filter(|r| r.is_finite() && *r > lift_m + 0.05) {
        Some(r) => {
            let inner_r = (r - lift_m).max(0.2);
            (width_m * (inner_r / r), Some(inner_r))
        }
        None => (width_m, None),
    }
}

/// Decodes a lossless PNG into an RGBA8 Cranpose [`ImageBitmap`].
pub fn decode_png_bitmap(bytes: &[u8]) -> Result<(ImageBitmap, [u32; 2]), String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| format!("Invalid cutout PNG header: {e}"))?;
    let buf_len = reader.output_buffer_size().ok_or("Cutout PNG size overflow.")?;
    let mut buf = vec![0u8; buf_len];
    let info = reader.next_frame(&mut buf).map_err(|e| format!("Invalid cutout PNG frame: {e}"))?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(info.width as usize * info.height as usize * 4);
            for rgb in buf.as_chunks::<3>().0 {
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            out
        }
        other => return Err(format!("Unsupported cutout PNG color type {other:?}.")),
    };
    let bitmap = ImageBitmap::from_rgba8(info.width, info.height, rgba).map_err(|e| format!("Bitmap creation failed: {e}"))?;
    Ok((bitmap, [info.width, info.height]))
}

/// One floating transparent cutout screenshot placed in VR space.
#[derive(Clone)]
pub struct CutoutPiece {
    pub id: u32,
    pub bitmap: ImageBitmap,
    pub size_px: [u32; 2],
    pub aspect: f32,
    pub pose: Pose,
    pub width: f32,
    pub saved_path: Option<String>,
    pub visible: bool,
}

/// Compact summary for hand-menu rows and headset page updates (cheap to clone and compare).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutoutSummary {
    pub id: u32,
    pub size_px: [u32; 2],
    pub visible: bool,
    pub saved_name: Option<String>,
}

/// A status notice produced by a cutout action, tagged with a monotonic id and the display stream
/// that started it so that display's under-display pyramid can show the toast without opening the
/// hand menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutoutNotice {
    pub id: u32,
    pub stream: Option<u8>,
    pub text: String,
}

#[derive(Clone, Copy)]
struct PendingCutout {
    stream: u8,
    pose: Pose,
    width_m: f32,
}

#[derive(Default)]
struct StoreInner {
    selecting_stream: Option<u8>,
    pending: HashMap<u32, PendingCutout>,
    pieces: Vec<CutoutPiece>,
    in_game: bool,
    game_visible: BTreeSet<u32>,
    notice: Option<CutoutNotice>,
    next_notice_id: u32,
}

impl StoreInner {
    fn set_notice(&mut self, stream: Option<u8>, text: String) {
        self.next_notice_id = self.next_notice_id.wrapping_add(1).max(1);
        self.notice = Some(CutoutNotice { id: self.next_notice_id, stream, text });
    }

    fn is_piece_visible(&self, piece: &CutoutPiece) -> bool {
        if self.in_game {
            self.game_visible.contains(&piece.id)
        } else {
            piece.visible
        }
    }
}

/// Thread-safe session registry of active cutout selection mode and floating VR cutout pieces.
pub struct CutoutStore {
    next_id: AtomicU32,
    generation: AtomicU64,
    inner: Mutex<StoreInner>,
}

impl Default for CutoutStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CutoutStore {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU32::new(1),
            generation: AtomicU64::new(0),
            inner: Mutex::new(StoreInner::default()),
        }
    }

    fn bump(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Starts cutout selection mode on display `stream`.
    pub fn start_selecting(&self, stream: u8) {
        let mut inner = self.inner.lock().unwrap();
        inner.selecting_stream = Some(stream);
        inner.notice = None;
        drop(inner);
        self.bump();
    }

    /// Leaves cutout selection mode.
    pub fn cancel_selecting(&self) {
        let mut inner = self.inner.lock().unwrap();
        if inner.selecting_stream.take().is_some() {
            drop(inner);
            self.bump();
        }
    }

    /// Leaves cutout selection mode only if `stream` is currently selecting.
    pub fn cancel_selecting_for(&self, stream: u8) {
        let mut inner = self.inner.lock().unwrap();
        if inner.selecting_stream == Some(stream) {
            inner.selecting_stream = None;
            drop(inner);
            self.bump();
        }
    }

    /// Switches between room visibility and in-game visibility, matching [`crate::panel_layout::Layout`].
    /// Entering a game starts with zero shown cutouts and cancels any active selection overlay.
    pub fn set_in_game(&self, in_game: bool) {
        let mut inner = self.inner.lock().unwrap();
        if inner.in_game == in_game {
            return;
        }
        inner.in_game = in_game;
        inner.game_visible.clear();
        if in_game {
            inner.selecting_stream = None;
        }
        drop(inner);
        self.bump();
    }

    /// Clears active selection mode and any in-flight cutout requests when the host link ends.
    pub fn on_disconnect(&self) {
        let mut inner = self.inner.lock().unwrap();
        let had_selection = inner.selecting_stream.take().is_some();
        let pending_stream = inner.pending.values().next().map(|p| p.stream);
        let had_pending = !inner.pending.is_empty();
        inner.pending.clear();
        if had_pending {
            inner.set_notice(pending_stream, "Connection lost before cutout finished.".to_string());
        }
        if had_selection || had_pending {
            drop(inner);
            self.bump();
        }
    }

    /// Which display stream is currently in cutout selection mode, if any.
    pub fn selecting_stream(&self) -> Option<u8> {
        self.inner.lock().unwrap().selecting_stream
    }

    /// Leaves selection mode after starting a cropped display video recording on the Mac.
    pub fn finish_crop_record(&self, stream: u8) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.selecting_stream = None;
            inner.set_notice(Some(stream), "Recording crop...".to_string());
        }
        self.bump();
    }

    /// Registers a pending cutout request and returns the protocol message to send to the host.
    pub fn prepare_request(&self, stream: u8, selection: FinishedSelection, spawn_pose: Pose, spawn_width: f32) -> CutoutRequest {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut inner = self.inner.lock().unwrap();
            inner.selecting_stream = None;
            inner.pending.insert(id, PendingCutout { stream, pose: spawn_pose, width_m: spawn_width });
            inner.set_notice(Some(stream), "Cutting screenshot...".to_string());
        }
        self.bump();
        CutoutRequest { id, stream, polygon_uv: selection.polygon_uv }
    }

    /// Processes the host's cutout PNG response, decoding it into a floating VR piece.
    pub fn on_image(&self, image: CutoutImage) {
        let hint = self.inner.lock().unwrap().pending.remove(&image.id);
        let stream = hint.map(|h| h.stream);
        if let Some(err) = image.error {
            log::warn!("cutout {} failed: {err}", image.id);
            let mut inner = self.inner.lock().unwrap();
            inner.set_notice(stream, err);
            drop(inner);
            self.bump();
            return;
        }
        let decoded = decode_png_bitmap(&image.png);
        let (bitmap, size_px) = match decoded {
            Ok(ok) => ok,
            Err(e) => {
                log::warn!("cutout {} decode failed: {e}", image.id);
                let mut inner = self.inner.lock().unwrap();
                inner.set_notice(stream, e);
                drop(inner);
                self.bump();
                return;
            }
        };
        let aspect = (size_px[0].max(1) as f32) / (size_px[1].max(1) as f32);
        let (pose, width) = match hint {
            Some(h) => (h.pose, h.width_m),
            None => (Pose::at([0.0, 0.0, -0.35]), 0.5),
        };
        let saved_note = image
            .saved_path
            .as_deref()
            .and_then(|p| p.rsplit('/').next())
            .map(|name| format!("Saved {name} in Pictures/cranvr"));
        let piece = CutoutPiece {
            id: image.id,
            bitmap,
            size_px,
            aspect,
            pose,
            width,
            saved_path: image.saved_path,
            visible: true,
        };
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.pieces.len() >= MAX_CUTOUTS {
                let evicted = inner.pieces.remove(0);
                inner.game_visible.remove(&evicted.id);
            }
            let piece_id = piece.id;
            inner.pieces.push(piece);
            if inner.in_game {
                inner.game_visible.insert(piece_id);
            }
            inner.set_notice(stream, saved_note.unwrap_or_else(|| "Cutout placed in room.".to_string()));
        }
        log::info!("cutout {}: ready ({}x{} px)", image.id, size_px[0], size_px[1]);
        self.bump();
    }

    /// Saves the moved pose and resized width of piece `id` so Hide/Show and Recenter preserve it.
    pub fn update_placement(&self, id: u32, pose: Pose, width: f32) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(piece) = inner.pieces.iter_mut().find(|p| p.id == id) {
            piece.pose = pose;
            piece.width = width.clamp(CUTOUT_WIDTH_RANGE[0], CUTOUT_WIDTH_RANGE[1]);
        }
    }

    pub fn visible_ids(&self) -> Vec<u32> {
        let inner = self.inner.lock().unwrap();
        inner.pieces.iter().filter(|p| inner.is_piece_visible(p)).map(|p| p.id).collect()
    }

    pub fn piece(&self, id: u32) -> Option<CutoutPiece> {
        let inner = self.inner.lock().unwrap();
        inner.pieces.iter().find(|p| p.id == id).map(|p| {
            let mut out = p.clone();
            out.visible = inner.is_piece_visible(p);
            out
        })
    }

    pub fn summaries(&self) -> Vec<CutoutSummary> {
        let inner = self.inner.lock().unwrap();
        inner
            .pieces
            .iter()
            .map(|p| CutoutSummary {
                id: p.id,
                size_px: p.size_px,
                visible: inner.is_piece_visible(p),
                saved_name: p.saved_path.as_deref().and_then(|s| s.rsplit('/').next()).map(str::to_string),
            })
            .collect()
    }

    pub fn notice(&self) -> Option<String> {
        self.inner.lock().unwrap().notice.as_ref().map(|n| n.text.clone())
    }

    pub fn notice_for_stream(&self, stream: u8) -> Option<CutoutNotice> {
        self.inner.lock().unwrap().notice.as_ref().filter(|n| n.stream == Some(stream)).cloned()
    }

    pub fn toggle_visible(&self, id: u32) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.pieces.iter().any(|p| p.id == id) {
            return;
        }
        if inner.in_game {
            if !inner.game_visible.remove(&id) {
                inner.game_visible.insert(id);
            }
        } else if let Some(piece) = inner.pieces.iter_mut().find(|p| p.id == id) {
            piece.visible = !piece.visible;
        }
        drop(inner);
        self.bump();
    }

    pub fn remove(&self, id: u32) {
        let mut inner = self.inner.lock().unwrap();
        let before = inner.pieces.len();
        inner.pieces.retain(|p| p.id != id);
        inner.game_visible.remove(&id);
        if inner.pieces.len() != before {
            drop(inner);
            self.bump();
        }
    }

    pub fn clear_all(&self) {
        let mut inner = self.inner.lock().unwrap();
        let changed = !inner.pieces.is_empty() || inner.selecting_stream.is_some() || !inner.pending.is_empty();
        inner.pieces.clear();
        inner.game_visible.clear();
        inner.pending.clear();
        inner.selecting_stream = None;
        inner.notice = None;
        if changed {
            drop(inner);
            self.bump();
        }
    }
}

/// The singleton store for this headset session.
pub fn cutouts() -> &'static CutoutStore {
    static STORE: OnceLock<CutoutStore> = OnceLock::new();
    STORE.get_or_init(CutoutStore::new)
}

#[cfg(test)]
#[path = "tests/cutout.rs"]
mod tests;
