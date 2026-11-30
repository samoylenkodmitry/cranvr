//! The panels that show the Mac's displays: one in the room for each display that is shown, or one on
//! the left hand for the display that the user pinned there (see `hand_menu.rs`).
//!
//! A panel is a `SpatialExternalSurface` that the display's decoder writes into (see `displays.rs`).
//! Cranpose finds where a controller's ray meets the surface and reports it as pointer events in dp
//! from the surface's top left corner. The pointer events carry no scroll, so the thumbstick's lean
//! comes from the headset's frame while the ray is on the surface.
//!
//! Cranpose carries a panel in the room. Its move events give the pose that `place.rs` keeps for the
//! next start. The first display keeps the name `desktop` there, so the places that users saved
//! before several displays still hold. The user resizes a panel with the sphere at its bottom right
//! corner, or with the thumbstick during a carry. This file keeps the width.
//!
//! A panel composes nothing while the host sends no pictures of its display. The display that is not
//! shown has no panel, no surface and no decoder.

use crate::{
    controls::control_of,
    display_filter::{self, DisplayFilter},
    displays::{displays, PointerNow, PointerSurface},
    hand_menu::{self, HandFrame},
    hover,
    hub::hub,
    loupe::{self, LoupeMode, LoupeQuad, LoupeTracker, ZoomTracker, MAC_CURSOR_MAX_AGE},
    panel_layout::layer_rank,
    place,
    window_panel::DisplayPointerMenu,
};
use crate::launch;
use cranpose::{prelude::*, PointerEventKind};
use cranpose_xr::{
    Controller, Pose, ResizeLimits, ResizePolicy, SpatialExternalSurface, SpatialExternalSurfaceView, SpatialFrameEffect, SpatialMoveEvent, SpatialMoveEventType, SpatialPanel,
    SpatialResizeEventType, StereoMode, SubspaceModifier, SurfacePlacement, XrFrame, METERS_PER_DP,
};
use cranvr_common::controls::{mouse, Action as ControlAction, Hand as ControlHand};
use cranvr_proto::message::DESKTOP_STREAM;
use std::{
    cell::{Cell, Ref, RefCell, RefMut},
    rc::Rc,
    time::Duration,
};

/// How fast the thumbstick resizes a carried panel, as a share of the width a second at full lean
pub(crate) const RESIZE_SPEED: f32 = 0.7;
/// A thumbstick leaning less than this counts as at rest
const DEAD_ZONE: f32 = 0.12;
/// How often the panel looks at the display's state
const POLL: Duration = Duration::from_millis(100);
/// The cursor: a ring that is lifted this far off the surface, in meters, with this diameter in dp
const CURSOR_LIFT: f32 = 0.004;
const CURSOR_SIZE: f32 = 26.0;
/// The widths that the user may give a panel in the room, in meters
pub(crate) const WIDTH_RANGE: [f32; 2] = [0.4, 8.0];
/// Width steps offered in the display panel's menu, in meters: standard, medium wide and large wide
pub const SIZE_STEPS: [f32; 3] = [1.6, 2.4, 3.0];
/// Maximum horizontal wrap angle of a curved room display, in radians (~149 degrees)
const MAX_CURVE_ARC_RAD: f32 = 2.6;
/// Cylinder radius bounds for a curved room display, in meters
const CURVE_RADIUS_RANGE: [f32; 2] = [0.6, 6.0];
/// The width of the hand's display at the start, and the widths that the user may give it, in meters
const HAND_START_WIDTH: f32 = 0.42;
const HAND_WIDTH: [f32; 2] = [0.28, 0.70];

/// Per-display room shape (width in meters and cylinder curve on or off), saved per panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayShape {
    pub width: f32,
    pub curved: bool,
}

impl Default for DisplayShape {
    fn default() -> Self {
        Self { width: 1.6, curved: true }
    }
}

/// Returns the next width step in [`SIZE_STEPS`] above `width`, wrapping back to the first step.
pub fn next_size_step(width: f32) -> f32 {
    SIZE_STEPS.into_iter().find(|&step| step > width + 0.05).unwrap_or(SIZE_STEPS[0])
}

/// Launch override from `display_curve` (`on`/`off` or a cylinder radius in meters).
#[derive(Clone, Copy, Debug, PartialEq)]
enum CurveOverride {
    Flat,
    Auto,
    Radius(f32),
}

fn curve_override_from(raw: Option<&str>) -> Option<CurveOverride> {
    let text = raw?.trim();
    match text {
        "off" | "false" | "flat" | "0" => Some(CurveOverride::Flat),
        "on" | "true" | "curve" | "curved" => Some(CurveOverride::Auto),
        other => other
            .parse::<f32>()
            .ok()
            .filter(|r| r.is_finite() && *r > 0.0)
            .map(|r| CurveOverride::Radius(r.clamp(CURVE_RADIUS_RANGE[0], CURVE_RADIUS_RANGE[1]))),
    }
}

fn curve_override() -> Option<CurveOverride> {
    curve_override_from(launch::args().string("display_curve"))
}

/// Decides whether a display starts curved: launch override first, then its saved curve choice,
/// then flat when an existing saved layout/place/width exists, else curved for a new layout.
fn start_curved_from(
    launch: Option<CurveOverride>,
    saved_curved: Option<bool>,
    default_places: bool,
    has_saved_panel: bool,
    had_saved_room: bool,
) -> bool {
    if let Some(over) = launch {
        return over != CurveOverride::Flat;
    }
    if let Some(curved) = saved_curved {
        return curved;
    }
    if default_places {
        return true;
    }
    !(has_saved_panel || had_saved_room)
}

/// Whether the display `name` starts curved for this launch.
pub fn start_curved(name: &str, had_saved_room: bool) -> bool {
    let has_saved_panel = place::saved_pose(name).is_some() || place::saved_width(name).is_some();
    start_curved_from(curve_override(), place::saved_curved(name), place::default_places(), has_saved_panel, had_saved_room)
}

/// Cylinder radius in meters for a curved room display at `pose` (relative to the subspace origin
/// 1 m ahead of the head) with `width` meters, matching horizontal distance from the viewer.
pub fn curve_radius_m(pose: &Pose, width: f32) -> f32 {
    let distance = pose.position[0].hypot(1.0 - pose.position[2]);
    let min_radius = CURVE_RADIUS_RANGE[0].max(width / MAX_CURVE_ARC_RAD);
    distance.clamp(min_radius, CURVE_RADIUS_RANGE[1])
}

