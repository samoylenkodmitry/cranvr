//! The gems on the left hand: one records what the headset shows, and one right beside it takes a
//! headset screenshot (see app/src/recorder.rs). Each is a 3D rhombus of glowing glass, an
//! octahedron 25 mm across, a few centimeters above the back of the left controller or left hand
//! (Cranpose's `SpatialGem`).
//!
//! Recorder gem colors:
//! - the theme's glass (blue in cyan, violet in amber) while nothing points at it;
//! - green while hovered: a press starts a recording;
//! - red with a slow pulse while a recording runs: a press stops it;
//! - dim while blocked, such as with no USB cable.
//!
//! Screenshot gem colors:
//! - amber-gold (in cyan theme) or ice-cyan (in amber theme) while idle, contrasting with the
//!   recorder gem so both are unmistakable at a glance;
//! - green while hovered: a press takes a headset screenshot and pulls it to `~/Pictures/cranvr/`;
//! - pulsing bright ice-white while capturing and pulling;
//! - dim while blocked.
//!
//! A line to the left of the pair shows Mac notes for 3 s ("Saved: NAME", errors, or blocked
//! reasons), or a hover label ("Record" / "Stop recording" / "Screenshot") while a pointer rests on
//! either gem with no active status note. Both gems show in games too, as the hand menu ball does,
//! and hide only while neither the left controller nor the left hand is tracked (or when
//! `record_gem=false` forces them off for benchmarks).

use crate::{
    capture_frame::{should_show_viewfinder, CaptureFrame, CaptureTarget},
    console::Theme,
    hand_menu::{self, HandState},
    hologram_ui, hover,
    hub::hub,
    panel_layout::layer_rank,
    ui::{text_style, PANEL_COLOR, TEXT_COLOR},
};
use crate::launch;
use cranpose::prelude::*;
use cranpose_xr::{local_spatial_capabilities, FollowMode, FollowTarget, FollowingSubspace, GemGlow, Hand, HandJointType, HologramStage, SpatialGem, SpatialHologram, SpatialPanel, SubspaceModifier, TrackedDimensions};
use cranvr_proto::message::{Recording, Screenshot};
use std::time::Duration;

/// The side of each gem's place in dp, a millimeter each: the gem is 86% of it, 25 mm across
pub const GEM: f32 = 30.0;
/// The recorder gem's middle in the left controller's frame (its grip, turned as its aim): 5.5 cm
/// out to the left of the hand, 5 cm above the grip and 1.5 cm toward the face, clear of the ball
/// 11 cm above the grip
pub const ON_CONTROLLER: [f32; 3] = [-55.0, 50.0, 15.0];
/// Horizontal gap between the screenshoter gem and recorder gem inside their shared hologram row.
const SHOT_GAP: f32 = 12.0;
/// Horizontal offset from the recorder gem to the screenshoter gem beside it, in dp (4.2 cm center
/// to center = 1.7 cm clear gap between the two 2.5 cm pyramids).
pub const SHOT_OFFSET_X: f32 = -(GEM + SHOT_GAP);
/// The gem's middle above the back of the left hand, in dp along the palm joint's +y
const ABOVE_HAND: f32 = 45.0;
/// How long a line beside the gems shows
const NOTE_TIME: Duration = Duration::from_secs(3);
/// How long a ray must rest on a gem before its hover label panel mounts, so fast swings across
/// the left wrist during a game do not create and destroy an OpenXR panel swapchain.
const HOVER_LABEL_DELAY: Duration = Duration::from_millis(250);
/// How long the framing viewfinder stays hidden after pressing a capture gem so the border is
/// unmounted well before the host or headset snaps a photo or starts recording.
const CAPTURE_HIDE_COOLDOWN: Duration = Duration::from_millis(2500);
/// How often the gems look at the Mac's state
const POLL: Duration = Duration::from_millis(250);

/// What a press says while the link that ran a recording is gone
pub const LINK_LOST: &str = "No link to the Mac: the headset records on, and the Mac saves the recording when the link is back";

