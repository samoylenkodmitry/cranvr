//! Magnifying loupe and zoom-in-place state and geometry for Mac display panels (issue #222).
//!
//! All math lives here as plain data without Cranpose UI state, so unit tests cover gaze priority,
//! crop clamping, headset-pixel-per-display-pixel sizing, 4 cm head-facing placement, velocity
//! hide / 150 ms settle show, zoom-in-place animation, and linear pointer remapping.

use crate::launch;
use cranpose_xr::{Pose, METERS_PER_DP};
use std::time::Duration;

/// Crop dimensions in display pixels (within the 640 x 360 to 800 x 450 specification).
/// 768 x 432 is exactly one-fifth of a 3840 x 2160 display in each axis.
pub const CROP_WIDTH_PX: f32 = 768.0;
pub const CROP_HEIGHT_PX: f32 = 432.0;

/// Target headset pixels per display pixel inside the loupe (specification: 1.15 to 1.35).
pub const TARGET_HPX_PER_DPX: f32 = 1.25;

/// Quest 3 physical display angular density at center in headset pixels per radian (~25.13 px/deg,
/// matching the measured 0.40 hpx/dpx for 3840 px on a 1.6 m panel at 1.5 m).
pub const HEADSET_PX_PER_RAD: f32 = 1440.0;

/// Minimum clearance in front of the display panel plane, in meters (4 cm).
pub const LOUPE_LIFT_M: f32 = 0.04;

/// Physical width bounds for the loupe quad, in meters.
const LOUPE_MIN_WIDTH_M: f32 = 0.18;
const LOUPE_MAX_WIDTH_M: f32 = 2.40;

/// Fast-move hide speed threshold in display pixels per second.
pub const HIDE_SPEED_PX_S: f32 = 1800.0;
/// Exponential smoothing time constant for gaze velocity, in seconds.
const SPEED_SMOOTH_S: f32 = 0.04;
/// Required steady duration before a hidden loupe reappears.
pub const REST_DURATION: Duration = Duration::from_millis(150);
/// Maximum gaze drift in display pixels allowed during a rest window.
pub const REST_RADIUS_PX: f32 = 25.0;

/// Maximum age of a Mac cursor move for Priority 2 gaze.
pub const MAC_CURSOR_MAX_AGE: Duration = Duration::from_secs(2);

/// Zoom-in-place fraction of the display width and height (half of the display).
pub const ZOOM_SPAN: f32 = 0.5;
/// Duration of the zoom-in-place animation.
pub const ZOOM_ANIMATION: Duration = Duration::from_millis(180);

/// Display magnification mode. Off by default with zero extra layers or frame work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoupeMode {
    #[default]
    Off,
    /// Second quad layer borrowing the display's swapchain (+1 OpenXR layer).
    Loupe,
    /// Panel's own `source_rect` animates to half of the display (+0 OpenXR layers).
    Zoom,
}

impl LoupeMode {
    pub fn toggle_loupe(self) -> Self {
        if self == Self::Loupe {
            Self::Off
        } else {
            Self::Loupe
        }
    }

    pub fn toggle_zoom(self) -> Self {
        if self == Self::Zoom {
            Self::Off
        } else {
            Self::Zoom
        }
    }
}

/// Starting magnification mode from the `loupe` launch extra (`on`/`loupe`, `zoom`, or `off`).
pub fn mode_on_launch() -> LoupeMode {
    match launch::args().string("loupe") {
        Some("on" | "loupe") => LoupeMode::Loupe,
        Some("zoom") => LoupeMode::Zoom,
        _ => LoupeMode::Off,
    }
}

/// Optional normalized `[u, v]` gaze override from the `loupe_gaze` launch extra (`U,V`), for
/// repeatable desk captures.
pub fn fixed_gaze_on_launch() -> Option<[f32; 2]> {
    let args = launch::args();
    let (u, v) = args.string("loupe_gaze")?.split_once(',')?;
    let (u, v) = (u.trim().parse::<f32>().ok()?, v.trim().parse::<f32>().ok()?);
    (u.is_finite() && v.is_finite()).then(|| [u.clamp(0.0, 1.0), v.clamp(0.0, 1.0)])
}

