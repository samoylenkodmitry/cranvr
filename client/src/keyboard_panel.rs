//! Movable keyboard panel for typing into Mac windows from the headset.
//!
//! Built from plain Cranpose composables in a `SpatialPanel`. It is composed only while
//! `PanelId::Keyboard` is shown, so it uses no compositor layer and no frame work when hidden.

use crate::{
    hover,
    hub::hub,
    mac_keyboard::{KeyOutput, KeyRole, KeySpec, KeyboardState, Sticky},
    panel_layout::{layer_rank, Layout, PanelId},
    place,
    ui::{text_style, ACCENT_COLOR, FIELD_COLOR, GOOD_COLOR, KEY_COLOR, PANEL_COLOR, STOP_COLOR, TEXT_COLOR},
};
use cranpose::prelude::*;
use cranpose::text::FontWeight;
use cranpose_xr::{Pose, SpatialPanel, SubspaceModifier};
use std::rc::Rc;

/// Default keyboard size in dp (a millimeter each in the room). The user can resize it.
pub(crate) const KEYBOARD_SIZE: [f32; 2] = [820.0, 340.0];
/// Default offset relative to the room subspace origin (1 m ahead of eyes): 62 cm ahead, 34 cm
/// below eye level, tilted up toward the viewer like a desk keyboard.
const START_OFFSET: [f32; 3] = [0.0, -340.0, 380.0];
const START_TILT_DEGREES: f32 = 28.0;
const PANEL_PADDING: f32 = 16.0;
const KEY_GAP: f32 = 8.0;
const KEY_RADIUS: f32 = 10.0;

fn default_pose() -> Pose {
    SubspaceModifier::new()
        .offset(START_OFFSET[0], START_OFFSET[1], START_OFFSET[2])
        .rotate(-START_TILT_DEGREES, 0.0, 0.0)
        .pose()
}

fn key_fill(state: &KeyboardState, spec: &KeySpec) -> Color {
    match spec {
        KeySpec::Modifier { kind, .. } => match state.modifiers.get(*kind) {
            Sticky::Off => KEY_COLOR,
            Sticky::Once => ACCENT_COLOR,
            Sticky::Locked => GOOD_COLOR,
        },
        KeySpec::Special { role: KeyRole::Primary, .. } => ACCENT_COLOR,
        KeySpec::Hide { .. } => STOP_COLOR,
        _ => KEY_COLOR,
    }
}

#[derive(Clone)]
pub(crate) struct KeySink(pub(crate) Rc<dyn Fn(KeyOutput)>);

impl PartialEq for KeySink {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// Center of key `(row, col)` in dp relative to the top-left corner of a `KeyboardBody` of `size`.
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
pub(crate) fn key_center(rows: [&[KeySpec]; 5], row: usize, col: usize, size: [f32; 2]) -> Option<[f32; 2]> {
    let specs = *rows.get(row)?;
    let target = specs.get(col)?;
    let inner_w = size[0] - 2.0 * PANEL_PADDING;
    let inner_h = size[1] - 2.0 * PANEL_PADDING;
    let row_count = rows.len() as f32;
    let row_h = (inner_h - (row_count - 1.0) * KEY_GAP) / row_count;
    let y = PANEL_PADDING + row as f32 * (row_h + KEY_GAP) + row_h / 2.0;

    let total_weight: f32 = specs.iter().map(|spec| spec.weight()).sum();
    let total_gaps = (specs.len().saturating_sub(1)) as f32 * KEY_GAP;
    let usable_w = inner_w - total_gaps;
    let before_weight: f32 = specs[..col].iter().map(|spec| spec.weight()).sum();
    let x = PANEL_PADDING
        + col as f32 * KEY_GAP
        + usable_w * (before_weight + target.weight() / 2.0) / total_weight;
    Some([x, y])
}

/// Single-line rounded preview box shared by headset field editors (console fields and connect
/// panel address entry).
#[composable]
pub(crate) fn FieldPreview(text: String, modifier: Modifier) {
    Box(
        modifier.background(FIELD_COLOR).rounded_corners(14.0).padding_symmetric(16.0, 10.0),
        BoxSpec::default().content_alignment(Alignment::CENTER_START),
        move || {
            Text(text.clone(), Modifier::empty(), text_style(26.0, TEXT_COLOR, None));
        },
    );
}

/// The headset's movable Mac keyboard panel. Composed only while `PanelId::Keyboard` is shown.
#[composable]
pub fn KeyboardPanel(layout: MutableState<Layout>) {
    let pose = remember(|| place::start_pose("keyboard", default_pose())).with(|pose| *pose);
    let size = rememberMutableStateOf(|| place::start_size("keyboard", KEYBOARD_SIZE));
    let modifier = place::resizable("keyboard", size, KEYBOARD_SIZE).layer_priority(layer_rank::TEXT);
    let sink = remember(move || {
        KeySink(Rc::new(move |output| match output {
            KeyOutput::Text(text) => hub().send_key_text(text),
            KeyOutput::Key { code, modifiers } => hub().send_key(code, modifiers),
            KeyOutput::Hide => {
                let mut next_layout = layout.get_non_reactive();
                next_layout.set_shown(PanelId::Keyboard, false);
                layout.set(next_layout);
            }
        }))
    })
    .with(Clone::clone);
    SpatialPanel(place::movable("keyboard", modifier, pose, |_| {}), move || {
        let hovered = hover::hover_modifier(hover::KEYBOARD);
        KeyboardBody(Modifier::empty().fill_max_size().then(hovered), sink.clone());
    });
}

#[composable]
pub(crate) fn KeyboardBody(modifier: Modifier, on_output: KeySink) {
    let state = rememberMutableStateOf(KeyboardState::default);
    let current = state.get();
    let rows = current.rows();
    Column(
        modifier.background(PANEL_COLOR).rounded_corners(20.0).padding(PANEL_PADDING),
        ColumnSpec::default().vertical_arrangement(LinearArrangement::spaced_by(KEY_GAP)),
        move || {
            for row in rows {
                let current = current.clone();
                let on_output = on_output.clone();
                Row(
                    Modifier::empty().fill_max_width().weight(1.0),
                    RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(KEY_GAP)),
                    move || {
                        for spec in row {
                            KeyButton(*spec, &current, state, on_output.clone());
                        }
                    },
                );
            }
        },
    );
}

#[composable]
fn KeyButton(spec: KeySpec, current: &KeyboardState, state: MutableState<KeyboardState>, on_output: KeySink) {
    let label = current.label(&spec);
    let fill = key_fill(current, &spec);
    let font_size = if label.chars().count() > 2 { 19.0 } else { 24.0 };
    Button(
        Modifier::empty()
            .weight(spec.weight())
            .fill_max_height()
            .background(fill)
            .rounded_corners(KEY_RADIUS),
        ButtonSpec::default(),
        move || {
            let mut next = state.get_non_reactive();
            let output = next.press(spec);
            state.set(next);
            if let Some(output) = output {
                (on_output.0)(output);
            }
        },
        move || {
            Text(label, Modifier::empty(), text_style(font_size, TEXT_COLOR, Some(FontWeight::BOLD)));
        },
    );
}

#[cfg(test)]
#[path = "tests/keyboard_panel.rs"]
mod tests;