/// Effective cylinder radius in meters for a room display, or `None` when flat.
pub fn radius_for(pose: &Pose, width: f32, curved: bool) -> Option<f32> {
    if !curved {
        return None;
    }
    match curve_override() {
        Some(CurveOverride::Radius(radius)) => Some(radius),
        _ => Some(curve_radius_m(pose, width)),
    }
}

/// Initial width and curve choice for every display slot.
pub fn initial_shapes(had_saved_room: bool) -> [DisplayShape; crate::displays::SLOTS] {
    std::array::from_fn(|index| {
        let stream = DESKTOP_STREAM + index as u8;
        let name = panel_name(stream);
        let curved = start_curved(name, had_saved_room);
        let (_, start_width) = start_of(stream, curved);
        let width = place::saved_width(name).map_or(start_width, |width| width.clamp(WIDTH_RANGE[0], WIDTH_RANGE[1]));
        DisplayShape { width, curved }
    })
}

/// The width in meters of the hand's display: the one that the user gave it last, or the width that
/// it starts with.
pub fn hand_display_width() -> f32 {
    place::saved_width(hand_menu::frame().display).map_or(HAND_START_WIDTH, |width| width.clamp(HAND_WIDTH[0], HAND_WIDTH[1]))
}

/// The name under which `place.rs` keeps the pose, width and curve of a display's panel
pub fn panel_name(stream: u8) -> &'static str {
    match stream - DESKTOP_STREAM {
        0 => "desktop",
        1 => "display2",
        2 => "display3",
        _ => "display4",
    }
}

/// Rotates `base` rigidly around the head at `[0, 0, 1.0]` in subspace coordinates so the point
/// `(look_u, 0.5)` on the flat or curved panel stands straight ahead of the head.
fn look_at_u_pose(base: Pose, width: f32, curve_radius: Option<f32>, look_u: f32) -> Pose {
    let u = look_u.clamp(0.0, 1.0);
    if (u - 0.5).abs() < 1e-4 {
        return base;
    }
    let pt = loupe::surface_point_pose(&base, [width, width * 9.0 / 16.0], [u, 0.5], curve_radius, 0.0).position;
    let dz = 1.0 - pt[2];
    if dz <= 1e-4 {
        return base;
    }
    let theta = pt[0].atan2(dz);
    let half = theta * 0.5;
    let around_head = Pose::at([0.0, 0.0, 1.0]);
    let turn = Pose { position: [0.0; 3], orientation: [0.0, half.sin(), 0.0, half.cos()] };
    around_head.then(&turn).then(&around_head.inverse()).then(&base)
}

/// Where a display's panel starts when the user never carried it, relative to the origin of the
/// subspace, which lies 1 m ahead of the head, and how wide it is in meters. The first display stands
/// 1.5 m ahead of the head and a little below eye level, 1.6 m wide, which fills 56 degrees. The
/// others stand around it, 1.2 m wide, turned toward the user.
fn start_of(stream: u8, curved: bool) -> (Pose, f32) {
    let pose = |x: f32, y: f32, z: f32, pitch: f32, yaw: f32| SubspaceModifier::new().offset(x, y, z).rotate(pitch, yaw, 0.0).pose();
    if let (0, Some((width, distance))) = (stream - DESKTOP_STREAM, test_place()) {
        let base = Pose::at([0.0, 0.0, 1.0 - distance]);
        let placed = match test_look_u() {
            Some(u) => look_at_u_pose(base, width, radius_for(&base, width, curved), u),
            None => base,
        };
        return (placed, width);
    }
    match stream - DESKTOP_STREAM {
        0 => (Pose::at([0.0, -0.1, -0.5]), 1.6),
        1 => (pose(1300.0, 450.0, 100.0, 0.0, -40.0), 1.2),
        2 => (pose(-1300.0, 450.0, 100.0, 0.0, 40.0), 1.2),
        _ => (pose(0.0, 750.0, 0.0, -30.0, 0.0), 1.2),
    }
}

/// The width and the distance from the head in meters of the first display's panel, from the launch
/// extra `display_place` (`WIDTH,DISTANCE`), for a test that measures the panel's picture at a known
/// size: the panel stands that far straight ahead at eye level. With `default_places` no saved place
/// moves it.
fn test_place() -> Option<(f32, f32)> {
    let args = launch::args();
    let (width, distance) = args.string("display_place")?.split_once(',')?;
    let (width, distance) = (width.trim().parse::<f32>().ok()?, distance.trim().parse::<f32>().ok()?);
    ((WIDTH_RANGE[0]..=WIDTH_RANGE[1]).contains(&width) && (0.2..=10.0).contains(&distance)).then_some((width, distance))
}

/// Optional normalized horizontal coordinate `u` in `[0, 1]` from launch extra `display_look_u`
/// that orbits the test display around the head so a side of the panel stands straight ahead.
fn test_look_u() -> Option<f32> {
    let u = launch::args().string("display_look_u")?.trim().parse::<f32>().ok()?;
    (u.is_finite() && (0.0..=1.0).contains(&u)).then_some(u)
}

/// The starting pose of display `stream` in the room (saved place or default), used to place
/// newly lifted windows in front of their parent display even while the display itself is hidden.
pub(crate) fn display_pose_for(stream: u8) -> Pose {
    let name = panel_name(stream);
    let (start, _) = start_of(stream, start_curved(name, false));
    place::start_pose(name, start)
}

/// Where the first display's panel stands, how wide it is, and its cylinder radius before the user
/// carries it, for the scripted controllers of a test build (`scripted.rs`).
#[cfg(all(feature = "scripted-hand", target_os = "android"))]
pub(crate) fn start_panel() -> (Pose, f32, Option<f32>) {
    let name = panel_name(DESKTOP_STREAM);
    let curved = start_curved(name, false);
    let (start, start_width) = start_of(DESKTOP_STREAM, curved);
    let pose = place::start_pose(name, start);
    let width = place::saved_width(name).map_or(start_width, |width| width.clamp(WIDTH_RANGE[0], WIDTH_RANGE[1]));
    (pose, width, radius_for(&pose, width, curved))
}