/// Tracks the room-space origin of the room panels' `FollowingSubspace(View, Snap, TranslationAndYaw)`,
/// matching Cranpose's own snap rule so head rays map accurately into subspace coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SubspaceOrigin {
    origin: Option<Pose>,
    heading: f32,
}

impl SubspaceOrigin {
    /// Updates the snapped origin from `device_pose` on the first tracked frame and after a
    /// recenter, returning the current origin in OpenXR LOCAL space.
    pub fn update(&mut self, device_pose: Option<Pose>, recentered: bool) -> Pose {
        if recentered || self.origin.is_none() {
            if let Some(head) = device_pose {
                let ahead = head.rotate([0.0, 0.0, -1.0]);
                if ahead[0].hypot(ahead[2]) >= 0.1 {
                    self.heading = (-ahead[0]).atan2(-ahead[2]);
                }
                let half = self.heading * 0.5;
                let base = Pose { position: head.position, orientation: [0.0, half.sin(), 0.0, half.cos()] };
                self.origin = Some(base.then(&Pose::at([0.0, 0.0, -1.0])));
            }
        }
        self.origin.unwrap_or(Pose::at([0.0, 0.0, -1.0]))
    }
}

/// Where the head's forward ray (`-Z`) meets a display panel in normalized `[u, v]` coordinates
/// (`(0, 0)` top-left, `(1, 1)` bottom-right), or `None` when the ray misses the panel or comes
/// from behind it.
pub fn head_ray_hit(subspace_origin: &Pose, panel_pose: &Pose, panel_size_m: [f32; 2], head_local: &Pose) -> Option<[f32; 2]> {
    if panel_size_m[0] <= 1e-4 || panel_size_m[1] <= 1e-4 {
        return None;
    }
    let panel_world = subspace_origin.then(panel_pose);
    let head_in_panel = panel_world.inverse().then(head_local);
    let o = head_in_panel.position;
    let d = head_in_panel.rotate([0.0, 0.0, -1.0]);
    if o[2] <= 0.05 || d[2] >= -1e-4 {
        return None;
    }
    let t = -o[2] / d[2];
    let hit_x = o[0] + t * d[0];
    let hit_y = o[1] + t * d[1];
    let u = hit_x / panel_size_m[0] + 0.5;
    let v = 0.5 - hit_y / panel_size_m[1];
    ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some([u, v])
}

/// Selects the active gaze point in priority order:
/// 1. controller or hand ray on the panel (or loupe);
/// 2. Mac pointer when it moved within the last 2 s;
/// 3. head ray on the panel.
pub fn gaze_point(ray_hit: Option<[f32; 2]>, recent_mac_cursor: Option<[f32; 2]>, head_hit: Option<[f32; 2]>) -> Option<[f32; 2]> {
    ray_hit.or(recent_mac_cursor).or(head_hit)
}

/// Computes the normalized `[u0, v0, u1, v1]` crop rectangle and actual crop dimensions in display
/// pixels for a loupe centered around `center`, clamped inside `[0.0, 1.0]`.
pub fn crop_rect(center: [f32; 2], display_px: [u32; 2]) -> ([f32; 4], [f32; 2]) {
    let dw = (display_px[0].max(1)) as f32;
    let dh = (display_px[1].max(1)) as f32;
    let span_u = (CROP_WIDTH_PX.min(dw) / dw).clamp(0.05, 1.0);
    let span_v = (CROP_HEIGHT_PX.min(dh) / dh).clamp(0.05, 1.0);
    let u0 = (center[0].clamp(0.0, 1.0) - span_u * 0.5).clamp(0.0, 1.0 - span_u);
    let v0 = (center[1].clamp(0.0, 1.0) - span_v * 0.5).clamp(0.0, 1.0 - span_v);
    ([u0, v0, u0 + span_u, v0 + span_v], [span_u * dw, span_v * dh])
}

