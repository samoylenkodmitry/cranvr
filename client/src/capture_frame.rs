//! Head-locked viewfinder framing overlay shown while hovering the screenshot or record gem.
//!
//! Renders a static transparent [`ImageBitmap`] border with corner brackets via [`SpatialImage`]
//! inside a view-locked [`FollowingSubspace`] (`XR_REFERENCE_SPACE_TYPE_VIEW`). Costs zero OpenXR
//! layers, zero GPU work, and zero allocations when hidden, and immediately unmounts before any
//! screenshot or video capture triggers so the border never appears in captured media.

use crate::{console::Theme, hub::hub, panel_layout::layer_rank, record_gem, tracking::placeholder_views};
use cranpose::prelude::{Color, ImageBitmap};
use cranpose::composable;
use cranpose_xr::{
    FollowMode, FollowTarget, FollowingSubspace, Sharpening, SpatialImage, SubspaceModifier,
    SuperSamplingPattern, TrackedDimensions, METERS_PER_DP,
};
use cranvr_proto::wire::Fov;
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

/// Distance of the head-locked viewfinder plane from the eyes, in meters.
/// Placed strictly behind hand gems (~0.4 m) and console panels (~0.6-1.0 m) so the viewfinder
/// never intercepts controller rays aimed at the left hand.
pub const VIEWFINDER_DISTANCE_M: f32 = 1.40;
/// `FollowTarget::View` places its subspace origin 1.0 m ahead of the head.
const VIEW_ORIGIN_DISTANCE_M: f32 = 1.0;
/// 16:9 aspect ratio used by Quest MetaCam photos/videos and Android screen share.
pub const WIDESCREEN_ASPECT: f32 = 16.0 / 9.0;
/// Fallback full-eye aspect ratio (Quest 3 recommended 1680x1760) when stream size is unavailable.
const DEFAULT_EYE_ASPECT: f32 = 1680.0 / 1760.0;

const RED_ACCENT: Color = Color(1.0, 0.25, 0.21, 1.0);

/// Which capture action the viewfinder is previewing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CaptureTarget {
    Screenshot,
    Record,
}

/// Active capture aspect ratio derived from the host's capture source and game state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CaptureFraming {
    /// Centered 16:9 crop captured by Quest MetaCam, Android screen share, or Mac desktop.
    Widescreen16x9,
    /// Full uncropped rendered game eye captured directly on the host (`CaptureSource::Mac`).
    FullEye { aspect: f32 },
}

impl CaptureFraming {
    /// Determines capture framing from the menu's `capture_source` choice, active game flag, and
    /// negotiated stream eye dimensions.
    pub fn from_host(capture_source: Option<&str>, game_running: bool, stream_eye: Option<[u32; 2]>) -> Self {
        if capture_source == Some("mac") && game_running {
            let aspect = stream_eye
                .filter(|&[w, h]| w > 0 && h > 0)
                .map_or(DEFAULT_EYE_ASPECT, |[w, h]| (w as f32 / h as f32).clamp(0.6, 2.2));
            Self::FullEye { aspect }
        } else {
            Self::Widescreen16x9
        }
    }

    /// Short aspect suffix shown in the gem's hover pill.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Widescreen16x9 => "16:9",
            Self::FullEye { .. } => "full eye",
        }
    }

    fn aspect(self) -> f32 {
        match self {
            Self::Widescreen16x9 => WIDESCREEN_ASPECT,
            Self::FullEye { aspect } => aspect.clamp(0.6, 2.2),
        }
    }

    fn is_full_eye(self) -> bool {
        matches!(self, Self::FullEye { .. })
    }
}

/// Physical size and offset of the viewfinder panel in `FollowTarget::View` coordinates (dp).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewfinderLayout {
    pub width_dp: f32,
    pub height_dp: f32,
    pub offset_z_dp: f32,
}