/// A test with no controller in the room: `--es desktop_pointer_test circle` sends the pointer of a
/// controller that circles over the picture of each shown display, pulls its trigger for 0.3 s every 3 s
/// and leans its thumbstick forward for 2 s every 6 s. The packets go to the host as the surface's events
/// do. Cranpose's ray is not part of the test.
fn pointer_test() -> bool {
    launch::args().string("desktop_pointer_test") == Some("circle")
}

/// The pointer of the pointer test at the headset time `time`: a point that circles the middle of
/// the picture once in 4 seconds.
fn synthetic_pointer(time: Duration) -> PointerNow {
    let t = time.as_secs_f32();
    let angle = t * std::f32::consts::TAU / 4.0;
    PointerNow {
        hit: Some([0.5 + 0.3 * angle.cos(), 0.5 + 0.3 * angle.sin()]),
        // The left button every 3 s, the right one in the second 1.0 to 1.3 of each 3 s and the
        // middle one in the second 2.0 to 2.3
        buttons: [(0.0, mouse::LEFT), (1.0, mouse::RIGHT), (2.0, mouse::MIDDLE)]
            .into_iter()
            .filter(|(from, _)| (t % 3.0 - from).abs() < 0.3 && t % 3.0 >= *from)
            .fold(0, |bits, (_, bit)| bits | bit),
        scroll: if t % 6.0 > 4.0 { [0.6, 0.6] } else { [0.0, 0.0] },
    }
}

/// How far the thumbstick that leans furthest along `axis` (0 across, 1 forward) leans, from -1 to
/// 1, with the dead zone left out. A pointer event of the surface does not say which controller
/// points, so the stronger of the two sticks counts.
pub(crate) fn stick_lean(frame: &XrFrame, axis: usize) -> f32 {
    [&frame.left_controller, &frame.right_controller]
        .map(|controller| [controller.thumbstick.x, controller.thumbstick.y][axis])
        .into_iter()
        .filter(|lean| lean.abs() >= DEAD_ZONE)
        .max_by(|a, b| a.abs().total_cmp(&b.abs()))
        .unwrap_or(0.0)
}

/// How far a controller's thumbstick leans across and forward, each from -1 to 1, with the dead zone
/// left out.
pub(crate) fn lean_of(controller: &Controller) -> [f32; 2] {
    [controller.thumbstick.x, controller.thumbstick.y].map(|lean| if lean.abs() >= DEAD_ZONE { lean } else { 0.0 })
}

/// The surface's width and height in dp (a millimeter each) for a panel `width` meters wide that
/// shows a picture of `aspect` (width over height).
pub(crate) fn surface_size(width: f32, aspect: f32) -> [f32; 2] {
    let width = width / METERS_PER_DP;
    [width, width / aspect.max(0.1)]
}

/// The view of a display's stream, kept fresh in a state so the composition follows it.
#[composable]
fn watch(stream: u8) -> MutableState<crate::displays::View> {
    let view = rememberMutableStateOf(|| displays().view(stream));
    LaunchedEffect(stream, async move |_| loop {
        let now = displays().view(stream);
        if view.get_non_reactive() != now {
            view.set(now);
        }
        delay(POLL).await;
    });
    view
}

/// Frame-updated state shared between a `SpatialFrameEffect` and a composable without triggering
/// recomposition. Compared by pointer identity across compositions.
struct Shared<T>(Rc<RefCell<T>>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<T> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl<T: Default> Default for Shared<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> Shared<T> {
    fn new(value: T) -> Self {
        Self(Rc::new(RefCell::new(value)))
    }

    fn borrow(&self) -> Ref<'_, T> {
        self.0.borrow()
    }

    fn borrow_mut(&self) -> RefMut<'_, T> {
        self.0.borrow_mut()
    }

    fn set(&self, value: T) {
        *self.0.borrow_mut() = value;
    }
}

impl<T: Copy> Shared<T> {
    fn get(&self) -> T {
        *self.0.borrow()
    }
}

/// Per-hand ray hits on a display panel and its loupe, in normalized display `[u, v]`.
#[derive(Default)]
struct RayHits {
    panel: [Option<[f32; 2]>; 2],
    loupe: [Option<[f32; 2]>; 2],
}

type RayHitsHandle = Shared<RayHits>;

/// Frame-updated state and hooks shared between `RoomDisplay` and its `Surface` composable.
#[derive(Clone, PartialEq)]
struct SurfaceHooks {
    crop: Shared<Option<[f32; 4]>>,
    placement: Shared<Option<SurfacePlacement>>,
    surface_gen: MutableState<u64>,
    ray_hits: RayHitsHandle,
    pointer_menu: MutableState<Option<[f32; 2]>>,
}

/// Non-reactive loupe quad and placement handles updated in the frame loop with zero recomposition.
#[derive(Clone, Default, PartialEq)]
struct LoupeLive {
    quad: Shared<Option<LoupeQuad>>,
    placement: Shared<Option<SurfacePlacement>>,
}

impl RayHits {
    fn set(&mut self, surface: PointerSurface, hand_id: u64, kind: PointerEventKind, at: [f32; 2]) {
        let index = usize::from(hand_id != 1);
        let slot = match surface {
            PointerSurface::Panel => &mut self.panel[index],
            PointerSurface::Loupe => &mut self.loupe[index],
            PointerSurface::Window(_) => return,
        };
        if kind == PointerEventKind::Exit {
            *slot = None;
        } else {
            *slot = Some(at);
        }
    }

    fn clear_surface(&mut self, surface: PointerSurface) {
        match surface {
            PointerSurface::Panel => self.panel = [None; 2],
            PointerSurface::Loupe => self.loupe = [None; 2],
            PointerSurface::Window(_) => {}
        }
    }

    fn clear_all(&mut self) {
        self.panel = [None; 2];
        self.loupe = [None; 2];
    }

    /// Priority 1 gaze: prefer a controller/hand ray on the display panel itself, else on its loupe.
    fn gaze(&self) -> Option<[f32; 2]> {
        self.panel[1].or(self.panel[0]).or(self.loupe[1]).or(self.loupe[0])
    }

    /// True while a controller/hand ray aims inside the loupe and no controller aims at the panel.
    fn aiming_in_loupe(&self) -> bool {
        self.panel.iter().all(Option::is_none) && self.loupe.iter().any(Option::is_some)
    }

    fn any(&self) -> bool {
        self.panel.iter().any(Option::is_some) || self.loupe.iter().any(Option::is_some)
    }
}