const GREEN: Color = Color(0.25, 1.0, 0.42, 1.0);
const RED: Color = Color(1.0, 0.16, 0.12, 1.0);
/// Warm amber-gold for the screenshot gem in cyan theme, contrasting cleanly with cyan glass
pub const SHOT_CYAN_THEME: Color = Color(1.0, 0.78, 0.24, 1.0);
/// Bright ice-cyan for the screenshot gem in amber theme, contrasting cleanly with violet/amber glass
pub const SHOT_AMBER_THEME: Color = Color(0.28, 0.90, 1.0, 1.0);
/// Bright pulsing ice-white while the headset captures and sends a screenshot
pub const SHOT_CAPTURING: Color = Color(0.76, 0.96, 1.0, 1.0);
/// The share of the idle light of a gem that cannot run now. The gem's core still clips to white,
/// so the gem as a whole shows about half as bright as the idle gem.
const DIM: f32 = 0.2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoverGem {
    Screenshot,
    Record,
}

/// What the gems ride on
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Anchor {
    Controller,
    Hand,
    /// In front of the head, where a left hand holds the ball, for a headset on a desk
    /// (`hand_anchor=view`)
    View,
}

/// What a gem shows now: its color and whether its glow pulses
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub color: Color,
    pub glow: GemGlow,
}

/// The recorder gem's look for the Mac's state, the hover and the theme's glass.
pub fn look(recording: Option<&Recording>, hovered: bool, glass: Color) -> Look {
    match recording {
        Some(state) if state.running => Look { color: RED, glow: GemGlow::Pulse },
        Some(state) if state.blocked.is_none() && hovered => Look { color: GREEN, glow: GemGlow::Steady },
        Some(state) if state.blocked.is_none() => Look { color: glass, glow: GemGlow::Steady },
        _ => Look { color: Color(glass.0 * DIM, glass.1 * DIM, glass.2 * DIM, 1.0), glow: GemGlow::Steady },
    }
}

/// Resting color of the screenshoter gem, chosen to contrast with the recorder gem in each theme.
pub fn screenshot_idle_color(theme: Theme) -> Color {
    match theme {
        Theme::Cyan => SHOT_CYAN_THEME,
        Theme::Amber => SHOT_AMBER_THEME,
    }
}

/// The screenshoter gem's look for the Mac's state, hover and resting color.
pub fn screenshot_look(screenshot: Option<&Screenshot>, hovered: bool, idle: Color) -> Look {
    match screenshot {
        Some(state) if state.capturing => Look { color: SHOT_CAPTURING, glow: GemGlow::Pulse },
        Some(state) if state.blocked.is_none() && hovered => Look { color: GREEN, glow: GemGlow::Steady },
        Some(state) if state.blocked.is_none() => Look { color: idle, glow: GemGlow::Steady },
        _ => Look { color: Color(idle.0 * DIM, idle.1 * DIM, idle.2 * DIM, 1.0), glow: GemGlow::Steady },
    }
}

/// Why a press cannot start or stop a recording now, or `None` while it can. The Mac sends no reason
/// with a recording that runs: such a reason comes from `state`, a recording whose link ended.
pub fn blocked(recording: Option<&Recording>) -> Option<String> {
    match recording {
        None => Some("Connect to the Mac to record".into()),
        Some(state) => state.blocked.clone(),
    }
}

/// Why a press cannot take a headset screenshot now, or `None` while it can.
pub fn screenshot_blocked(screenshot: Option<&Screenshot>) -> Option<String> {
    match screenshot {
        None => Some("Connect to the Mac for screenshots".into()),
        Some(state) => state.blocked.clone(),
    }
}

/// The state that the recorder gem shows: the Mac's, or a recording that ran when its link ended,
/// which the headset's recorder goes on with.
pub fn gem_state() -> Option<Recording> {
    hub().recording().or_else(|| hub().recording_lost().then(|| Recording { running: true, blocked: Some(LINK_LOST.into()), ..Default::default() }))
}

/// Whether the hand gems compose their 3D holograms and note panel. They show both outside and
/// inside games unless the `record_gem` launch extra explicitly forces them off.
pub fn should_show(forced: Option<bool>) -> bool {
    forced.unwrap_or(true)
}