/// Computes the viewfinder size in dp from the left eye's OpenXR FOV and the active capture aspect.
/// Keeps all four corners comfortably inside binocular overlap so both eyes see the full frame.
pub fn viewfinder_layout(left_fov: Fov, framing: CaptureFraming) -> ViewfinderLayout {
    let half_tan_x = left_fov.left.tan().abs().min(left_fov.right.tan().abs()).clamp(0.45, 1.05) * 0.96;
    let max_tan_y = left_fov.up.tan().abs().min(left_fov.down.tan().abs()).clamp(0.40, 1.05) * 0.92;
    let aspect = framing.aspect();
    let mut w_tan = half_tan_x;
    let mut h_tan = w_tan / aspect;
    if h_tan > max_tan_y {
        h_tan = max_tan_y;
        w_tan = h_tan * aspect;
    }
    let dist_dp = VIEWFINDER_DISTANCE_M / METERS_PER_DP;
    let offset_z_dp = (VIEW_ORIGIN_DISTANCE_M - VIEWFINDER_DISTANCE_M) / METERS_PER_DP;
    ViewfinderLayout {
        width_dp: (2.0 * w_tan * dist_dp).round(),
        height_dp: (2.0 * h_tan * dist_dp).round(),
        offset_z_dp,
    }
}