/// A display's panel in the room, its optional magnifying loupe or in-place zoom, and the Mac's
/// cursor over it. It composes nothing while the host has no video of the display for this client.
#[composable]
pub fn RoomDisplay(stream: u8, loupe_mode: MutableState<LoupeMode>, shapes: MutableState<[DisplayShape; crate::displays::SLOTS]>) {
    let view = watch(stream);
    let name = panel_name(stream);
    let slot_index = usize::from(stream - DESKTOP_STREAM);
    let start_curved = shapes.get_non_reactive()[slot_index].curved;
    let (start, _) = start_of(stream, start_curved);
    // Where the user left the panel, as `place.rs` kept it
    let pose = rememberMutableStateOf(move || place::start_pose(name, start));
    // Whether the user carries the panel now
    let carrying = rememberMutableStateOf(|| false);
    let cursor = rememberMutableStateOf(|| None::<[f32; 2]>);
    // Only read by `CursorRing` when a separate software cursor panel is shown.
    let cursor_crop = rememberMutableStateOf(|| None::<[f32; 4]>);
    // Only flips when the loupe appears or disappears; per-frame pose/size/crop updates go
    // directly through `SurfacePlacement` without recomposing.
    let loupe_shown = rememberMutableStateOf(|| false);
    let panel_crop = remember(Shared::<Option<[f32; 4]>>::default).with(Clone::clone);
    let panel_placement = remember(Shared::<Option<SurfacePlacement>>::default).with(Clone::clone);
    let loupe_live = remember(LoupeLive::default).with(Clone::clone);
    // Bumped when `Surface` creates or destroys its owning `ExternalSurface` so `LoupeLayer`
    // recomposes immediately even when `loupe_shown` is already true.
    let surface_gen = rememberMutableStateOf(|| 0u64);
    let pointer_menu = rememberMutableStateOf(|| None::<[f32; 2]>);
    let cutout_active = rememberMutableStateOf(move || crate::cutout::cutouts().selecting_stream() == Some(stream));
    let ray_hits = remember(RayHitsHandle::default).with(Clone::clone);
    let panel_hooks = SurfaceHooks { crop: panel_crop.clone(), placement: panel_placement.clone(), surface_gen, ray_hits: ray_hits.clone(), pointer_menu };
    let trackers = remember(|| Rc::new(RefCell::new((LoupeTracker::default(), ZoomTracker::default())))).with(Clone::clone);
    let fixed_gaze = remember(loupe::fixed_gaze_on_launch).with(|g| *g);
    let frame_hits = ray_hits.clone();
    let frame_crop = panel_crop;
    let frame_panel_placement = panel_placement;
    let frame_loupe = loupe_live.clone();
    SpatialFrameEffect(move |frame: &XrFrame| {
        if !displays().view(stream).visible {
            displays().reset_pointers(stream);
            frame_hits.borrow_mut().clear_all();
            let mut state = trackers.borrow_mut();
            state.0.reset();
            state.1 = ZoomTracker::default();
            frame_loupe.quad.set(None);
            if loupe_shown.get_non_reactive() {
                loupe_shown.set(false);
            }
            if frame_crop.get().is_some() {
                frame_crop.set(None);
                if let Some(p) = frame_panel_placement.borrow().as_ref() {
                    p.set_source_rect(None);
                }
            }
            if cursor_crop.get_non_reactive().is_some() {
                cursor_crop.set(None);
            }
            // A surface that leaves during a carry sends no `End`
            if carrying.get_non_reactive() {
                carrying.set(false);
            }
            if pointer_menu.get_non_reactive().is_some() {
                pointer_menu.set(None);
            }
            if cutout_active.get_non_reactive() {
                cutout_active.set(false);
                crate::cutout::cutouts().cancel_selecting();
            }
            return;
        }
        let want_cutout = crate::cutout::cutouts().selecting_stream() == Some(stream);
        if cutout_active.get_non_reactive() != want_cutout {
            cutout_active.set(want_cutout);
        }
        if carrying.get_non_reactive() {
            // The thumbstick's forward lean moves a carried panel away in Cranpose. Its lean across
            // resizes the panel.
            let lean = stick_lean(frame, 0);
            let mut all = shapes.get_non_reactive();
            let before = all[slot_index].width;
            let after = (before * (lean * RESIZE_SPEED * frame.period.as_secs_f32().clamp(0.0, 0.1)).exp()).clamp(WIDTH_RANGE[0], WIDTH_RANGE[1]);
            if after != before {
                all[slot_index].width = after;
                shapes.set(all);
            }
            // The stick that carries a panel scrolls nothing
            displays().update_pointers(stream, |pointers| ControlHand::BOTH.into_iter().for_each(|hand| pointers.lean(hand, [0.0; 2])));
        } else if pointer_test() {
            displays().set_pointer(stream, synthetic_pointer(frame.predicted_display_time));
        } else {
            let leans = [lean_of(&frame.left_controller), lean_of(&frame.right_controller)];
            displays().update_pointers(stream, |pointers| ControlHand::BOTH.into_iter().for_each(|hand| pointers.lean(hand, leans[hand.index()])));
        }
        let at = displays().cursor(stream);
        if cursor.get_non_reactive() != at {
            cursor.set(at);
        }

        let mode = loupe_mode.get_non_reactive();
        let mut state = trackers.borrow_mut();
        // Zero work when magnification is off and no zoom-out animation is running.
        if mode == LoupeMode::Off && state.1.is_idle() {
            if loupe_shown.get_non_reactive() {
                state.0.reset();
                frame_loupe.quad.set(None);
                frame_hits.borrow_mut().clear_surface(PointerSurface::Loupe);
                loupe_shown.set(false);
            }
            if frame_crop.get().is_some() {
                frame_crop.set(None);
                if let Some(p) = frame_panel_placement.borrow().as_ref() {
                    p.set_source_rect(None);
                }
            }
            if cursor_crop.get_non_reactive().is_some() {
                cursor_crop.set(None);
            }
            return;
        }

        let panel_pose = pose.get_non_reactive();
        let shape = shapes.get_non_reactive()[slot_index];
        let curve_radius = radius_for(&panel_pose, shape.width, shape.curved);
        let aspect = displays().view(stream).aspect;
        let panel_size_m = surface_size(shape.width, aspect).map(|dp| dp * METERS_PER_DP);
        let origin = frame_panel_placement.borrow().as_ref().and_then(SurfacePlacement::subspace_origin);
        let head_local = frame.device_pose.unwrap_or(Pose::IDENTITY);
        let head_in_subspace = origin.map(|origin| origin.inverse().then(&head_local));
        let (ray_gaze, aiming_loupe, any_ray) = {
            let hits = frame_hits.borrow();
            (hits.gaze(), hits.aiming_in_loupe(), hits.any())
        };
        let gaze = fixed_gaze.or_else(|| {
            let mac = displays().recent_cursor(stream, MAC_CURSOR_MAX_AGE);
            let head = origin.and_then(|origin| loupe::head_ray_hit(&origin, &panel_pose, panel_size_m, curve_radius, &head_local));
            loupe::gaze_point(ray_gaze, mac, head)
        });

        let next_crop = state.1.update(frame.predicted_display_time, mode == LoupeMode::Zoom, gaze, any_ray && fixed_gaze.is_none());
        if frame_crop.get() != next_crop {
            frame_crop.set(next_crop);
            if let Some(p) = frame_panel_placement.borrow().as_ref() {
                p.set_source_rect(next_crop);
            }
            if at.is_some() && cursor_crop.get_non_reactive() != next_crop {
                cursor_crop.set(next_crop);
            }
        }

        let next_loupe = if mode == LoupeMode::Loupe && !carrying.get_non_reactive() && !cutout_active.get_non_reactive() {
            let display_px = displays().picture_size(stream);
            head_in_subspace.and_then(|head| {
                state
                    .0
                    .update(frame.predicted_display_time, gaze, display_px, aiming_loupe && fixed_gaze.is_none())
                    .map(|center| {
                        let (source_rect, crop_px) = loupe::crop_rect(center, display_px);
                        loupe::loupe_placement(&panel_pose, panel_size_m, curve_radius, center, source_rect, crop_px, &head)
                    })
            })
        } else {
            state.0.reset();
            None
        };
        frame_loupe.quad.set(next_loupe);
        let want_shown = next_loupe.is_some();
        if let Some(quad) = next_loupe {
            if let Some(p) = frame_loupe.placement.borrow().as_ref() {
                p.set(quad.pose, quad.size_dp, Some(quad.source_rect));
            }
        } else if loupe_shown.get_non_reactive() {
            frame_hits.borrow_mut().clear_surface(PointerSurface::Loupe);
        }
        if loupe_shown.get_non_reactive() != want_shown {
            loupe_shown.set(want_shown);
        }
    });
    let view = view.get();
    if !view.visible {
        return;
    }
    let filter = rememberMutableStateOf(display_filter::first);
    if display_filter::steps_through() {
        FilterSteps(filter);
    }
    let cutout_crop = panel_hooks.crop.get();
    RoomSurface(stream, name, (pose, shapes, carrying), view.aspect, filter, panel_hooks);
    LoupeLayer(stream, loupe_shown, filter, loupe_live, surface_gen, ray_hits);
    let shape = shapes.get()[slot_index];
    let panel_pose = pose.get();
    let panel_size_m = surface_size(shape.width, view.aspect).map(|dp| dp * METERS_PER_DP);
    let curve_radius = radius_for(&panel_pose, shape.width, shape.curved);
    DisplayPointerMenu(stream, panel_pose, panel_size_m, curve_radius, pointer_menu, loupe_mode);
    crate::cutout_panel::CutoutOverlay(stream, panel_pose, panel_size_m, curve_radius, cutout_crop, cutout_active.get());
    if !displays().cursor_in_video(stream) && launch::args().string("cursor") != Some("none") {
        CursorRing(pose, shapes, slot_index, cursor, view.aspect, cursor_crop);
    }
}