/// The recorder and screenshoter gems and their shared line, on the left controller or the left
/// hand while one is tracked.
#[composable]
pub fn RecordGem(state: HandState, theme: Theme) {
    if !local_spatial_capabilities().current().is_spatial_ui_enabled() {
        return;
    }
    // A launch may force the gems off, for a measure of what they cost
    if !should_show(launch::args().boolean("record_gem")) {
        return;
    }
    let anchor = if launch::args().string("hand_anchor") == Some("view") {
        Some(Anchor::View)
    } else if state.present.get()[0] {
        Some(Anchor::Controller)
    } else if state.left_hand.get() {
        Some(Anchor::Hand)
    } else {
        None
    };
    let Some(anchor) = anchor else { return };
    let recording = rememberMutableStateOf(gem_state);
    let screenshot = rememberMutableStateOf(|| hub().screenshot());
    LaunchedEffect((), async move |_| {
        let mut seen = hub().recording_changes();
        let mut seen_shot = hub().screenshot_changes();
        loop {
            delay(POLL).await;
            let now = hub().recording_changes();
            if now != seen {
                seen = now;
                recording.set(gem_state());
            }
            let now_shot = hub().screenshot_changes();
            if now_shot != seen_shot {
                seen_shot = now_shot;
                screenshot.set(hub().screenshot());
            }
        }
    });
    // The line beside the gems: its words and a count that names each new line
    let note = rememberMutableStateOf(|| None::<(String, u32)>);
    let rec_hovered = rememberMutableStateOf(|| false);
    let shot_hovered = rememberMutableStateOf(|| false);
    // Debounced hover target for the tooltip panel so a brief swing graze mounts no panel
    let label_gem = rememberMutableStateOf(|| None::<HoverGem>);
    // Non-zero sequence hides the framing viewfinder immediately after a capture press
    let suppress_frame = rememberMutableStateOf(|| 0u32);
    let hovered_gem = if shot_hovered.get() {
        Some(HoverGem::Screenshot)
    } else if rec_hovered.get() {
        Some(HoverGem::Record)
    } else {
        None
    };
    LaunchedEffect(hovered_gem, async move |_| {
        match hovered_gem {
            Some(gem) => {
                delay(HOVER_LABEL_DELAY).await;
                label_gem.set(Some(gem));
            }
            None => label_gem.set(None),
        }
    });
    let suppress_seq = suppress_frame.get();
    LaunchedEffect(suppress_seq, async move |_| {
        if suppress_seq == 0 {
            return;
        }
        delay(CAPTURE_HIDE_COOLDOWN).await;
        if suppress_frame.get_non_reactive() == suppress_seq {
            suppress_frame.set(0);
        }
    });
    // A new note of the Mac shows. The note that was there when the gems came into view does not.
    let mac_note = recording.get().filter(|state| state.note.is_some()).map(|state| state.note_id);
    let first_note = remember(|| mac_note).with(|first| *first);
    LaunchedEffect(mac_note, async move |_| {
        if mac_note != first_note {
            if let Some(text) = recording.get_non_reactive().and_then(|state| state.note) {
                show(note, text);
            }
        }
    });
    let mac_shot_note = screenshot.get().filter(|state| state.note.is_some()).map(|state| state.note_id);
    let first_shot_note = remember(|| mac_shot_note).with(|first| *first);
    LaunchedEffect(mac_shot_note, async move |_| {
        if mac_shot_note != first_shot_note {
            if let Some(text) = screenshot.get_non_reactive().and_then(|state| state.note) {
                show(note, text);
            }
        }
    });
    let running = recording.get().is_some_and(|state| state.running);
    let capturing = screenshot.get().is_some_and(|state| state.capturing);
    // A note of a press ("Starting...") ends when the Mac's recording state changes
    LaunchedEffect(running, async move |_| {
        if note.get_non_reactive().is_some_and(|(text, _)| text == "Starting..." || text == "Stopping...") {
            note.set(None);
        }
    });
    // A screenshot capture note ends when capture finishes without a replacement note
    LaunchedEffect(capturing, async move |_| {
        if !capturing && note.get_non_reactive().is_some_and(|(text, _)| text == "Capturing...") {
            note.set(None);
        }
    });
    let shown = note.get();
    LaunchedEffect(shown.as_ref().map(|(_, id)| *id), async move |_| {
        if let Some((_, id)) = note.get_non_reactive() {
            delay(NOTE_TIME).await;
            if note.get_non_reactive().is_some_and(|(_, now)| now == id) {
                note.set(None);
            }
        }
    });
    let glass = hologram_ui::colors(theme).glass;
    let shot_idle = screenshot_idle_color(theme);
    let hovered_label = label_gem.get();
    let framing = hovered_label.map_or(
        crate::capture_frame::CaptureFraming::Widescreen16x9,
        |_| hub().capture_framing(),
    );
    let hovered_target = hovered_label.map(|gem| match gem {
        HoverGem::Screenshot => CaptureTarget::Screenshot,
        HoverGem::Record => CaptureTarget::Record,
    });
    let viewfinder_target = should_show_viewfinder(
        hovered_target,
        suppress_seq != 0,
        capturing,
        running,
        screenshot_blocked(screenshot.get().as_ref()).is_some(),
        blocked(recording.get().as_ref()).is_some(),
    );
    CaptureFrame(viewfinder_target, framing, theme);
    key(anchor, move || {
        let (target, at, turn) = place(anchor);
        let shot_at = [at[0] + SHOT_OFFSET_X, at[1], at[2]];
        // Share one SpatialHologram row for both gems so the pair costs zero extra OpenXR layers,
        // centered so the right-hand recorder gem stays at `at` and the screenshot gem sits at `shot_at`.
        let pair_width = GEM * 2.0 + SHOT_GAP;
        let pair_x = at[0] + SHOT_OFFSET_X * 0.5;
        FollowingSubspace(target, move || {
            let modifier = SubspaceModifier::new()
                .size(pair_width, GEM)
                .offset(pair_x, at[1], at[2])
                .rotate(turn, 0.0, 0.0)
                .layer_priority(layer_rank::HAND_MENU);
            SpatialHologram(modifier, true, hologram_ui::colors(theme), HologramStage::NONE, move || {
                Row(
                    Modifier::empty().fill_max_size(),
                    RowSpec::default().horizontal_arrangement(LinearArrangement::spaced_by(SHOT_GAP)),
                    move || {
                        let shot_source = rememberMutableInteractionSource();
                        let shot_hov = shot_source.collectIsHoveredAsState().get();
                        if shot_hovered.get_non_reactive() != shot_hov {
                            shot_hovered.set(shot_hov);
                        }
                        let shot_cur = screenshot.get();
                        let shot_look = screenshot_look(shot_cur.as_ref(), shot_hov, shot_idle);
                        SpatialGem(
                            move || press_screenshot(screenshot, note, label_gem, suppress_frame),
                            Modifier::empty().width(GEM).height(GEM).then(hover::hover_modifier(hover::SCREENSHOT_GEM)),
                            true,
                            shot_look.color,
                            shot_look.glow,
                            shot_source,
                        );
                        let source = rememberMutableInteractionSource();
                        let hovered = source.collectIsHoveredAsState().get();
                        if rec_hovered.get_non_reactive() != hovered {
                            rec_hovered.set(hovered);
                        }
                        let current = recording.get();
                        let look = look(current.as_ref(), hovered, glass);
                        // The log names each new look, for a test that checks the gem's colors
                        let named = (hovered, current.as_ref().map(|state| (state.running, state.blocked.is_some())));
                        LaunchedEffect(named, async move |_| {
                            let Color(red, green, blue, _) = look.color;
                            log::info!("the gem's look: hovered {}, the Mac's state {:?} (running, blocked), color {red:.2} {green:.2} {blue:.2}", named.0, named.1);
                        });
                        SpatialGem(
                            move || press(recording, note, label_gem, suppress_frame),
                            Modifier::empty().width(GEM).height(GEM).then(hover::hover_modifier(hover::GEM)),
                            true,
                            look.color,
                            look.glow,
                            source,
                        );
                    },
                );
            });
            let display_text = note.get().map(|(text, _)| text).or_else(|| match label_gem.get() {
                Some(HoverGem::Screenshot) => Some(if capturing {
                    "Capturing...".into()
                } else {
                    format!("Screenshot ({})", framing.short_label())
                }),
                Some(HoverGem::Record) => Some(if running {
                    "Stop recording".into()
                } else {
                    format!("Record ({})", framing.short_label())
                }),
                None => None,
            });
            if let Some(text) = display_text {
                let [note_w, note_h] = hologram_ui::note_pill_size(&text);
                // The line stands to the left of both gems, away from the ball and the menu
                let x = shot_at[0] - GEM / 2.0 - 8.0 - note_w / 2.0;
                let modifier = SubspaceModifier::new().size(note_w, note_h).offset(x, at[1], at[2]).rotate(turn, 0.0, 0.0).layer_priority(layer_rank::HAND_MENU);
                SpatialPanel(modifier, move || {
                    let text = text.clone();
                    Box(Modifier::empty().fill_max_size().background(PANEL_COLOR).rounded_corners(17.0).padding_symmetric(12.0, 5.0), BoxSpec::default().content_alignment(Alignment::CENTER_END), move || {
                        Text(text.clone(), Modifier::empty(), text_style(17.0, TEXT_COLOR, None));
                    });
                });
            }
        });
    });
}

