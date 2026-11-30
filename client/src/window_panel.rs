//! Lifted Mac window panels and the display panel's pointer menu (issue #222, step 5).
//!
//! Pointing at a Mac display panel and opening its pointer menu (`Action::PanelMenu`, Grip by
//! default) asks the host what window lies under the ray. If that window is smaller than the
//! display, the menu offers "Lift this window", which places the window on a movable, resizable
//! panel of its own in front of the display panel (~1 headset pixel per display pixel for a 1600 px
//! window at 1.6 m / 1.5 m).
//!
//! Two rendering modes keep cost minimal:
//! - While the parent display is shown: a `SpatialExternalSurfaceView` borrowing the parent
//!   display's swapchain with `source_rect` set to the window's normalized bounds (0 extra stream,
//!   encode, decode or VRAM; moves update `source_rect` via `SurfacePlacement` without recomposing).
//! - While the parent display is hidden: a `SpatialExternalSurface` fed by a dedicated cropped
//!   HEVC stream of the window's size from the parent display's single `SCStream`.
//! - While the lifted window panel is hidden: composes nothing and wishes no stream (0 cost).

use crate::{
    display_filter::{self, DisplayFilter},
    display_panel::{lean_of, stick_lean, surface_size, RESIZE_SPEED, WIDTH_RANGE},
    displays::{displays, PointerSurface},
    hover, launch,
    loupe::LoupeMode,
    panel_layout::layer_rank,
    ui::{text_style, ACCENT_COLOR, KEY_COLOR, MUTED_COLOR, PANEL_COLOR, TEXT_COLOR},
};
use cranpose::{prelude::*, text::FontWeight, PointerEventKind};
use cranpose_xr::{
    MovePolicy, Pose, ResizeLimits, ResizePolicy, SpatialExternalSurface, SpatialExternalSurfaceView, SpatialFrameEffect,
    SpatialMoveEventType, SpatialPanel, StereoMode, SubspaceModifier, SurfacePlacement, XrFrame,
    METERS_PER_DP,
};
use cranvr_common::controls::Hand as ControlHand;
use cranvr_proto::message::{window_index, LiftedWindow, WindowTarget};
use std::{cell::RefCell, rc::Rc, time::Duration};

/// How far in front of its parent display a newly lifted window panel starts, in meters.
pub const LIFT_OFFSET_M: f32 = 0.08;
/// Horizontal stagger between multiple newly lifted windows, in meters.
const LIFT_STAGGER_M: f32 = 0.14;
/// Default width bounds for a newly lifted window (1600 px -> 1.6 m -> ~1 hpx/dpx at 1.5 m).
const DEFAULT_MIN_WIDTH_M: f32 = 0.5;
const DEFAULT_MAX_WIDTH_M: f32 = 1.6;
/// Maximum default height for tall portrait windows, in meters.
const DEFAULT_MAX_HEIGHT_M: f32 = 1.2;
/// How often a lifted window panel checks bounds/mode changes while shown.
const POLL: Duration = Duration::from_millis(80);
/// How often the open display pointer menu checks the host's probe answer.
const MENU_POLL: Duration = Duration::from_millis(40);
/// Pointer menu offset in front of the display panel, in meters.
const POINTER_MENU_LIFT_M: f32 = 0.045;
/// Pointer menu width in dp (millimeters).
const POINTER_MENU_WIDTH_DP: f32 = 340.0;

/// Default physical width in meters for a newly lifted window of `size_px` backing pixels:
/// 1600 px -> 1.6 m (~1 headset px per display px at 1.5 m), narrower windows scale linearly so
/// small dialogs stay ~1 hpx/dpx without blowing up, and tall windows respect `DEFAULT_MAX_HEIGHT_M`.
pub fn default_window_width(size_px: [u32; 2]) -> f32 {
    let w_px = size_px[0].max(64) as f32;
    let h_px = size_px[1].max(64) as f32;
    let aspect = (w_px / h_px).max(0.2);
    let target = (w_px / 1000.0).clamp(DEFAULT_MIN_WIDTH_M, DEFAULT_MAX_WIDTH_M);
    target.min(DEFAULT_MAX_HEIGHT_M * aspect).clamp(WIDTH_RANGE[0], WIDTH_RANGE[1])
}