/// The surface that the decoder writes into. The headset makes its swapchain at the size of the
/// panel's first composition (1.5 pixels to a dp) and keeps it when the user resizes the panel. The
/// decoder's pictures are larger. A test with the swapchain at 1600 by 900 dp (2400 by 1350 pixels) and
/// at 2560 by 1440 dp (3840 by 2160 pixels) showed the whole picture both times.
///
/// The surface starts at the pose that `pose` holds at its composition. Cranpose keeps the pose of
/// the user's last carry until the surface leaves the composition. The move events update `pose` for
/// the cursor ring and curve radius. The last event goes to `place.rs`.
#[composable]
fn RoomSurface(
    stream: u8,
    name: &'static str,
    (pose, shapes, carrying): (MutableState<Pose>, MutableState<[DisplayShape; crate::displays::SLOTS]>, MutableState<bool>),
    aspect: f32,
    filter: MutableState<DisplayFilter>,
    hooks: SurfaceHooks,
) {
    let slot_index = usize::from(stream - DESKTOP_STREAM);
    let shape = shapes.get()[slot_index];
    let current_pose = pose.get();
    let curve_radius = radius_for(&current_pose, shape.width, shape.curved);
    let summary = match curve_radius {
        Some(r) => format!("display {}: {:.2} m, curved (r={r:.2} m)", slot_index + 1, shape.width),
        None => format!("display {}: {:.2} m, flat", slot_index + 1, shape.width),
    };
    LaunchedEffect(summary.clone(), async move |_| log::info!("{summary}"));
    let [surface_width, surface_height] = surface_size(shape.width, aspect);
    // The sphere at the bottom right corner resizes the panel. The picture keeps its shape.
    let [smallest, largest] = WIDTH_RANGE.map(|width| surface_size(width, aspect));
    let limits = ResizeLimits::new().minimum_size(smallest[0], smallest[1]).maximum_size(largest[0], largest[1]).maintain_aspect_ratio(true);
    let resize = ResizePolicy::custom(move |event| {
        let mut all = shapes.get_non_reactive();
        all[slot_index].width = (event.size[0] * METERS_PER_DP).clamp(WIDTH_RANGE[0], WIDTH_RANGE[1]);
        shapes.set(all);
        if event.event_type == SpatialResizeEventType::End {
            place::save_width(name, all[slot_index].width);
            place::save_curved(name, all[slot_index].curved);
        }
    });
    let mut base = SubspaceModifier::new().size(surface_width, surface_height).resizable_with(limits, resize);
    if let Some(radius) = curve_radius {
        base = base.curved(radius / METERS_PER_DP);
    }
    let modifier = place::movable(
        name,
        base,
        current_pose,
        move |event: &SpatialMoveEvent| {
            let ended = event.event_type == SpatialMoveEventType::End;
            carrying.set(!ended);
            pose.set(event.pose);
            if ended {
                let current = shapes.get_non_reactive()[slot_index];
                place::save_width(name, current.width);
                place::save_curved(name, current.curved);
            }
        },
    );
    Surface(stream, modifier, shape.width, filter, Some(hooks));
}

