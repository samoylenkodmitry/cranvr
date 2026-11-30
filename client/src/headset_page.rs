//! The headset's own page for the cranvr app on the Mac: the panels with Show and Hide, each display
//! with its place, Hand or Room and Remove, Add display, Recenter, Controls, the hand menu, Disconnect
//! and Exit. The headset owns them, so the page comes from the hand menu's rows (`menu_model.rs`),
//! with the place of each display in place of its cost, which changes every second.
//!
//! The client sends the page as `ClientMsg::HeadsetPage` when it changes. The Mac's window draws it
//! with the items of its own pages (`cranvr_common::menu`), and a press there comes back as
//! `HostMsg::HeadsetRequest`. [`remote`] reads the request, and the UI does it as the menu's button
//! does.

use crate::{
    hub::{Device, Snapshot},
    menu_model::{ButtonKind, MenuAction, MenuRow},
    panel_layout::PanelId,
    stats_lines,
};
use cranvr_common::menu::{Button, Buttons, Item, Page, Request, Style, OFF, ON};
use cranvr_proto::message::DESKTOP_STREAM;

/// The page's id
pub const PAGE: &str = "in_headset";
/// The page id for the headset's own stream counters, sent only while the Mac's window shows the
/// Headset card.
pub const STATS_PAGE: &str = "headset.stats";

/// What a press of the Mac on the headset's page asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remote {
    /// What a button of the hand menu does
    Menu(MenuAction),
    /// Opens the hand menu where it stands now
    OpenMenu,
    Disconnect,
    /// Ends the link and closes the app
    Exit,
    /// Whether the Mac's window shows the Headset card and wants the headset's counters
    Counters(bool),
}

fn panel_key(id: PanelId) -> String {
    match id {
        PanelId::Console => "console".into(),
        PanelId::Connection => "connection".into(),
        PanelId::Stats => "stats".into(),
        PanelId::Keyboard => "keyboard".into(),
        PanelId::Display(stream) => format!("display:{}", stream - DESKTOP_STREAM + 1),
        PanelId::Window(window_id) => format!("window:{window_id}"),
    }
}

/// The id and the subject of the request that a button of the hand menu makes from the Mac. A
/// button that opens a page of the Mac's settings has none: the Mac shows its pages itself. Nor
/// has the recording's button: the Mac records itself.
fn request_of(action: MenuAction) -> Option<(&'static str, Option<String>)> {
    let display = |stream: u8| Some((stream - DESKTOP_STREAM + 1).to_string());
    match action {
        MenuAction::TogglePanel(id) => Some(("headset.panel", Some(panel_key(id)))),
        MenuAction::ToggleHand(stream) => Some(("headset.hand", display(stream))),
        MenuAction::RemoveDisplay(stream) => Some(("headset.remove", display(stream))),
        MenuAction::AddDisplay => Some(("headset.add_display", None)),
        MenuAction::Recenter => Some(("headset.recenter", None)),
        MenuAction::OpenControls => Some(("headset.controls", None)),
        MenuAction::ToggleLoupe => Some(("headset.loupe", None)),
        MenuAction::ToggleZoom => Some(("headset.zoom", None)),
        MenuAction::DropWindow(window_id) => Some(("headset.drop_window", Some(window_id.to_string()))),
        MenuAction::ToggleCurve(stream) => Some(("headset.curve", display(stream))),
        MenuAction::StepDisplaySize(stream) => Some(("headset.size", display(stream))),
        MenuAction::StartCutout(stream) => Some(("headset.cutout", display(stream))),
        MenuAction::ToggleCutout(id) => Some(("headset.cutout_toggle", Some(id.to_string()))),
        MenuAction::RemoveCutout(id) => Some(("headset.cutout_remove", Some(id.to_string()))),
        MenuAction::ClearCutouts => Some(("headset.cutouts_clear", None)),
        // The Mac's window has its own Record button
        MenuAction::OpenPage(_) | MenuAction::ToggleRecording => None,
    }
}