/// The subspace that the gems ride in, the recorder gem's middle there in dp, and their turn about
/// x in degrees.
fn place(anchor: Anchor) -> (FollowTarget, [f32; 3], f32) {
    match anchor {
        Anchor::Controller => (FollowTarget::Controller(Hand::Left, FollowMode::Tight(TrackedDimensions::All)), ON_CONTROLLER, 0.0),
        // A hand joint's +y points out of the back of the hand: a turn of -90 degrees about x makes
        // the gem's panel face along it, toward the eyes that look at the back of the hand
        Anchor::Hand => (FollowTarget::Hand(Hand::Left, HandJointType::Palm, FollowMode::Tight(TrackedDimensions::All)), [0.0, ABOVE_HAND, 0.0], -90.0),
        Anchor::View => {
            let base = hand_menu::ON_VIEW.base;
            (FollowTarget::View(FollowMode::Snap(TrackedDimensions::TranslationAndYaw)), [base[0] + ON_CONTROLLER[0], base[1] + ON_CONTROLLER[1], base[2] + ON_CONTROLLER[2]], 0.0)
        }
    }
}

/// Shows `text` beside the gems for 3 s.
fn show(note: MutableState<Option<(String, u32)>>, text: String) {
    let id = note.get_non_reactive().map_or(0, |(_, id)| id.wrapping_add(1));
    note.set(Some((text, id)));
}

