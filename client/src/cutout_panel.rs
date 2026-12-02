//! Spatial UI for free-style screen cutout selection and floating transparent screenshot pieces.
//!
//! - [`CutoutGem`] sits under each shown room display beside the bottom move sphere so cutout mode
//!   is one click away without opening the hand menu (0 layers when the display is hidden).
//! - [`CutoutOverlay`] floats 6 mm in front of a flat or curved display panel only while cutout
//!   mode is active on that display (0 layers and 0 work otherwise). Dragging with the trigger or
//!   hand pinch traces any free-style shape (or a rectangle) without forwarding clicks to the Mac.
//! - [`CutoutPiecePanel`] renders each cut-out screenshot at its native pixel resolution on a
//!   dedicated OpenXR static image swapchain (`SpatialImage` with `Sharpening::Normal`), movable
//!   anywhere in 6-DoF VR space, resizable by corner handle or thumbstick while carrying, and
//!   removable via a hover-only close button or from the hand menu.

use crate::{
    cutout::{cutouts, overlay_geometry, spawn_pose_and_width, SelectionDraft, ShapeMode, CUTOUT_WIDTH_RANGE},
    display_panel::{stick_lean, surface_point_pose, surface_size, RESIZE_SPEED},
    displays::displays,
    hologram_ui::{GlassButton, Label, PanelStyle, Words},
    hover,
    panel_layout::layer_rank,
    spatial_ui::KEY_DANGER,
    ui::{text_style, ACCENT_COLOR, KEY_COLOR, PANEL_COLOR, STOP_COLOR, TEXT_COLOR},
};
use cranpose::{
    prelude::*,
    text::FontWeight,
    Brush, DrawStyle, Path, Point, PointerEventKind, Stroke, StrokeCap, StrokeJoin,
};
use cranpose_xr::{
    GemGlow, HologramStage, MovePolicy, Pose, ResizeLimits, ResizePolicy, Sharpening,
    SpatialFrameEffect, SpatialGem, SpatialHologram, SpatialImage, SpatialMoveEventType,
    SpatialPanel, SubspaceModifier, SuperSamplingPattern, XrFrame, METERS_PER_DP,
};
use std::{cell::RefCell, rc::Rc};

/// Overlay lift in front of the display panel, in meters (6 mm).
const OVERLAY_LIFT_M: f32 = 0.006;
/// Toolbar lift in front of the display top edge, in meters (2.5 cm).
const BAR_LIFT_M: f32 = 0.025;
const BAR_WIDTH_DP: f32 = 430.0;
const BAR_HEIGHT_DP: f32 = 104.0;
/// Size of the under-display cutout pyramid in dp (~29 mm octahedron).
const CUTOUT_GEM_DP: f32 = 34.0;
/// Distance right of the center move sphere along the bottom display edge, in meters (9 cm).
const CUTOUT_GEM_GAP_X_M: f32 = 0.09;
/// Vertical drop below the display's bottom edge, aligned with Cranpose's bottom move sphere (4 cm).
const CUTOUT_GEM_BELOW_M: f32 = 0.04;
const CUTOUT_TIP_W_DP: f32 = 148.0;
const CUTOUT_TIP_H_DP: f32 = 34.0;
const CUTOUT_GEM_GREEN: Color = Color(0.25, 1.0, 0.42, 1.0);
const CUTOUT_GEM_ACTIVE: Color = Color(0.22, 0.96, 1.0, 1.0);
const SCRIM_COLOR: Color = Color(0.02, 0.04, 0.08, 0.28);
const FILL_COLOR: Color = Color(0.22, 0.88, 1.0, 0.22);
const STROKE_COLOR: Color = Color(0.35, 0.96, 1.0, 0.98);
const CLOSE_BG: Color = Color(0.10, 0.12, 0.16, 0.92);