/// The headset's page from the hand menu's rows, made with `MenuInput::costs` off.
pub fn page(rows: &[MenuRow]) -> Page {
    let mut items = vec![Item::Heading { text: "In the headset".into() }];
    for row in rows {
        let buttons: Vec<Button> = row
            .buttons
            .iter()
            .filter_map(|button| {
                let (id, subject) = request_of(button.action)?;
                let mut made = Button::run(button.label.clone(), id).styled(match button.kind {
                    ButtonKind::Normal => Style::Normal,
                    ButtonKind::On => Style::Primary,
                    ButtonKind::Danger => Style::Danger,
                });
                if let Some(subject) = subject {
                    made = made.of(subject);
                }
                Some(made)
            })
            .collect();
        if buttons.is_empty() {
            continue;
        }
        items.push(Item::Buttons(Buttons { title: row.title.clone(), detail: row.details.join(" "), buttons, hint: String::new() }));
    }
    items.push(Item::Buttons(Buttons {
        buttons: vec![
            Button::run("Open the hand menu", "headset.menu"),
            Button::run("Disconnect", "headset.disconnect").styled(Style::Danger),
            Button::run("Close the headset app", "headset.exit").styled(Style::Danger),
        ],
        hint: "These buttons work the headset's own panels: the same as the hand menu in the headset. Disconnect ends the stream. The headset connects again only when someone presses its Mac in the headset.".into(),
        ..Default::default()
    }));
    Page { id: PAGE.into(), title: "In the headset".into(), short: "Headset".into(), listed: false, items }
}

/// The headset's own stream counters as a page for the Mac's Headset card: decoder frames, packet
/// loss, FEC repairs, latency, key frames, sealing, tracking, haptics and any active display or
/// sound stats.
pub fn counters_page(snap: &Snapshot, device: Device, extra: &[(&'static str, String)]) -> Page {
    let mut items = vec![Item::Heading { text: "Headset counters".into() }];
    for (label, value, level) in stats_lines::counter_lines(snap, device, extra) {
        items.push(Item::Text { text: format!("{label}: {value}"), tone: level.tone() });
    }
    Page { id: STATS_PAGE.into(), title: "Headset counters".into(), short: "Counters".into(), listed: false, items }
}

/// What a press of the Mac asks for, when the request names a button of the headset's page or the
/// Mac's wish for the headset's counters.
pub fn remote(request: &Request) -> Option<Remote> {
    if let Request::Set { id, subject: None, value } = request {
        return if id == "headset.counters" {
            match value.as_str() {
                ON => Some(Remote::Counters(true)),
                OFF => Some(Remote::Counters(false)),
                _ => None,
            }
        } else {
            None
        };
    }
    let Request::Run { id, subject } = request else { return None };
    let display = || subject.as_deref()?.parse::<u8>().ok().filter(|n| (1..=crate::displays::SLOTS as u8).contains(n)).map(|n| DESKTOP_STREAM + n - 1);
    Some(match id.as_str() {
        "headset.panel" => Remote::Menu(MenuAction::TogglePanel(match subject.as_deref()? {
            "console" => PanelId::Console,
            "connection" => PanelId::Connection,
            "stats" => PanelId::Stats,
            "keyboard" => PanelId::Keyboard,
            other => {
                if let Some(id) = other.strip_prefix("window:") {
                    PanelId::Window(id.parse().ok()?)
                } else {
                    PanelId::Display(DESKTOP_STREAM + other.strip_prefix("display:")?.parse::<u8>().ok().filter(|n| (1..=crate::displays::SLOTS as u8).contains(n))? - 1)
                }
            }
        })),
        "headset.hand" => Remote::Menu(MenuAction::ToggleHand(display()?)),
        "headset.remove" => Remote::Menu(MenuAction::RemoveDisplay(display()?)),
        "headset.add_display" => Remote::Menu(MenuAction::AddDisplay),
        "headset.recenter" => Remote::Menu(MenuAction::Recenter),
        "headset.controls" => Remote::Menu(MenuAction::OpenControls),
        "headset.loupe" => Remote::Menu(MenuAction::ToggleLoupe),
        "headset.zoom" => Remote::Menu(MenuAction::ToggleZoom),
        "headset.drop_window" => Remote::Menu(MenuAction::DropWindow(subject.as_deref()?.parse().ok()?)),
        "headset.curve" => Remote::Menu(MenuAction::ToggleCurve(display()?)),
        "headset.size" => Remote::Menu(MenuAction::StepDisplaySize(display()?)),
        "headset.cutout" => Remote::Menu(MenuAction::StartCutout(display()?)),
        "headset.cutout_toggle" => Remote::Menu(MenuAction::ToggleCutout(subject.as_deref()?.parse().ok()?)),
        "headset.cutout_remove" => Remote::Menu(MenuAction::RemoveCutout(subject.as_deref()?.parse().ok()?)),
        "headset.cutouts_clear" => Remote::Menu(MenuAction::ClearCutouts),
        "headset.menu" => Remote::OpenMenu,
        "headset.disconnect" => Remote::Disconnect,
        "headset.exit" => Remote::Exit,
        _ => return None,
    })
}

#[cfg(test)]
#[path = "tests/headset_page.rs"]
mod tests;