/// Immediately hides the framing viewfinder after a capture press.
fn hide_viewfinder(label_gem: MutableState<Option<HoverGem>>, suppress_frame: MutableState<u32>) {
    label_gem.set(None);
    let next = suppress_frame.get_non_reactive().wrapping_add(1).max(1);
    suppress_frame.set(next);
}

/// A press on the recorder gem: the reason why nothing can happen now, or the request to the Mac.
fn press(
    recording: MutableState<Option<Recording>>,
    note: MutableState<Option<(String, u32)>>,
    label_gem: MutableState<Option<HoverGem>>,
    suppress_frame: MutableState<u32>,
) {
    let current = recording.get_non_reactive();
    match blocked(current.as_ref()) {
        Some(why) => {
            log::info!("the gem cannot record: {why}");
            show(note, why);
        }
        None => {
            hide_viewfinder(label_gem, suppress_frame);
            let running = current.is_some_and(|state| state.running);
            log::info!("the gem {} the recording", if running { "stops" } else { "starts" });
            show(note, if running { "Stopping..." } else { "Starting..." }.into());
            hub().toggle_recording();
        }
    }
}

/// A press on the screenshoter gem: the reason why nothing can happen now, or the capture request.
fn press_screenshot(
    screenshot: MutableState<Option<Screenshot>>,
    note: MutableState<Option<(String, u32)>>,
    label_gem: MutableState<Option<HoverGem>>,
    suppress_frame: MutableState<u32>,
) {
    let current = screenshot.get_non_reactive();
    match screenshot_blocked(current.as_ref()) {
        Some(why) => {
            log::info!("the screenshot gem cannot capture: {why}");
            show(note, why);
        }
        None => {
            hide_viewfinder(label_gem, suppress_frame);
            log::info!("the screenshot gem captures a headset photo");
            show(note, "Capturing...".into());
            hub().take_screenshot();
        }
    }
}

#[cfg(test)]
#[path = "tests/record_gem.rs"]
mod tests;