/// The surface itself: the decoder's target and the pointer's events. `width_m` is the panel's
/// width in meters now, for the point on the picture.
#[composable]
fn Surface(
    stream: u8,
    modifier: SubspaceModifier,
    width_m: f32,
    filter: MutableState<DisplayFilter>,
    hooks: Option<SurfaceHooks>,
) {
    let id = hover::DISPLAY + u32::from(stream);
    let live_width = remember(|| Shared::new(width_m)).with(Clone::clone);
    live_width.set(width_m);
    let DisplayFilter { sampling, sharpening } = filter.get();
    let crop = hooks.as_ref().and_then(|h| h.crop.get());
    SpatialExternalSurface(StereoMode::Mono, modifier, sampling, sharpening, crop, move |scope| {
        if let Some(hooks) = &hooks {
            hooks.placement.set(Some(scope.placement()));
        }
        let created_gen = hooks.as_ref().map(|h| h.surface_gen);
        scope.on_surface_created(move |surface| {
            displays().set_surface(stream, Some(surface));
            if let Some(gen) = created_gen {
                gen.set(gen.get_non_reactive().wrapping_add(1));
            }
        });
        // The decoder stops before the callback returns, as the surface's owner requires. A surface
        // that leaves sends no `Exit`: a press that was on would stay down.
        let destroyed_hooks = hooks.clone();
        scope.on_surface_destroyed(move |_| {
            if let Some(hooks) = &destroyed_hooks {
                hooks.placement.set(None);
                hooks.ray_hits.borrow_mut().clear_all();
                hooks.pointer_menu.set(None);
            }
            displays().reset_pointers(stream);
            hover::clear_panel(id);
            displays().set_surface(stream, None);
            if let Some(hooks) = &destroyed_hooks {
                hooks.surface_gen.set(hooks.surface_gen.get_non_reactive().wrapping_add(1));
            }
        });
        let pointer_hooks = hooks.clone();
        let pointer_width = live_width.clone();
        scope.on_pointer_event(move |event| {
            if let Some(hovered) = hover::hover_of(event.kind) {
                hover::set(id, event.id.0, hovered);
            }
            let current_crop = pointer_hooks.as_ref().and_then(|h| h.crop.get());
            let at = displays().on_pointer_event_cropped(
                stream,
                &event,
                surface_size(pointer_width.get(), displays().view(stream).aspect),
                current_crop,
                PointerSurface::Panel,
            );
            if matches!(event.kind, PointerEventKind::Down) {
                displays().clear_focused_window();
            }
            if let (PointerEventKind::ButtonDown(button), Some(hooks)) = (event.kind, &pointer_hooks) {
                let hand = if event.id.0 == 1 { ControlHand::Left } else { ControlHand::Right };
                if hub().controls().action(hand, control_of(button)) == ControlAction::PanelMenu {
                    let next = if hooks.pointer_menu.get_non_reactive().is_some() { None } else { Some(at) };
                    hooks.pointer_menu.set(next);
                } else {
                    displays().clear_focused_window();
                }
            }
            if let Some(hooks) = &pointer_hooks {
                hooks.ray_hits.borrow_mut().set(PointerSurface::Panel, event.id.0, event.kind, at);
            }
        });
    });
}

/// The floating magnifying loupe quad: borrows the display panel's swapchain as one extra OpenXR
/// quad layer with a hard edge (0 copies, 0 decode). Pose, size and crop update in the frame loop
/// through `SurfacePlacement` without recomposing. Composes nothing while hidden.
#[composable]
fn LoupeLayer(stream: u8, shown: MutableState<bool>, filter: MutableState<DisplayFilter>, live: LoupeLive, surface_gen: MutableState<u64>, ray_hits: RayHitsHandle) {
    let _ = surface_gen.get();
    if !shown.get() {
        live.placement.set(None);
        return;
    }
    let Some(quad) = live.quad.get() else {
        live.placement.set(None);
        return;
    };
    let Some(surface) = displays().surface(stream) else { return };
    let compositions = remember(|| Rc::new(Cell::new(0u32))).with(Clone::clone);
    let n = compositions.get().wrapping_add(1);
    compositions.set(n);
    log::info!("loupe: composed (#{n})");
    let drop_placement = live.placement.clone();
    DisposableEffect(stream, move |_| {
        DisposableEffectResult::new(move || drop_placement.set(None))
    });
    let id = hover::DISPLAY + u32::from(stream);
    let DisplayFilter { sampling, sharpening } = filter.get();
    let modifier = SubspaceModifier::new().size(quad.size_dp[0], quad.size_dp[1]).with_pose(quad.pose);
    SpatialExternalSurfaceView(surface, StereoMode::Mono, modifier, sampling, sharpening, Some(quad.source_rect), move |scope| {
        live.placement.set(Some(scope.placement()));
        let pointer_hits = ray_hits.clone();
        let pointer_quad = live.quad.clone();
        scope.on_pointer_event(move |event| {
            if let Some(hovered) = hover::hover_of(event.kind) {
                hover::set(id, event.id.0, hovered);
            }
            let current = pointer_quad.get().unwrap_or(quad);
            let at = displays().on_pointer_event_cropped(stream, &event, current.size_dp, Some(current.source_rect), PointerSurface::Loupe);
            pointer_hits.borrow_mut().set(PointerSurface::Loupe, event.id.0, event.kind, at);
        });
    });
}

/// The test steps of the launch extra `display_filters` (see `display_filter.rs`): `filter` takes
/// each filter of the list at its time after the panel's first frame.
#[composable]
fn FilterSteps(filter: MutableState<DisplayFilter>) {
    let start = rememberMutableStateOf(|| None::<Duration>);
    let logged = rememberMutableStateOf(|| None::<usize>);
    SpatialFrameEffect(move |frame: &XrFrame| {
        let now = frame.predicted_display_time;
        let first = start.get_non_reactive().unwrap_or_else(|| {
            start.set(Some(now));
            now
        });
        let (index, next) = display_filter::at(now.saturating_sub(first));
        if logged.get_non_reactive() != Some(index) {
            logged.set(Some(index));
            log::info!("{}", display_filter::describe(index, next));
        }
        if filter.get_non_reactive() != next {
            filter.set(next);
        }
    });
}