/// Placement and crop of the loupe quad layer in the display panel's subspace.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoupeQuad {
    pub pose: Pose,
    pub size_dp: [f32; 2],
    pub source_rect: [f32; 4],
}

/// Places a head-facing loupe quad at least 4 cm in front of the display panel at `center_uv`,
/// sized to deliver `TARGET_HPX_PER_DPX` (1.25) headset pixels per display pixel at its distance
/// from the head.
pub fn loupe_placement(
    panel_pose: &Pose,
    panel_size_m: [f32; 2],
    center_uv: [f32; 2],
    source_rect: [f32; 4],
    crop_px: [f32; 2],
    head_in_subspace: &Pose,
) -> LoupeQuad {
    let local_x = (center_uv[0].clamp(0.0, 1.0) - 0.5) * panel_size_m[0];
    let local_y = (0.5 - center_uv[1].clamp(0.0, 1.0)) * panel_size_m[1];
    let p_panel = panel_pose.then(&Pose::at([local_x, local_y, 0.0])).position;
    let n_panel = normalize(panel_pose.rotate([0.0, 0.0, 1.0]), [0.0, 0.0, 1.0]);
    let up_panel = normalize(panel_pose.rotate([0.0, 1.0, 0.0]), [0.0, 1.0, 0.0]);

    let c0 = add(p_panel, scale(n_panel, LOUPE_LIFT_M));
    let (x_axis, y_axis, _) = face_point(c0, head_in_subspace.position, up_panel, n_panel);
    let aspect = crop_px[1] / crop_px[0].max(1.0);
    let size_for = |dist: f32| {
        let w = (dist * crop_px[0] * TARGET_HPX_PER_DPX / HEADSET_PX_PER_RAD).clamp(LOUPE_MIN_WIDTH_M, LOUPE_MAX_WIDTH_M);
        [w, w * aspect]
    };
    let [w0, h0] = size_for(dist(head_in_subspace.position, c0));
    // Extra lift along the panel normal keeps every corner of an angled head-facing loupe at least
    // 4 cm in front of the display plane. At head-on gaze, back_reach is 0 and lift is exact 4 cm.
    let back_reach = 0.5 * w0 * dot(x_axis, n_panel).abs() + 0.5 * h0 * dot(y_axis, n_panel).abs();
    let position = add(p_panel, scale(n_panel, LOUPE_LIFT_M + back_reach));
    let (_, _, orientation) = face_point(position, head_in_subspace.position, up_panel, n_panel);
    let [w, h] = size_for(dist(head_in_subspace.position, position));

    LoupeQuad {
        pose: Pose { position, orientation },
        size_dp: [w / METERS_PER_DP, h / METERS_PER_DP],
        source_rect,
    }
}

/// Tracks gaze velocity to hide the loupe on fast moves and show it again after 150 ms at rest.
#[derive(Clone, Copy, Debug, Default)]
pub struct LoupeTracker {
    shown: bool,
    ever_seen: bool,
    center: Option<[f32; 2]>,
    last_gaze: Option<[f32; 2]>,
    last_time: Option<Duration>,
    smoothed_speed: f32,
    rest_anchor: Option<[f32; 2]>,
    rest_since: Option<Duration>,
}