/// Computes the world pose of the under-display cutout pyramid, aligned with the bottom move
/// sphere and shifted 9 cm to its right along the flat or curved bottom edge.
pub fn cutout_gem_pose(panel_pose: &Pose, panel_size_m: [f32; 2], curve_radius: Option<f32>) -> Pose {
    let u = (0.5 + CUTOUT_GEM_GAP_X_M / panel_size_m[0].max(0.25)).min(0.82);
    surface_point_pose(panel_pose, panel_size_m, [u, 1.0], curve_radius, 0.0)
        .then(&Pose::at([0.0, -CUTOUT_GEM_BELOW_M, 0.0]))
}

/// Resting, hover, and active color and glow for the under-display cutout pyramid.
pub fn cutout_gem_look(active: bool, hovered: bool, glass: Color) -> (Color, GemGlow) {
    if active {
        (CUTOUT_GEM_ACTIVE, GemGlow::Pulse)
    } else if hovered {
        (CUTOUT_GEM_GREEN, GemGlow::Steady)
    } else {
        (glass, GemGlow::Steady)
    }
}

/// Accessible cutout trigger sitting directly under a shown room display beside the bottom move
/// sphere. Renders as a 3D glowing pyramid (`SpatialGem`) in 3D mode (with a hover-only label pill)
/// or as a compact pill button in flat 2D mode.
#[composable]
pub fn CutoutGem(
    stream: u8,
    panel_pose: Pose,
    panel_size_m: [f32; 2],
    curve_radius: Option<f32>,
    active: bool,
    style: PanelStyle,
) {
    let slot = u32::from(stream.saturating_sub(cranvr_proto::message::DESKTOP_STREAM));
    let hover_id = hover::CUTOUT_GEM + (slot % 4);
    DisposableEffect(hover_id, move |_| DisposableEffectResult::new(move || hover::clear_panel(hover_id)));
    let gem_pose = cutout_gem_pose(&panel_pose, panel_size_m, curve_radius);
    let toggle = move || {
        if active {
            log::info!("under-display pyramid cancels cutout on display {}", slot + 1);
            cutouts().cancel_selecting();
        } else {
            log::info!("under-display pyramid starts cutout on display {}", slot + 1);
            cutouts().start_selecting(stream);
        }
    };
    let is_3d = style.is_3d();
    key(is_3d, move || {
        if is_3d {
            let colors = style.colors();
            let tip_hovered = rememberMutableStateOf(|| false);
            let gem_mod = SubspaceModifier::new()
                .size(CUTOUT_GEM_DP, CUTOUT_GEM_DP)
                .with_pose(gem_pose)
                .layer_priority(layer_rank::DISPLAY);
            SpatialHologram(gem_mod, true, colors, HologramStage::NONE, move || {
                let source = rememberMutableInteractionSource();
                let hovered = source.collectIsHoveredAsState().get();
                if tip_hovered.get_non_reactive() != hovered {
                    tip_hovered.set(hovered);
                }
                let (color, glow) = cutout_gem_look(active, hovered, colors.glass);
                SpatialGem(
                    toggle,
                    Modifier::empty().fill_max_size().then(hover::hover_modifier(hover_id)),
                    true,
                    color,
                    glow,
                    source,
                );
            });
            if tip_hovered.get() {
                let label = if active { "Cancel cut out" } else { "Cut out" };
                let tip_x = (CUTOUT_GEM_DP * 0.5 + 8.0 + CUTOUT_TIP_W_DP * 0.5) * METERS_PER_DP;
                let tip_pose = gem_pose.then(&Pose::at([tip_x, 0.0, 0.0]));
                let tip_mod = SubspaceModifier::new()
                    .size(CUTOUT_TIP_W_DP, CUTOUT_TIP_H_DP)
                    .with_pose(tip_pose)
                    .layer_priority(layer_rank::DISPLAY);
                SpatialPanel(tip_mod, move || {
                    Box(
                        Modifier::empty()
                            .fill_max_size()
                            .background(PANEL_COLOR)
                            .rounded_corners(CUTOUT_TIP_H_DP * 0.5)
                            .padding_symmetric(10.0, 4.0),
                        BoxSpec::default().content_alignment(Alignment::CENTER),
                        move || {
                            Text(label, Modifier::empty(), text_style(17.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                        },
                    );
                });
            }
        } else {
            let flat_mod = SubspaceModifier::new()
                .size(112.0, 36.0)
                .with_pose(gem_pose)
                .layer_priority(layer_rank::DISPLAY);
            SpatialPanel(flat_mod, move || {
                let color = if active { STOP_COLOR } else { KEY_COLOR };
                let label = if active { "Cancel" } else { "Cut out" };
                Button(
                    Modifier::empty()
                        .fill_max_size()
                        .then(hover::hover_modifier(hover_id))
                        .background(color)
                        .rounded_corners(18.0),
                    ButtonSpec::default(),
                    toggle,
                    move || {
                        Text(label, Modifier::empty(), text_style(17.0, TEXT_COLOR, Some(FontWeight::BOLD)));
                    },
                );
            });
        }
    });
}

/// Interactive transparent cutout overlay on one flat or curved display panel.
/// Composes nothing when `active` is false.
#[composable]
pub fn CutoutOverlay(
    stream: u8,
    panel_pose: Pose,
    panel_size_m: [f32; 2],
    curve_radius: Option<f32>,
    active: bool,
    style: PanelStyle,
) {
    if !active {
        return;
    }
    let (overlay_width_m, inner_radius) = overlay_geometry(panel_size_m[0], curve_radius, OVERLAY_LIFT_M);
    let width_dp = (overlay_width_m / METERS_PER_DP).max(1.0);
    let height_dp = (panel_size_m[1] / METERS_PER_DP).max(1.0);
    let mode = rememberMutableStateOf(|| ShapeMode::Freehand);
    let preview = rememberMutableStateOf(|| Vec::<[f32; 2]>::new());
    let draft = remember(|| Rc::new(RefCell::new(SelectionDraft::default()))).with(Clone::clone);
    draft.borrow_mut().mode = mode.get();

    // Clear hover bits cleanly whenever the overlay leaves the composition.
    DisposableEffect(stream, move |_| {
        DisposableEffectResult::new(move || {
            hover::clear_panel(hover::CUTOUT_OVERLAY);
            hover::clear_panel(hover::CUTOUT_BAR);
        })
    });

    // Place the overlay 6 mm in front of the flat or curved display, matching its exact curvature.
    let overlay_pose = panel_pose.then(&Pose::at([0.0, 0.0, OVERLAY_LIFT_M]));
    let mut overlay_mod = SubspaceModifier::new()
        .size(width_dp, height_dp)
        .with_pose(overlay_pose)
        .layer_priority(layer_rank::DISPLAY);
    if let Some(inner_r) = inner_radius {
        overlay_mod = overlay_mod.curved(inner_r / METERS_PER_DP);
    }

    let live_geom = remember(|| Rc::new(RefCell::new((panel_pose, panel_size_m, [width_dp, height_dp], curve_radius)))).with(Clone::clone);
    *live_geom.borrow_mut() = (panel_pose, panel_size_m, [width_dp, height_dp], curve_radius);

    let drag_draft = draft.clone();
    let drag_geom = live_geom.clone();
    SpatialPanel(overlay_mod, move || {
        let drag_draft = drag_draft.clone();
        let drag_geom = drag_geom.clone();
        let points_now = preview.get();
        let input_mod = Modifier::empty()
            .fill_max_size()
            .pointer_input((hover::CUTOUT_OVERLAY, stream), move |scope| {
                let drag_draft = drag_draft.clone();
                let drag_geom = drag_geom.clone();
                async move {
                    scope
                        .await_pointer_event_scope(move |events| {
                            let drag_draft = drag_draft.clone();
                            let drag_geom = drag_geom.clone();
                            async move {
                                loop {
                                    let event = events.await_pointer_event().await;
                                    if let Some(hovered) = hover::hover_of(event.kind) {
                                        hover::set(hover::CUTOUT_OVERLAY, event.id.0, hovered);
                                    }
                                    let (_, _, [w, h], _) = *drag_geom.borrow();
                                    let uv = [event.position.x / w, event.position.y / h];
                                    match event.kind {
                                        PointerEventKind::Down => {
                                            let mut d = drag_draft.borrow_mut();
                                            d.begin(uv);
                                            preview.set(d.preview_polygon());
                                        }
                                        PointerEventKind::Move => {
                                            let mut d = drag_draft.borrow_mut();
                                            if d.drawing {
                                                d.drag(uv);
                                                preview.set(d.preview_polygon());
                                            }
                                        }
                                        PointerEventKind::Up | PointerEventKind::Exit => {
                                            let finished = drag_draft.borrow_mut().finish();
                                            preview.set(Vec::new());
                                            if let Some(selection) = finished {
                                                let (pose, size_m, _, radius) = *drag_geom.borrow();
                                                let (spawn_pose, spawn_width) =
                                                    spawn_pose_and_width(&pose, size_m, radius, selection.bounds_uv);
                                                let req = cutouts().prepare_request(stream, selection, spawn_pose, spawn_width);
                                                displays().request_cutout(req);
                                            }
                                        }
                                        PointerEventKind::Cancel => {
                                            drag_draft.borrow_mut().reset_stroke();
                                            preview.set(Vec::new());
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        })
                        .await
                }
            })
            .draw_behind(move |scope| {
                let sz = scope.size();
                scope.draw_rect(Brush::solid(SCRIM_COLOR));
                if points_now.len() >= 2 {
                    let mut path = Path::new();
                    let first = Point::new(points_now[0][0] * sz.width, points_now[0][1] * sz.height);
                    path.move_to(first);
                    for &[u, v] in &points_now[1..] {
                        path.line_to(Point::new(u * sz.width, v * sz.height));
                    }
                    if points_now.len() >= 3 {
                        path.close();
                        scope.draw_path(&path, Brush::solid(FILL_COLOR), DrawStyle::Fill);
                    }
                    scope.draw_path(
                        &path,
                        Brush::solid(STROKE_COLOR),
                        DrawStyle::Stroke(Stroke { width: 4.0, cap: StrokeCap::Round, join: StrokeJoin::Round }),
                    );
                }
            });
        Box(input_mod, BoxSpec::default(), || {});
    });

    // Floating compact tool bar positioned right above the top-center of the display.
    let bar_anchor = surface_point_pose(&panel_pose, panel_size_m, [0.5, 0.0], curve_radius, BAR_LIFT_M);
    let bar_pose = bar_anchor.then(&Pose::at([0.0, BAR_HEIGHT_DP * METERS_PER_DP * 0.55, 0.0]));
    let bar_mod = SubspaceModifier::new()
        .size(BAR_WIDTH_DP, BAR_HEIGHT_DP)
        .with_pose(bar_pose)
        .layer_priority(layer_rank::DISPLAY);
    let current_mode = mode.get();
    let clear_draft = draft;
    let colors = style.is_3d().then(|| style.colors());
    key(colors.is_some(), move || {
        let clear_draft = clear_draft.clone();
        if let Some(colors) = colors {
            SpatialHologram(bar_mod.clone(), true, colors, HologramStage::NONE, move || {
                CutoutToolbarBody(current_mode, clear_draft.clone(), preview, mode, Some(colors));
            });
        } else {
            SpatialPanel(bar_mod.clone(), move || {
                CutoutToolbarBody(current_mode, clear_draft.clone(), preview, mode, None);
            });
        }
    });
}

#[composable]
fn CutoutToolbarBody(
    current_mode: ShapeMode,
    draft: Rc<RefCell<SelectionDraft>>,
    preview: MutableState<Vec<[f32; 2]>>,
    mode: MutableState<ShapeMode>,
    hologram: Option<cranpose_xr::HologramColors>,
) {
    let hovered = hover::hover_modifier(hover::CUTOUT_BAR);
    let container = match hologram {
        Some(_) => Modifier::empty().fill_max_size().then(hovered).padding(12.0),
        None => Modifier::empty().fill_max_size().then(hovered).background(PANEL_COLOR).rounded_corners(18.0).padding(12.0),
    };
    let hint = match current_mode {
        ShapeMode::Freehand => "Hold trigger and draw any shape on the screen",
        ShapeMode::Rectangle => "Hold trigger and drag a rectangle on the screen",
    };
    Column(container, ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(8.0)), move || {
        if hologram.is_some() {
            // Dark glass backing keeps the hint readable above a bright Mac display.
            Label(Words { backed: true }, hint.into(), text_style(17.0, TEXT_COLOR, None));
        } else {
            Text(hint, Modifier::empty().fill_max_width(), text_style(17.0, TEXT_COLOR, None));
        }
        let row_draft = draft.clone();
        Row(
            Modifier::empty().fill_max_width().height(46.0),
            RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(8.0)),
            move || {
                for (label, target_mode) in [("Freehand", ShapeMode::Freehand), ("Rectangle", ShapeMode::Rectangle)] {
                    let selected = current_mode == target_mode;
                    let d = row_draft.clone();
                    CutoutToolbarButton(
                        label,
                        Modifier::empty().weight(1.0).fill_max_height(),
                        if selected { ToolbarTone::Selected } else { ToolbarTone::Normal },
                        hologram,
                        move || {
                            d.borrow_mut().reset_stroke();
                            preview.set(Vec::new());
                            mode.set(target_mode);
                        },
                    );
                }
                let d_cancel = row_draft.clone();
                CutoutToolbarButton(
                    "Cancel",
                    Modifier::empty().width(102.0).fill_max_height(),
                    ToolbarTone::Danger,
                    hologram,
                    move || {
                        d_cancel.borrow_mut().reset_stroke();
                        preview.set(Vec::new());
                        cutouts().cancel_selecting();
                    },
                );
            },
        );
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolbarTone {
    Normal,
    Selected,
    Danger,
}

#[composable]
fn CutoutToolbarButton(
    label: &'static str,
    modifier: Modifier,
    tone: ToolbarTone,
    hologram: Option<cranpose_xr::HologramColors>,
    on_click: impl Fn() + 'static,
) {
    if let Some(colors) = hologram {
        let color = match tone {
            ToolbarTone::Normal => colors.glass,
            ToolbarTone::Selected => colors.chosen,
            ToolbarTone::Danger => KEY_DANGER,
        };
        GlassButton(label.into(), modifier, color, 19.0, on_click);
    } else {
        let color = match tone {
            ToolbarTone::Normal => KEY_COLOR,
            ToolbarTone::Selected => ACCENT_COLOR,
            ToolbarTone::Danger => STOP_COLOR,
        };
        Button(modifier.background(color).rounded_corners(12.0), ButtonSpec::default(), on_click, move || {
            Text(label, Modifier::empty(), text_style(19.0, TEXT_COLOR, Some(FontWeight::BOLD)));
        });
    }
}

/// One floating transparent cutout screenshot placed anywhere in the VR room.
/// Renders the masked free-style bitmap at native resolution via a static OpenXR swapchain
/// (`SpatialImage` with `Sharpening::Normal`), with a hover-only close button at its top-right corner.
#[composable]
pub fn CutoutPiecePanel(piece_id: u32) {
    let Some(piece) = cutouts().piece(piece_id) else {
        return;
    };
    if !piece.visible {
        return;
    }
    let init_pose = piece.initial_pose;
    let init_width = piece.initial_width;
    let pose = rememberMutableStateOf(move || init_pose);
    let width = rememberMutableStateOf(move || init_width);
    let carrying = rememberMutableStateOf(|| false);
    let hovered_local = rememberMutableStateOf(|| false);
    let close_hovered = rememberMutableStateOf(|| false);

    let hover_id = hover::CUTOUT_PIECE + (piece_id % 8);
    let close_hover_id = hover::CUTOUT_CLOSE + (piece_id % 8);
    DisposableEffect((hover_id, close_hover_id), move |_| {
        DisposableEffectResult::new(move || {
            hover::clear_panel(hover_id);
            hover::clear_panel(close_hover_id);
        })
    });

    // Thumbstick left/right resizes the cutout while carrying, matching displays and lifted windows.
    SpatialFrameEffect(move |frame: &XrFrame| {
        if carrying.get_non_reactive() {
            let lean = stick_lean(frame, 0);
            let before = width.get_non_reactive();
            let after = (before * (lean * RESIZE_SPEED * frame.period.as_secs_f32().clamp(0.0, 0.1)).exp())
                .clamp(CUTOUT_WIDTH_RANGE[0], CUTOUT_WIDTH_RANGE[1]);
            if after != before {
                width.set(after);
            }
        }
    });

    let aspect = piece.aspect;
    let [w_dp, h_dp] = surface_size(width.get(), aspect);
    let [smallest, largest] = CUTOUT_WIDTH_RANGE.map(|w| surface_size(w, aspect));
    let limits = ResizeLimits::new()
        .minimum_size(smallest[0], smallest[1])
        .maximum_size(largest[0], largest[1])
        .maintain_aspect_ratio(true);
    let resize = ResizePolicy::custom(move |event| {
        width.set((event.size[0] * METERS_PER_DP).clamp(CUTOUT_WIDTH_RANGE[0], CUTOUT_WIDTH_RANGE[1]));
    });
    let modifier = SubspaceModifier::new()
        .size(w_dp, h_dp)
        .resizable_with(limits, resize)
        .with_pose(pose.get_non_reactive())
        .movable_with(MovePolicy::system(move |event| {
            let ended = event.event_type == SpatialMoveEventType::End;
            carrying.set(!ended);
            pose.set(event.pose);
        }))
        .layer_priority(layer_rank::TEXT);

    SpatialImage(
        piece.bitmap,
        modifier,
        SuperSamplingPattern::None,
        Sharpening::Normal,
        move |scope| {
            scope.on_pointer_event(move |event| {
                if let Some(hovered) = hover::hover_of(event.kind) {
                    hover::set(hover_id, event.id.0, hovered);
                    let any_hovered = hover::is_panel_hovered(hover_id);
                    if hovered_local.get_non_reactive() != any_hovered {
                        hovered_local.set(any_hovered);
                    }
                }
            });
        },
    );

    let show_close = (hovered_local.get() || close_hovered.get()) && !carrying.get();
    if show_close {
        let close_dp = 38.0_f32.min(h_dp * 0.45).max(24.0);
        let half_close_m = close_dp * 0.5 * METERS_PER_DP;
        let margin_m = 0.006;
        let close_x = (w_dp * 0.5 * METERS_PER_DP - half_close_m - margin_m).max(0.0);
        let close_y = (h_dp * 0.5 * METERS_PER_DP - half_close_m - margin_m).max(0.0);
        let close_pose = pose.get().then(&Pose::at([close_x, close_y, 0.005]));
        let close_mod = SubspaceModifier::new()
            .size(close_dp, close_dp)
            .with_pose(close_pose)
            .layer_priority(layer_rank::TEXT);
        SpatialPanel(close_mod, move || {
            let track_mod = Modifier::empty()
                .fill_max_size()
                .pointer_input((close_hover_id, piece_id), move |scope| async move {
                    scope
                        .await_pointer_event_scope(move |events| async move {
                            loop {
                                let event = events.await_pointer_event().await;
                                if let Some(hovered) = hover::hover_of(event.kind) {
                                    hover::set(close_hover_id, event.id.0, hovered);
                                    let any = hover::is_panel_hovered(close_hover_id);
                                    if close_hovered.get_non_reactive() != any {
                                        close_hovered.set(any);
                                    }
                                }
                            }
                        })
                        .await
                });
            Box(track_mod, BoxSpec::default(), move || {
                Button(
                    Modifier::empty()
                        .fill_max_size()
                        .background(CLOSE_BG)
                        .rounded_corners(close_dp * 0.5),
                    ButtonSpec::default(),
                    move || cutouts().remove(piece_id),
                    move || {
                        Text("X", Modifier::empty(), text_style((close_dp * 0.52).max(12.0), TEXT_COLOR, Some(FontWeight::BOLD)));
                    },
                );
            });
        });
    }
}

#[cfg(test)]
#[path = "tests/cutout_panel.rs"]
mod tests;