/// The display that rides with the hand menu, in the menu's `frame` (see `hand_menu.rs`). The panel is
/// small, so it asks for a smaller picture (see `display_wish.rs`). The user can resize it with the
/// corner sphere. The sphere under it carries it: the carry sets its offset from the controller,
/// which `place.rs` keeps under the frame's name for the display.
#[composable]
pub fn HandDisplay(stream: u8, frame: HandFrame) {
    let view = watch(stream);
    let name = frame.display;
    let width = rememberMutableStateOf(move || place::saved_width(name).map_or(HAND_START_WIDTH, |width| width.clamp(HAND_WIDTH[0], HAND_WIDTH[1])));
    SpatialFrameEffect(move |frame: &XrFrame| {
        if !displays().view(stream).visible {
            displays().reset_pointers(stream);
            return;
        }
        if pointer_test() {
            displays().set_pointer(stream, synthetic_pointer(frame.predicted_display_time));
        } else {
            let leans = [lean_of(&frame.left_controller), lean_of(&frame.right_controller)];
            displays().update_pointers(stream, |pointers| ControlHand::BOTH.into_iter().for_each(|hand| pointers.lean(hand, leans[hand.index()])));
        }
    });
    let view = view.get();
    if !view.visible {
        return;
    }
    let [surface_width, surface_height] = surface_size(width.get(), view.aspect);
    let [smallest, largest] = HAND_WIDTH.map(|width| surface_size(width, view.aspect));
    let limits = ResizeLimits::new().minimum_size(smallest[0], smallest[1]).maximum_size(largest[0], largest[1]).maintain_aspect_ratio(true);
    let resize = ResizePolicy::custom(move |event| {
        width.set((event.size[0] * METERS_PER_DP).clamp(HAND_WIDTH[0], HAND_WIDTH[1]));
        if event.event_type == SpatialResizeEventType::End {
            place::save_width(name, width.get_non_reactive());
        }
    });
    let saved = remember(move || place::saved_pose(name)).with(|pose: &Option<Pose>| *pose);
    let pose = saved.unwrap_or_else(|| hand_menu::hand_display_start(frame, [surface_width, surface_height]));
    let modifier = place::movable(name, SubspaceModifier::new().size(surface_width, surface_height).resizable_with(limits, resize), pose, |_| {});
    let filter = rememberMutableStateOf(display_filter::first);
    if display_filter::steps_through() {
        FilterSteps(filter);
    }
    Surface(stream, modifier, width.get(), filter, None);
}

/// The pose of a ring that lies on the point `[u, v]` of a picture (from its top left corner) on
/// a flat or curved panel at `panel`, `CURSOR_LIFT` meters in front of it. `size` is the panel's
/// width and height in meters.
fn ring_pose(panel: &Pose, size: [f32; 2], at: [f32; 2], curve_radius: Option<f32>) -> Pose {
    loupe::surface_point_pose(panel, size, at, curve_radius, CURSOR_LIFT)
}