impl LoupeTracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Advances the tracker by one headset frame and returns the loupe's center `[u, v]` while
    /// visible, or `None` while hidden. When `hold_center` is true (a controller ray aims inside
    /// the loupe), gentle motion keeps `center` steady for steadier clicking while fast motion
    /// still hides the loupe.
    pub fn update(&mut self, now: Duration, gaze: Option<[f32; 2]>, display_px: [u32; 2], hold_center: bool) -> Option<[f32; 2]> {
        let Some(gaze) = gaze else {
            self.shown = false;
            self.last_gaze = None;
            self.last_time = None;
            self.smoothed_speed = 0.0;
            self.rest_anchor = None;
            self.rest_since = None;
            return None;
        };
        let dw = display_px[0].max(1) as f32;
        let dh = display_px[1].max(1) as f32;
        if let (Some(prev), Some(prev_t)) = (self.last_gaze, self.last_time) {
            let dt = now.saturating_sub(prev_t).as_secs_f32();
            if dt > 1e-4 && dt <= 0.25 {
                let speed = ((gaze[0] - prev[0]) * dw).hypot((gaze[1] - prev[1]) * dh) / dt;
                let alpha = 1.0 - (-dt / SPEED_SMOOTH_S).exp();
                self.smoothed_speed += (speed - self.smoothed_speed) * alpha;
            } else if dt > 0.25 {
                self.smoothed_speed = 0.0;
            }
        }
        self.last_gaze = Some(gaze);
        self.last_time = Some(now);

        if self.shown {
            if self.smoothed_speed > HIDE_SPEED_PX_S {
                self.shown = false;
                self.rest_anchor = None;
                self.rest_since = None;
                return None;
            }
            if !hold_center || self.center.is_none() {
                self.center = Some(gaze);
            }
            return self.center;
        }

        if !self.ever_seen {
            self.ever_seen = true;
            self.shown = true;
            self.center = Some(gaze);
            return self.center;
        }

        if self.smoothed_speed > HIDE_SPEED_PX_S * 0.5 {
            self.rest_anchor = None;
            self.rest_since = None;
            return None;
        }
        match (self.rest_anchor, self.rest_since) {
            (Some(anchor), Some(since)) if ((gaze[0] - anchor[0]) * dw).hypot((gaze[1] - anchor[1]) * dh) <= REST_RADIUS_PX => {
                if now.saturating_sub(since) >= REST_DURATION {
                    self.shown = true;
                    self.center = Some(gaze);
                    self.rest_anchor = None;
                    self.rest_since = None;
                    return self.center;
                }
            }
            _ => {
                self.rest_anchor = Some(gaze);
                self.rest_since = Some(now);
            }
        }
        None
    }
}

/// Animates the display panel's own `source_rect` smoothly between the whole display and a
/// `0.5 x 0.5` half-display crop around the gaze point, with zero extra layers.
#[derive(Clone, Copy, Debug)]
pub struct ZoomTracker {
    progress: f32,
    active: bool,
    center: [f32; 2],
    last_time: Option<Duration>,
}

impl Default for ZoomTracker {
    fn default() -> Self {
        Self { progress: 0.0, active: false, center: [0.5, 0.5], last_time: None }
    }
}

impl ZoomTracker {
    /// Whether the panel is at full unzoomed rest (no animation running).
    pub fn is_idle(&self) -> bool {
        !self.active && self.progress <= 0.0
    }

    /// Advances the zoom animation and returns `Some([u0, v0, u1, v1])` while zoomed or animating,
    /// or `None` when completely unzoomed.
    pub fn update(&mut self, now: Duration, wanted: bool, gaze: Option<[f32; 2]>, hold_center: bool) -> Option<[f32; 4]> {
        if wanted && !self.active {
            self.center = gaze.unwrap_or([0.5, 0.5]);
        } else if wanted && !hold_center {
            if let Some(g) = gaze {
                self.center = g;
            }
        }
        self.active = wanted;
        let dt = self.last_time.map_or(0.0, |prev| now.saturating_sub(prev).as_secs_f32().min(0.1));
        self.last_time = Some(now);
        let step = dt / ZOOM_ANIMATION.as_secs_f32();
        if wanted {
            self.progress = (self.progress + step).min(1.0);
        } else {
            self.progress = (self.progress - step).max(0.0);
        }
        if self.progress <= 0.0 {
            if !wanted {
                self.last_time = None;
            }
            return None;
        }
        let eased = 1.0 - (1.0 - self.progress).powi(3);
        let target = zoom_rect(self.center);
        Some([
            target[0] * eased,
            target[1] * eased,
            1.0 + (target[2] - 1.0) * eased,
            1.0 + (target[3] - 1.0) * eased,
        ])
    }
}