/// Starting pose of a newly lifted window panel in front of its parent display panel.
pub fn start_window_pose(parent_pose: Pose, slot_index: usize) -> Pose {
    let stagger = match slot_index {
        0 => 0.0,
        1 => LIFT_STAGGER_M,
        2 => -LIFT_STAGGER_M,
        _ => LIFT_STAGGER_M * 0.5,
    };
    parent_pose.then(&Pose::at([stagger, 0.0, LIFT_OFFSET_M + slot_index as f32 * 0.01]))
}

/// Pose of the display panel's pointer menu anchored at normalized `at_uv`, clamped inside the
/// display panel bounds and lifted slightly in front of the flat or curved panel.
pub fn pointer_menu_pose(panel_pose: &Pose, panel_size_m: [f32; 2], curve_radius: Option<f32>, at_uv: [f32; 2]) -> Pose {
    let half_menu_w = POINTER_MENU_WIDTH_DP * METERS_PER_DP * 0.5;
    let half_menu_h = 0.14;
    let max_x = (panel_size_m[0] * 0.5 - half_menu_w).max(0.0);
    let max_y = (panel_size_m[1] * 0.5 - half_menu_h).max(0.0);
    let local_x = ((at_uv[0].clamp(0.0, 1.0) - 0.5) * panel_size_m[0]).clamp(-max_x, max_x);
    let local_y = ((0.5 - at_uv[1].clamp(0.0, 1.0)) * panel_size_m[1]).clamp(-max_y, max_y);
    let clamped_uv = [
        if panel_size_m[0] > 1e-4 { local_x / panel_size_m[0] + 0.5 } else { 0.5 },
        if panel_size_m[1] > 1e-4 { 0.5 - local_y / panel_size_m[1] } else { 0.5 },
    ];
    crate::loupe::surface_point_pose(panel_pose, panel_size_m, clamped_uv, curve_radius, POINTER_MENU_LIFT_M)
}

/// Optional launch extra `lift_window` (`U,V`) for automated desk headset proofs: lifts the window
/// at `(U, V)` on Display 1 once the host lists it.
pub fn lift_on_launch() -> Option<[f32; 2]> {
    let args = launch::args();
    let (u, v) = args.string("lift_window")?.split_once(',')?;
    let (u, v) = (u.trim().parse::<f32>().ok()?, v.trim().parse::<f32>().ok()?);
    (u.is_finite() && v.is_finite()).then(|| [u.clamp(0.0, 1.0), v.clamp(0.0, 1.0)])
}

/// Whether the launch extra `lifted_window_mode=hidden` keeps newly lifted windows hidden
/// immediately after lifting, for measuring hidden lifted panel cost.
pub fn hide_lifted_on_launch() -> bool {
    launch::args().string("lifted_window_mode") == Some("hidden")
}

/// Which rendering mode a lifted window panel currently uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderMode {
    /// Borrows the parent display's swapchain with `source_rect` (0 extra streams/VRAM).
    Shared,
    /// Owns its own surface fed by the window's standalone cropped stream (parent display hidden).
    Standalone,
    /// Waiting for parent surface or standalone crop stream parameters to arrive.
    Waiting,
}

/// Pure decision rule for a lifted window's render mode.
pub fn pick_render_mode(parent_shown: bool, parent_has_surface: bool, crop_stream_visible: bool) -> RenderMode {
    if parent_shown {
        if parent_has_surface {
            RenderMode::Shared
        } else {
            RenderMode::Waiting
        }
    } else if crop_stream_visible {
        RenderMode::Standalone
    } else {
        RenderMode::Waiting
    }
}

/// Which items the display panel's pointer menu offers for `target`.
/// "Lift this window" is offered ONLY when the host returned a liftable window smaller than the display.
pub fn offers_lift(target: Option<&WindowTarget>, stream: u8) -> bool {
    target.is_some_and(|t| t.stream == stream)
}