/// The Mac's cursor as a small panel in front of the picture.
#[composable]
fn CursorRing(
    pose: MutableState<Pose>,
    shapes: MutableState<[DisplayShape; crate::displays::SLOTS]>,
    slot_index: usize,
    cursor: MutableState<Option<[f32; 2]>>,
    aspect: f32,
    panel_crop: MutableState<Option<[f32; 4]>>,
) {
    let Some(mut at) = cursor.get() else { return };
    if let Some([u0, v0, u1, v1]) = panel_crop.get() {
        let (du, dv) = (u1 - u0, v1 - v0);
        if du <= 1e-4 || dv <= 1e-4 || at[0] < u0 || at[0] > u1 || at[1] < v0 || at[1] > v1 {
            return;
        }
        at = [(at[0] - u0) / du, (at[1] - v0) / dv];
    }
    let current_pose = pose.get();
    let shape = shapes.get()[slot_index];
    let size = surface_size(shape.width, aspect).map(|dp| dp * METERS_PER_DP);
    let curve_radius = radius_for(&current_pose, shape.width, shape.curved);
    let modifier = SubspaceModifier::new()
        .size(CURSOR_SIZE, CURSOR_SIZE)
        .with_pose(ring_pose(&current_pose, size, at, curve_radius))
        .layer_priority(layer_rank::DISPLAY);
    SpatialPanel(modifier, || {
        Box(
            Modifier::empty()
                .fill_max_size()
                .background(Color(1.0, 1.0, 1.0, 0.9))
                .rounded_corners(CURSOR_SIZE / 2.0)
                .border(3.0, Color(0.05, 0.05, 0.08, 1.0), RoundedCornerShape::uniform(CURSOR_SIZE / 2.0)),
            BoxSpec::default(),
            || {},
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    #[test]
    fn the_panel_is_as_wide_as_the_user_made_it_and_as_high_as_the_picture_is() {
        let [w, h] = surface_size(1.6, 16.0 / 9.0);
        assert!(close(w, 1600.0) && close(h, 900.0), "{w} {h}");
        let [w, h] = surface_size(1.0, 2.0);
        assert!((w - 1000.0).abs() < 1e-2 && (h - 500.0).abs() < 1e-2, "{w} {h}");
    }

    #[test]
    fn the_first_display_keeps_the_name_that_the_saved_places_have() {
        assert_eq!(panel_name(DESKTOP_STREAM), "desktop");
        assert_eq!(panel_name(DESKTOP_STREAM + 1), "display2");
        let names: Vec<&str> = (0..4).map(|i| panel_name(DESKTOP_STREAM + i)).collect();
        for (i, name) in names.iter().enumerate() {
            assert!(!names[..i].contains(name));
        }
    }

    #[test]
    fn the_added_displays_start_around_the_first_one() {
        let (first, first_width) = start_of(DESKTOP_STREAM, true);
        assert_eq!((first.position, first_width), ([0.0, -0.1, -0.5], 1.6));
        let (right, _) = start_of(DESKTOP_STREAM + 1, true);
        let (left, _) = start_of(DESKTOP_STREAM + 2, true);
        assert!(right.position[0] > 1.0 && left.position[0] < -1.0);
        let (above, _) = start_of(DESKTOP_STREAM + 3, true);
        assert!(above.position[1] > 0.5);
    }

    #[test]
    fn the_cursor_ring_lies_on_the_point_in_front_of_the_picture() {
        // A panel 1.6 m by 0.9 m, 1.5 m ahead of the head, which is 0.5 m behind the subspace's
        // origin. The cursor at one quarter across and one quarter down is 40 cm left of the
        // middle and 22.5 cm above it, 4 mm in front.
        let panel = Pose::at([0.0, 0.0, -0.5]);
        let at = ring_pose(&panel, [1.6, 0.9], [0.25, 0.25], None).position;
        assert!(close(at[0], -0.4) && close(at[1], 0.225) && close(at[2], -0.5 + CURSOR_LIFT), "{at:?}");
        let turned = Pose { position: [1.0, 0.0, 0.0], ..SubspaceModifier::new().rotate(0.0, 90.0, 0.0).pose() };
        let at = ring_pose(&turned, [1.6, 0.9], [0.0, 0.5], None).position;
        assert!(close(at[0], 1.0 + CURSOR_LIFT) && close(at[2], 0.8), "{at:?}");

        // On a 3.0 m curved panel at r = 1.5 m, u = 0.9 (arc +1.2 m, angle 0.8 rad) lifts 4 mm
        // toward the cylinder axis and faces the axis.
        let curved = ring_pose(&panel, [3.0, 1.6875], [0.9, 0.5], Some(1.5));
        let r_in = 1.5 - CURSOR_LIFT;
        let angle = 0.8_f32;
        assert!(close(curved.position[0], r_in * angle.sin()), "{curved:?}");
        assert!(close(curved.position[2], 1.0 - r_in * angle.cos()), "{curved:?}");
        let normal = curved.rotate([0.0, 0.0, 1.0]);
        assert!(close(normal[0], -angle.sin()) && close(normal[2], angle.cos()), "{normal:?}");
    }

    #[test]
    fn size_steps_cycle_through_standard_medium_and_large() {
        assert!(close(next_size_step(1.6), 2.4));
        assert!(close(next_size_step(2.4), 3.0));
        assert!(close(next_size_step(3.0), 1.6));
        assert!(close(next_size_step(2.0), 2.4));
        assert!(close(next_size_step(0.8), 1.6));
        assert!(close(next_size_step(4.5), 1.6));
    }

    #[test]
    fn curve_radius_matches_distance_and_clamps_wide_close_panels() {
        assert!(close(curve_radius_m(&Pose::at([0.0, 0.0, -0.5]), 3.0), 1.5));
        assert!(close(curve_radius_m(&Pose::at([0.0, 0.0, -0.35]), 2.4), 1.35));
        assert!(close(curve_radius_m(&Pose::at([0.0, 0.0, -2.0]), 6.0), 3.0));
        // Close very wide panel clamps radius so arc never exceeds MAX_CURVE_ARC_RAD.
        let clamped = curve_radius_m(&Pose::at([0.0, 0.0, 0.2]), 3.0);
        assert!((3.0 / clamped) <= MAX_CURVE_ARC_RAD + 1e-4, "radius={clamped}");
    }

    #[test]
    fn saved_layouts_stay_flat_and_new_layouts_start_curved() {
        // Brand-new layout starts curved.
        assert!(start_curved_from(None, None, false, false, false));
        // Existing saved room layout without explicit curve choice stays flat.
        assert!(!start_curved_from(None, None, false, false, true));
        // Existing saved pose or width without explicit curve choice stays flat.
        assert!(!start_curved_from(None, None, false, true, false));
        // Explicit saved choice wins over both.
        assert!(start_curved_from(None, Some(true), false, true, true));
        assert!(!start_curved_from(None, Some(false), false, false, false));
        // Launch override wins over saved choice.
        assert!(!start_curved_from(Some(CurveOverride::Flat), Some(true), false, false, false));
        assert!(start_curved_from(Some(CurveOverride::Auto), Some(false), false, true, true));
        assert_eq!(curve_override_from(Some("1.5")), Some(CurveOverride::Radius(1.5)));
        assert_eq!(curve_override_from(Some("off")), Some(CurveOverride::Flat));
        assert_eq!(curve_override_from(Some("on")), Some(CurveOverride::Auto));
    }

    #[test]
    fn look_at_u_orbits_flat_and_curved_side_straight_ahead_of_head() {
        let base = Pose::at([0.0, 0.0, -0.5]);
        // Curved 3.0 m at 1.5 m: point u = 0.9 lands straight ahead at z = -0.5 facing +z.
        let curved = look_at_u_pose(base, 3.0, Some(1.5), 0.9);
        let pt = loupe::surface_point_pose(&curved, [3.0, 1.6875], [0.9, 0.5], Some(1.5), 0.0);
        assert!(close(pt.position[0], 0.0) && close(pt.position[2], -0.5), "{pt:?}");
        let normal = pt.rotate([0.0, 0.0, 1.0]);
        assert!(close(normal[0], 0.0) && close(normal[2], 1.0), "{normal:?}");

        // Flat 3.0 m at 1.5 m: point u = 0.9 lands straight ahead at distance hypot(1.2, 1.5).
        let flat = look_at_u_pose(base, 3.0, None, 0.9);
        let pt_flat = loupe::surface_point_pose(&flat, [3.0, 1.6875], [0.9, 0.5], None, 0.0);
        let expected_dist = 1.2_f32.hypot(1.5);
        assert!(close(pt_flat.position[0], 0.0) && close(1.0 - pt_flat.position[2], expected_dist), "{pt_flat:?}");
    }

    #[test]
    fn the_pointer_test_presses_each_button_in_its_turn() {
        let seen: Vec<u8> = (0..60).map(|i| synthetic_pointer(Duration::from_secs_f32(i as f32 * 0.1)).buttons).collect();
        for bit in [mouse::LEFT, mouse::RIGHT, mouse::MIDDLE] {
            assert!(seen.contains(&bit), "{bit}: {seen:?}");
        }
        assert!(synthetic_pointer(Duration::from_secs_f32(4.5)).scroll[0] > 0.0);
    }
}