/// Target `0.5 x 0.5` crop rectangle centered on `center`, clamped inside `[0.0, 1.0]`.
pub fn zoom_rect(center: [f32; 2]) -> [f32; 4] {
    let half = ZOOM_SPAN * 0.5;
    let u0 = (center[0].clamp(0.0, 1.0) - half).clamp(0.0, 1.0 - ZOOM_SPAN);
    let v0 = (center[1].clamp(0.0, 1.0) - half).clamp(0.0, 1.0 - ZOOM_SPAN);
    [u0, v0, u0 + ZOOM_SPAN, v0 + ZOOM_SPAN]
}

/// Maps a pointer position in dp on a surface of `size_dp` linearly into normalized Mac display
/// coordinates `[u, v]`, respecting an active `source_rect` crop.
pub fn map_pointer(pos_dp: [f32; 2], size_dp: [f32; 2], source_rect: Option<[f32; 4]>) -> [f32; 2] {
    let u = (pos_dp[0] / size_dp[0].max(1e-3)).clamp(0.0, 1.0);
    let v = (pos_dp[1] / size_dp[1].max(1e-3)).clamp(0.0, 1.0);
    match source_rect {
        Some([u0, v0, u1, v1]) => [(u0 + u * (u1 - u0)).clamp(0.0, 1.0), (v0 + v * (v1 - v0)).clamp(0.0, 1.0)],
        None => [u, v],
    }
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(v: [f32; 3], s: f32) -> [f32; 3] {
    [v[0] * s, v[1] * s, v[2] * s]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = sub(a, b);
    dot(d, d).sqrt().max(0.05)
}

fn normalize(v: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    let len = dot(v, v).sqrt();
    if len > 1e-5 { scale(v, 1.0 / len) } else { fallback }
}

/// Computes orthonormal basis `(x_axis, y_axis)` and unit quaternion `(x, y, z, w)` whose `+Z`
/// faces `target` from `origin` with `+Y` aligned with `up_hint`.
fn face_point(origin: [f32; 3], target: [f32; 3], up_hint: [f32; 3], fallback_z: [f32; 3]) -> ([f32; 3], [f32; 3], [f32; 4]) {
    let z = normalize(sub(target, origin), fallback_z);
    let mut x = cross(up_hint, z);
    if dot(x, x) < 1e-6 {
        x = cross([1.0, 0.0, 0.0], z);
    }
    let x = normalize(x, [1.0, 0.0, 0.0]);
    let y = normalize(cross(z, x), [0.0, 1.0, 0.0]);
    (x, y, quat_from_axes(x, y, z))
}

fn quat_from_axes(x: [f32; 3], y: [f32; 3], z: [f32; 3]) -> [f32; 4] {
    let m = [[x[0], y[0], z[0]], [x[1], y[1], z[1]], [x[2], y[2], z[2]]];
    let trace = m[0][0] + m[1][1] + m[2][2];
    if trace > 0.0 {
        let s = 2.0 * (trace + 1.0).sqrt();
        [(m[2][1] - m[1][2]) / s, (m[0][2] - m[2][0]) / s, (m[1][0] - m[0][1]) / s, 0.25 * s]
    } else if m[0][0] > m[1][1] && m[0][0] > m[2][2] {
        let s = 2.0 * (1.0 + m[0][0] - m[1][1] - m[2][2]).sqrt();
        [0.25 * s, (m[0][1] + m[1][0]) / s, (m[0][2] + m[2][0]) / s, (m[2][1] - m[1][2]) / s]
    } else if m[1][1] > m[2][2] {
        let s = 2.0 * (1.0 + m[1][1] - m[0][0] - m[2][2]).sqrt();
        [(m[0][1] + m[1][0]) / s, 0.25 * s, (m[1][2] + m[2][1]) / s, (m[0][2] - m[2][0]) / s]
    } else {
        let s = 2.0 * (1.0 + m[2][2] - m[0][0] - m[1][1]).sqrt();
        [(m[0][2] + m[2][0]) / s, (m[1][2] + m[2][1]) / s, 0.25 * s, (m[1][0] - m[0][1]) / s]
    }
}

#[cfg(test)]
#[path = "tests/loupe.rs"]
mod tests;