/// Decides whether the head-locked viewfinder should mount right now.
/// Guarantees the overlay stays unmounted while capturing, recording, blocked, or cooling down
/// after a press so the rectangle never appears in captured screenshots or video.
pub fn should_show_viewfinder(
    hovered: Option<CaptureTarget>,
    suppressed: bool,
    capturing: bool,
    running: bool,
    shot_blocked: bool,
    rec_blocked: bool,
) -> Option<CaptureTarget> {
    if suppressed || capturing || running {
        return None;
    }
    match hovered? {
        CaptureTarget::Screenshot if !shot_blocked => Some(CaptureTarget::Screenshot),
        CaptureTarget::Record if !rec_blocked => Some(CaptureTarget::Record),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BitmapKey {
    target: CaptureTarget,
    theme: Theme,
    full_eye: bool,
}

fn accent_rgba(target: CaptureTarget, theme: Theme) -> [u8; 4] {
    let Color(r, g, b, _) = match target {
        CaptureTarget::Screenshot => record_gem::screenshot_idle_color(theme),
        CaptureTarget::Record => RED_ACCENT,
    };
    [
        (r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (b.clamp(0.0, 1.0) * 255.0).round() as u8,
        245,
    ]
}

/// Rasterizes a transparent viewfinder border with high-contrast corner brackets and midpoint
/// horizon ticks into an RGBA8 buffer (`width * height * 4` bytes).
pub fn render_viewfinder_rgba(width: u32, height: u32, accent: [u8; 4]) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut pixels = vec![0u8; w * h * 4];
    let shadow = [0u8, 0, 0, 190];
    let hairline = [accent[0], accent[1], accent[2], 150];
    let margin = 4usize;
    let short_side = w.min(h);
    let arm = (short_side / 8).clamp(24, 64);
    let thick = 5usize;
    let tick = (short_side / 22).clamp(10, 22);

    let mut fill = |x0: usize, y0: usize, x1: usize, y1: usize, color: [u8; 4]| {
        let x1 = x1.min(w);
        let y1 = y1.min(h);
        for y in y0..y1 {
            let row = y * w;
            for x in x0..x1 {
                let off = (row + x) * 4;
                pixels[off..off + 4].copy_from_slice(&color);
            }
        }
    };

    let (left, right, top, bottom) = (margin, w.saturating_sub(margin), margin, h.saturating_sub(margin));
    if right <= left + 8 || bottom <= top + 8 {
        return pixels;
    }

    // Subtle full perimeter hairline with 1 px dark shadow so the exact boundary stays visible
    // over both dark scenes and bright passthrough.
    fill(left.saturating_sub(1), top.saturating_sub(1), right + 1, top + 3, shadow);
    fill(left.saturating_sub(1), bottom.saturating_sub(3), right + 1, bottom + 1, shadow);
    fill(left.saturating_sub(1), top.saturating_sub(1), left + 3, bottom + 1, shadow);
    fill(right.saturating_sub(3), top.saturating_sub(1), right + 1, bottom + 1, shadow);

    fill(left, top, right, top + 2, hairline);
    fill(left, bottom.saturating_sub(2), right, bottom, hairline);
    fill(left, top, left + 2, bottom, hairline);
    fill(right.saturating_sub(2), top, right, bottom, hairline);

    // Bold camera corner brackets with dark outline.
    let pad = 2usize;
    let corners = [
        // Top-left
        (left, top, left + arm, top + thick),
        (left, top, left + thick, top + arm),
        // Top-right
        (right.saturating_sub(arm), top, right, top + thick),
        (right.saturating_sub(thick), top, right, top + arm),
        // Bottom-left
        (left, bottom.saturating_sub(thick), left + arm, bottom),
        (left, bottom.saturating_sub(arm), left + thick, bottom),
        // Bottom-right
        (right.saturating_sub(arm), bottom.saturating_sub(thick), right, bottom),
        (right.saturating_sub(thick), bottom.saturating_sub(arm), right, bottom),
    ];
    for &(x0, y0, x1, y1) in &corners {
        fill(x0.saturating_sub(pad), y0.saturating_sub(pad), x1 + pad, y1 + pad, shadow);
    }
    for &(x0, y0, x1, y1) in &corners {
        fill(x0, y0, x1, y1, accent);
    }

    // Center midpoint ticks on all four edges for quick horizon alignment.
    let cx = w / 2;
    let cy = h / 2;
    let ticks = [
        (cx.saturating_sub(tick / 2), top, cx + tick / 2, top + 4),
        (cx.saturating_sub(tick / 2), bottom.saturating_sub(4), cx + tick / 2, bottom),
        (left, cy.saturating_sub(tick / 2), left + 4, cy + tick / 2),
        (right.saturating_sub(4), cy.saturating_sub(tick / 2), right, cy + tick / 2),
    ];
    for &(x0, y0, x1, y1) in &ticks {
        fill(x0.saturating_sub(1), y0.saturating_sub(1), x1 + 1, y1 + 1, shadow);
        fill(x0, y0, x1, y1, accent);
    }

    pixels
}

fn cached_bitmap(key: BitmapKey) -> Option<ImageBitmap> {
    static CACHE: OnceLock<Mutex<HashMap<BitmapKey, ImageBitmap>>> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = guard.get(&key) {
        return Some(existing.clone());
    }
    let (w, h) = if key.full_eye { (512, 536) } else { (640, 360) };
    let rgba = render_viewfinder_rgba(w, h, accent_rgba(key.target, key.theme));
    let bitmap = ImageBitmap::from_rgba8(w, h, rgba).ok()?;
    guard.insert(key, bitmap.clone());
    Some(bitmap)
}

/// Renders the head-locked viewfinder framing rectangle while `target` is `Some`.
/// Composes nothing when `target` is `None`.
#[composable]
pub fn CaptureFrame(target: Option<CaptureTarget>, framing: CaptureFraming, theme: Theme) {
    let Some(target) = target else { return };
    let views = hub().feed.host_views().unwrap_or_else(placeholder_views);
    let layout = viewfinder_layout(views.fov[0], framing);
    let Some(bitmap) = cached_bitmap(BitmapKey {
        target,
        theme,
        full_eye: framing.is_full_eye(),
    }) else {
        return;
    };
    FollowingSubspace(FollowTarget::View(FollowMode::Tight(TrackedDimensions::All)), move || {
        let modifier = SubspaceModifier::new()
            .size(layout.width_dp, layout.height_dp)
            .offset(0.0, 0.0, layout.offset_z_dp)
            .layer_priority(layer_rank::HAND_MENU);
        SpatialImage(
            bitmap.clone(),
            modifier,
            SuperSamplingPattern::None,
            Sharpening::Normal,
            |_| {},
        );
    });
}

#[cfg(test)]
#[path = "tests/capture_frame.rs"]
mod tests;