/// The floating pointer menu anchored at the ray hit on a display panel.
/// Composes nothing while closed (0 layers, 0 work).
#[composable]
pub fn DisplayPointerMenu(
    stream: u8,
    panel_pose: Pose,
    panel_size_m: [f32; 2],
    curve_radius: Option<f32>,
    menu_at: MutableState<Option<[f32; 2]>>,
    loupe_mode: MutableState<LoupeMode>,
) {
    let Some(at) = menu_at.get() else {
        return;
    };
    let target = rememberMutableStateOf(|| displays().window_target());
    LaunchedEffect((stream, at[0].to_bits(), at[1].to_bits()), async move |_| {
        displays().probe_window(stream, at);
        loop {
            let now = displays().window_target();
            if target.get_non_reactive() != now {
                target.set(now);
            }
            delay(MENU_POLL).await;
        }
    });
    let current_target = target.get();
    let liftable = offers_lift(current_target.as_ref(), stream).then_some(current_target).flatten();
    let height_dp = if liftable.is_some() { 324.0 } else { 212.0 };
    let pose = pointer_menu_pose(&panel_pose, panel_size_m, curve_radius, at);
    let modifier = SubspaceModifier::new()
        .size(POINTER_MENU_WIDTH_DP, height_dp)
        .with_pose(pose)
        .layer_priority(layer_rank::DISPLAY);
    let current_loupe = loupe_mode.get();
    SpatialPanel(modifier, move || {
        let hovered = hover::hover_modifier(hover::POINTER_MENU);
        let liftable = liftable.clone();
        Column(
            Modifier::empty().fill_max_size().then(hovered).background(PANEL_COLOR).rounded_corners(20.0).padding(16.0),
            ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(8.0)),
            move || {
                if let Some(win) = liftable.clone() {
                    Text(win.title.clone(), Modifier::empty().fill_max_width(), text_style(22.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                    Text(
                        format!("{} x {} px", win.size_px[0], win.size_px[1]),
                        Modifier::empty().fill_max_width(),
                        text_style(18.0, MUTED_COLOR, None),
                    );
                    Button(
                        Modifier::empty().fill_max_width().height(48.0).background(ACCENT_COLOR).rounded_corners(12.0),
                        ButtonSpec::default(),
                        move || {
                            displays().lift_window(stream, at);
                            displays().clear_window_target();
                            menu_at.set(None);
                        },
                        || {
                            Text("Lift this window", Modifier::empty(), text_style(22.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                        },
                    );
                }
                Row(
                    Modifier::empty().fill_max_width().height(46.0),
                    RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(8.0)),
                    move || {
                        Button(
                            Modifier::empty()
                                .weight(1.0)
                                .fill_max_height()
                                .background(if current_loupe == LoupeMode::Loupe { ACCENT_COLOR } else { KEY_COLOR })
                                .rounded_corners(12.0),
                            ButtonSpec::default(),
                            move || {
                                loupe_mode.set(loupe_mode.get_non_reactive().toggle_loupe());
                                menu_at.set(None);
                            },
                            || {
                                Text("Loupe", Modifier::empty(), text_style(20.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                            },
                        );
                        Button(
                            Modifier::empty()
                                .weight(1.0)
                                .fill_max_height()
                                .background(if current_loupe == LoupeMode::Zoom { ACCENT_COLOR } else { KEY_COLOR })
                                .rounded_corners(12.0),
                            ButtonSpec::default(),
                            move || {
                                loupe_mode.set(loupe_mode.get_non_reactive().toggle_zoom());
                                menu_at.set(None);
                            },
                            || {
                                Text("Zoom", Modifier::empty(), text_style(20.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                            },
                        );
                    },
                );
                Button(
                    Modifier::empty().fill_max_width().height(46.0).background(ACCENT_COLOR).rounded_corners(12.0),
                    ButtonSpec::default(),
                    move || {
                        displays().clear_window_target();
                        crate::cutout::cutouts().start_selecting(stream);
                        menu_at.set(None);
                    },
                    || {
                        Text("Cut out", Modifier::empty(), text_style(20.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                    },
                );
                Button(
                    Modifier::empty().fill_max_width().height(42.0).background(KEY_COLOR).rounded_corners(12.0),
                    ButtonSpec::default(),
                    move || {
                        displays().clear_window_target();
                        menu_at.set(None);
                    },
                    || {
                        Text("Close", Modifier::empty(), text_style(20.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                    },
                );
            },
        );
    });
}

/// Non-reactive state shared between a lifted window's `SpatialFrameEffect` and surface callbacks.
#[derive(Clone)]
struct LiveBounds {
    bounds_uv: Rc<RefCell<[f32; 4]>>,
    placement: Rc<RefCell<Option<SurfacePlacement>>>,
}

impl PartialEq for LiveBounds {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.bounds_uv, &other.bounds_uv)
    }
}

/// One lifted Mac window as its own movable, resizable panel in the room.
/// Composes nothing when not mounted by `ui.rs` (hidden lifted panel costs nothing).
#[composable]
pub fn LiftedWindowPanel(window_id: u32, parent_pose: Pose, parent_shown: bool) {
    let info_state = rememberMutableStateOf(move || displays().lifted_window(window_id));
    let surface_gen = rememberMutableStateOf(|| displays().surface_generation());
    let crop_visible = rememberMutableStateOf(|| {
        displays()
            .lifted_window(window_id)
            .is_some_and(|w| displays().view(w.crop_stream).visible)
    });
    let initial = info_state.get_non_reactive();
    let slot_index = initial.as_ref().and_then(|w| window_index(w.crop_stream)).map_or(0, usize::from);
    let init_width = initial.as_ref().map_or(1.6, |w| default_window_width(w.size_px));
    let init_bounds = initial.as_ref().map_or([0.0, 0.0, 1.0, 1.0], |w| w.bounds_uv);

    let pose = rememberMutableStateOf(move || start_window_pose(parent_pose, slot_index));
    let width = rememberMutableStateOf(move || init_width);
    let carrying = rememberMutableStateOf(|| false);
    let live = remember(move || LiveBounds {
        bounds_uv: Rc::new(RefCell::new(init_bounds)),
        placement: Rc::new(RefCell::new(None)),
    })
    .with(Clone::clone);

    // Poll window metadata and surface generation. Pure moves (unchanged size/parent) update
    // `source_rect` directly through `SurfacePlacement` without recomposing.
    let poll_live = live.clone();
    LaunchedEffect(window_id, async move |_| loop {
        let now_gen = displays().surface_generation();
        if surface_gen.get_non_reactive() != now_gen {
            surface_gen.set(now_gen);
        }
        let now_info = displays().lifted_window(window_id);
        let now_crop_vis = now_info.as_ref().is_some_and(|w| displays().view(w.crop_stream).visible);
        if crop_visible.get_non_reactive() != now_crop_vis {
            crop_visible.set(now_crop_vis);
        }
        if let Some(info) = now_info {
            let prev = info_state.get_non_reactive();
            let prev_uv = *poll_live.bounds_uv.borrow();
            if prev_uv != info.bounds_uv {
                *poll_live.bounds_uv.borrow_mut() = info.bounds_uv;
                if let Some(placement) = poll_live.placement.borrow().as_ref() {
                    placement.set_source_rect(Some(info.bounds_uv));
                }
            }
            let structural_change = prev.as_ref().is_none_or(|p| {
                p.parent_stream != info.parent_stream || p.crop_stream != info.crop_stream || p.size_px != info.size_px
            });
            if structural_change {
                if let Some(prev) = prev.as_ref() {
                    if prev.size_px[0] > 0 && prev.size_px[0] != info.size_px[0] {
                        let scale = info.size_px[0] as f32 / prev.size_px[0] as f32;
                        let resized = (width.get_non_reactive() * scale).clamp(WIDTH_RANGE[0], WIDTH_RANGE[1]);
                        width.set(resized);
                    }
                }
                info_state.set(Some(info));
            }
        } else if info_state.get_non_reactive().is_some() {
            info_state.set(None);
        }
        delay(POLL).await;
    });

    // Thumbstick resize while carrying and scroll lean forwarding while pointing.
    SpatialFrameEffect(move |frame: &XrFrame| {
        let Some(info) = displays().lifted_window(window_id) else {
            if carrying.get_non_reactive() {
                carrying.set(false);
            }
            return;
        };
        if carrying.get_non_reactive() {
            let lean = stick_lean(frame, 0);
            let before = width.get_non_reactive();
            let after = (before * (lean * RESIZE_SPEED * frame.period.as_secs_f32().clamp(0.0, 0.1)).exp())
                .clamp(WIDTH_RANGE[0], WIDTH_RANGE[1]);
            if after != before {
                width.set(after);
            }
            displays().update_pointers(info.parent_stream, |pointers| {
                ControlHand::BOTH.into_iter().for_each(|hand| pointers.lean(hand, [0.0; 2]));
            });
        } else {
            let leans = [lean_of(&frame.left_controller), lean_of(&frame.right_controller)];
            displays().update_pointers(info.parent_stream, |pointers| {
                ControlHand::BOTH.into_iter().for_each(|hand| pointers.lean(hand, leans[hand.index()]));
            });
        }
    });

    let _ = surface_gen.get();
    let Some(info) = info_state.get() else {
        return;
    };
    let parent_surface = parent_shown.then(|| displays().surface(info.parent_stream)).flatten();
    let mode = pick_render_mode(parent_shown, parent_surface.is_some(), crop_visible.get());
    if mode == RenderMode::Waiting {
        return;
    }

    let filter = rememberMutableStateOf(display_filter::first);
    let aspect = (info.size_px[0].max(1) as f32) / (info.size_px[1].max(1) as f32);
    let [surface_width, surface_height] = surface_size(width.get(), aspect);
    let [smallest, largest] = WIDTH_RANGE.map(|w| surface_size(w, aspect));
    let limits = ResizeLimits::new()
        .minimum_size(smallest[0], smallest[1])
        .maximum_size(largest[0], largest[1])
        .maintain_aspect_ratio(true);
    let resize = ResizePolicy::custom(move |event| {
        width.set((event.size[0] * METERS_PER_DP).clamp(WIDTH_RANGE[0], WIDTH_RANGE[1]));
    });
    let modifier = SubspaceModifier::new()
        .size(surface_width, surface_height)
        .resizable_with(limits, resize)
        .with_pose(pose.get_non_reactive())
        .movable_with(MovePolicy::system(move |event| {
            let ended = event.event_type == SpatialMoveEventType::End;
            carrying.set(!ended);
            pose.set(event.pose);
        }));

    let is_shared = mode == RenderMode::Shared;
    LaunchedEffect((window_id, is_shared), async move |_| {
        log::info!(
            "window panel {window_id} ({:?}): {}",
            info.title,
            if is_shared {
                format!("shared swapchain on display {}", info.parent_stream)
            } else {
                format!("standalone crop stream {}", info.crop_stream)
            }
        );
    });

    let hover_id = hover::DISPLAY + u32::from(info.crop_stream);
    let DisplayFilter { sampling, sharpening } = filter.get();
    let parent_stream = info.parent_stream;
    let crop_stream = info.crop_stream;
    let live_ref = live.clone();

    key(is_shared, move || {
        if let Some(surface) = parent_surface.clone() {
            let drop_placement = live_ref.placement.clone();
            DisposableEffect(window_id, move |_| {
                DisposableEffectResult::new(move || {
                    *drop_placement.borrow_mut() = None;
                    hover::clear_panel(hover_id);
                })
            });
            let init_uv = *live_ref.bounds_uv.borrow();
            let scope_live = live_ref.clone();
            SpatialExternalSurfaceView(surface, StereoMode::Mono, modifier.clone(), sampling, sharpening, Some(init_uv), move |scope| {
                *scope_live.placement.borrow_mut() = Some(scope.placement());
                let pointer_live = scope_live.clone();
                scope.on_pointer_event(move |event| {
                    handle_window_pointer(window_id, parent_stream, hover_id, width, aspect, &pointer_live, &event);
                });
            });
        } else {
            let scope_live = live_ref.clone();
            SpatialExternalSurface(StereoMode::Mono, modifier.clone(), sampling, sharpening, None, move |scope| {
                *scope_live.placement.borrow_mut() = None;
                scope.on_surface_created(move |surface| {
                    displays().set_surface(crop_stream, Some(surface));
                });
                scope.on_surface_destroyed(move |_| {
                    displays().reset_pointers(parent_stream);
                    hover::clear_panel(hover_id);
                    displays().set_surface(crop_stream, None);
                });
                let pointer_live = scope_live.clone();
                scope.on_pointer_event(move |event| {
                    handle_window_pointer(window_id, parent_stream, hover_id, width, aspect, &pointer_live, &event);
                });
            });
        }
    });
}

fn handle_window_pointer(
    window_id: u32,
    parent_stream: u8,
    hover_id: u32,
    width: MutableState<f32>,
    aspect: f32,
    live: &LiveBounds,
    event: &cranpose::PointerEvent,
) {
    if let Some(hovered) = hover::hover_of(event.kind) {
        hover::set(hover_id, event.id.0, hovered);
    }
    if matches!(event.kind, PointerEventKind::Enter | PointerEventKind::Down | PointerEventKind::ButtonDown(_)) {
        displays().focus_window(window_id);
    }
    let current_uv = *live.bounds_uv.borrow();
    displays().on_pointer_event_cropped(
        parent_stream,
        event,
        surface_size(width.get_non_reactive(), aspect),
        Some(current_uv),
        PointerSurface::Window(window_id),
    );
}

/// Checks whether a lifted window is currently rendering a surface layer (either borrowing its
/// parent display's swapchain or displaying its standalone crop stream).
pub fn window_renders_surface(info: &LiftedWindow, parent_shown: bool) -> bool {
    if parent_shown {
        displays().view(info.parent_stream).visible && displays().surface(info.parent_stream).is_some()
    } else {
        displays().view(info.crop_stream).visible
    }
}

#[cfg(test)]
#[path = "tests/window_panel.rs"]
mod tests;
