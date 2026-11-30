//! Spatial UI for free-style screen cutout selection and floating transparent screenshot pieces.
//!
//! - [`CutoutOverlay`] floats 6 mm in front of a flat or curved display panel only while cutout
//!   mode is active on that display (0 layers and 0 work otherwise). Dragging with the trigger or
//!   hand pinch traces any free-style shape (or a rectangle) without forwarding clicks to the Mac.
//! - [`CutoutPiecePanel`] renders each cut-out screenshot on a frameless transparent
//!   [`SpatialPanel`], movable anywhere in 6-DoF VR space, resizable by corner handle or
//!   thumbstick while carrying, and removable on hover or from the hand menu.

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
    HologramStage, MovePolicy, Pose, ResizeLimits, ResizePolicy, SpatialFrameEffect, SpatialHologram,
    SpatialMoveEventType, SpatialPanel, SubspaceModifier, XrFrame, METERS_PER_DP,
};
use std::{cell::RefCell, rc::Rc};

/// Overlay lift in front of the display panel, in meters (6 mm).
const OVERLAY_LIFT_M: f32 = 0.006;
/// Toolbar lift in front of the display top edge, in meters (2.5 cm).
const BAR_LIFT_M: f32 = 0.025;
const BAR_WIDTH_DP: f32 = 430.0;
const BAR_HEIGHT_DP: f32 = 104.0;
const SCRIM_COLOR: Color = Color(0.02, 0.04, 0.08, 0.28);
const FILL_COLOR: Color = Color(0.22, 0.88, 1.0, 0.22);
const STROKE_COLOR: Color = Color(0.35, 0.96, 1.0, 0.98);
const CLOSE_BG: Color = Color(0.10, 0.12, 0.16, 0.88);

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
/// Renders only the masked free-style image with no opaque frame; hovering reveals a small close button.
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

    let hover_id = hover::CUTOUT_PIECE + (piece_id % 8);
    DisposableEffect(hover_id, move |_| DisposableEffectResult::new(move || hover::clear_panel(hover_id)));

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

    let bitmap = piece.bitmap;
    let show_close = hovered_local.get();
    let close_dp = 38.0_f32.min(h_dp * 0.45).max(20.0);
    SpatialPanel(modifier, move || {
        let bitmap = bitmap.clone();
        let root_mod = Modifier::empty()
            .fill_max_size()
            .pointer_input((hover_id, piece_id), move |scope| async move {
                scope
                    .await_pointer_event_scope(move |events| async move {
                        loop {
                            let event = events.await_pointer_event().await;
                            if let Some(hovered) = hover::hover_of(event.kind) {
                                hover::set(hover_id, event.id.0, hovered);
                                let any_hovered = hover::is_panel_hovered(hover_id);
                                if hovered_local.get_non_reactive() != any_hovered {
                                    hovered_local.set(any_hovered);
                                }
                            }
                        }
                    })
                    .await
            })
            .draw_behind(move |scope| {
                scope.draw_image(bitmap.clone());
            });
        Box(root_mod, BoxSpec::default().content_alignment(Alignment::TOP_END), move || {
            if show_close {
                Button(
                    Modifier::empty()
                        .padding(6.0)
                        .size(Size::new(close_dp, close_dp))
                        .background(CLOSE_BG)
                        .rounded_corners(close_dp * 0.5),
                    ButtonSpec::default(),
                    move || cutouts().remove(piece_id),
                    move || {
                        Text("X", Modifier::empty(), text_style((close_dp * 0.52).max(12.0), TEXT_COLOR, Some(FontWeight::BOLD)));
                    },
                );
            }
        });
    });
}
