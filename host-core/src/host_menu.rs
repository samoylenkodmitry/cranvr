//! Shared host menu page builders used by CranOS, `cranvr-nvenc-host`, and desktop hosts so all
//! platforms expose identical Record, Stream, and Desktop / Window Lift-Out pages.

use crate::CaptureSource;
use cranvr_common::menu::{
    Button, Buttons, Choice, ChoiceShape, Item, Opt, Page, Style, Toggle, Tone,
};

/// State needed to build the shared Record & Screenshot menu page.
#[derive(Clone, Debug)]
pub struct RecordPageState {
    pub recording_running: bool,
    pub capture_source: CaptureSource,
    pub sync_headset_captures: bool,
    pub storage_detail: String,
    pub footer_note: String,
}

/// Builds the standard `record` menu page rendered by both the headset hand menu and host apps.
pub fn build_record_page(state: &RecordPageState) -> Page {
    let mut items = vec![
        Item::Heading {
            text: String::from("Record and screenshot"),
        },
        Item::Buttons(Buttons {
            title: String::from("Capture now"),
            detail: state.storage_detail.clone(),
            hint: String::new(),
            buttons: vec![
                Button::run(
                    if state.recording_running {
                        "Stop recording"
                    } else {
                        "Record what I see"
                    },
                    "recording.toggle",
                )
                .styled(if state.recording_running {
                    Style::Danger
                } else {
                    Style::Primary
                }),
                Button::run("Take screenshot", "screenshot.take"),
            ],
        }),
        Item::Choice(Choice {
            id: String::from("capture_source"),
            subject: None,
            label: String::from("Capture source"),
            hint: String::from(
                "Automatic uses Headset (USB debugging) when available and otherwise captures directly on the host with no OS permission dialog. Headset (Screen share) is opt-in.",
            ),
            value: String::from(state.capture_source.key()),
            options: vec![
                Opt::new(CaptureSource::Auto.key(), "Automatic (Headset view)"),
                Opt::new(
                    CaptureSource::HeadsetScreenShare.key(),
                    "Headset (Screen share)",
                ),
                Opt::new(CaptureSource::HostDirect.key(), "Host (Game / Display)"),
            ],
            restarts: false,
            shape: ChoiceShape::Stepper,
        }),
        Item::Toggle(Toggle {
            id: String::from("sync_headset_captures"),
            subject: None,
            label: String::from("Sync Quest captures"),
            hint: String::new(),
            on: state.sync_headset_captures,
            restarts: false,
        }),
    ];
    if !state.footer_note.is_empty() {
        items.push(Item::Text {
            text: state.footer_note.clone(),
            tone: Tone::Muted,
        });
    }
    Page {
        id: String::from("record"),
        title: String::from("Record"),
        short: String::from("Record"),
        listed: true,
        items,
    }
}

/// One open host window that can be focused or lifted out into its own floating VR panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopWindowEntry {
    pub window_id: u32,
    pub title: String,
    pub owner: String,
    pub size_px: [u32; 2],
    pub lifted: bool,
    pub liftable: bool,
}

/// State needed to build the shared Desktop & Window Lift-Out menu page.
#[derive(Clone, Debug, Default)]
pub struct DesktopPageState {
    pub display_label: String,
    pub desktop_enabled: Option<bool>,
    pub windows: Vec<DesktopWindowEntry>,
    pub layout_controls: bool,
}

/// Builds the shared `desktop` menu page with one-click window lift-out and drop actions.
pub fn build_desktop_page(state: &DesktopPageState) -> Page {
    let mut items = vec![Item::Heading {
        text: String::from("Virtual Desktop & Lifted Windows"),
    }];
    if let Some(enabled) = state.desktop_enabled {
        items.push(Item::Toggle(Toggle {
            id: String::from("desktop"),
            subject: None,
            label: String::from("Desktop view"),
            hint: String::from("Show the host desktop panel inside VR."),
            on: enabled,
            restarts: false,
        }));
    }
    if !state.display_label.is_empty() {
        items.push(Item::Text {
            text: state.display_label.clone(),
            tone: Tone::Muted,
        });
    }
    if state.layout_controls {
        items.push(Item::Buttons(Buttons {
            title: String::from("Desktop workspace"),
            detail: String::from("Layout & workspaces"),
            hint: String::new(),
            buttons: vec![
                Button::run("Toggle Tile/Float", "cranos.layout"),
                Button::run("Workspace 1", "cranos.workspace").of("0"),
                Button::run("Workspace 2", "cranos.workspace").of("1"),
            ],
        }));
    }

    let lifted: Vec<&DesktopWindowEntry> = state.windows.iter().filter(|w| w.lifted).collect();
    if !lifted.is_empty() {
        items.push(Item::Heading {
            text: String::from("Lifted into VR"),
        });
        for win in lifted {
            let id_str = win.window_id.to_string();
            items.push(Item::Buttons(Buttons {
                title: win.title.clone(),
                detail: format!("{} · {}x{} px", win.owner, win.size_px[0], win.size_px[1]),
                hint: String::new(),
                buttons: vec![
                    Button::run("Focus", "window.focus")
                        .of(id_str.clone())
                        .styled(Style::Normal),
                    Button::run("Drop from VR", "window.drop")
                        .of(id_str)
                        .styled(Style::Danger),
                ],
            }));
        }
    }

    items.push(Item::Heading {
        text: String::from("Open Windows"),
    });
    if state.windows.is_empty() {
        items.push(Item::Text {
            text: String::from(
                "No open windows to lift yet. Open any app and press Grip on the display or click Lift to VR here.",
            ),
            tone: Tone::Muted,
        });
    } else {
        for win in &state.windows {
            let id_str = win.window_id.to_string();
            let mut buttons = vec![
                Button::run("Focus", "window.focus")
                    .of(id_str.clone())
                    .styled(Style::Normal),
            ];
            if win.lifted {
                buttons.push(
                    Button::run("Drop from VR", "window.drop")
                        .of(id_str)
                        .styled(Style::Danger),
                );
            } else if win.liftable {
                buttons.push(
                    Button::run("Lift to VR", "window.lift")
                        .of(id_str)
                        .styled(Style::Primary),
                );
            }
            items.push(Item::Buttons(Buttons {
                title: win.title.clone(),
                detail: format!("{} · {}x{} px", win.owner, win.size_px[0], win.size_px[1]),
                hint: String::new(),
                buttons,
            }));
        }
    }

    Page {
        id: String::from("desktop"),
        title: String::from("Desktop"),
        short: String::from("Desktop"),
        listed: true,
        items,
    }
}

/// State needed to build the shared Stream & VR Runtime menu page.
#[derive(Clone, Debug)]
pub struct StreamPageState {
    pub runtime_value: Option<String>,
    pub runtime_options: Vec<Opt>,
    pub floor_value: Option<String>,
    pub floor_options: Vec<Opt>,
    pub fps_value: String,
    pub fps_options: Vec<Opt>,
    pub scale_value: String,
    pub scale_options: Vec<Opt>,
    pub scale_hint: String,
    pub bitrate_value: String,
    pub bitrate_options: Vec<Opt>,
    pub codec_value: String,
    pub codec_options: Vec<Opt>,
    pub predict_poses: bool,
}

/// Builds the shared `stream` menu page used by CranOS and `cranvr-nvenc-host`.
pub fn build_stream_page(state: &StreamPageState) -> Page {
    let mut items = Vec::new();
    if state.runtime_value.is_some() || state.floor_value.is_some() {
        items.push(Item::Heading {
            text: String::from("VR Runtime & Playspace"),
        });
        if let Some(ref val) = state.runtime_value {
            items.push(Item::Choice(Choice {
                id: String::from("vr.runtime"),
                subject: None,
                label: String::from("Preferred OpenVR runtime"),
                hint: String::from("OpenXR Direct runs VR games without SteamVR overhead."),
                value: val.clone(),
                options: state.runtime_options.clone(),
                restarts: false,
                shape: ChoiceShape::Stepper,
            }));
        }
        if let Some(ref val) = state.floor_value {
            items.push(Item::Choice(Choice {
                id: String::from("vr.floor_mm"),
                subject: None,
                label: String::from("Standing floor height offset"),
                hint: String::from(
                    "Adjusts standing floor calibration relative to Quest guardian floor.",
                ),
                value: val.clone(),
                options: state.floor_options.clone(),
                restarts: false,
                shape: ChoiceShape::Stepper,
            }));
        }
    }
    items.push(Item::Heading {
        text: String::from("VR Presentation"),
    });
    items.push(Item::Choice(Choice {
        id: String::from("stream.fps"),
        subject: None,
        label: String::from("Refresh rate"),
        hint: String::from("Target headset display refresh rate."),
        value: state.fps_value.clone(),
        options: state.fps_options.clone(),
        restarts: false,
        shape: ChoiceShape::Arc,
    }));
    items.push(Item::Choice(Choice {
        id: String::from("stream.scale"),
        subject: None,
        label: String::from("Render scale"),
        hint: state.scale_hint.clone(),
        value: state.scale_value.clone(),
        options: state.scale_options.clone(),
        restarts: false,
        shape: ChoiceShape::Cubes,
    }));
    items.push(Item::Choice(Choice {
        id: String::from("stream.mbps"),
        subject: None,
        label: String::from("Bitrate"),
        hint: String::from("Auto uses 120 Mbps on USB cable and 80 Mbps on Wi-Fi."),
        value: state.bitrate_value.clone(),
        options: state.bitrate_options.clone(),
        restarts: false,
        shape: ChoiceShape::Gems,
    }));
    items.push(Item::Choice(Choice {
        id: String::from("stream.codec"),
        subject: None,
        label: String::from("Codec"),
        hint: String::from("Hardware NVENC codec for stereo eye frames."),
        value: state.codec_value.clone(),
        options: state.codec_options.clone(),
        restarts: false,
        shape: ChoiceShape::Keys,
    }));
    items.push(Item::Toggle(Toggle {
        id: String::from("stream.predict"),
        subject: None,
        label: String::from("Low-latency pose prediction"),
        hint: String::from(
            "Predicts head and controller poses across measured display latency with braking damping.",
        ),
        on: state.predict_poses,
        restarts: false,
    }));

    Page {
        id: String::from("stream"),
        title: String::from("Stream"),
        short: String::from("Stream"),
        listed: true,
        items,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ResolvedCaptureSource;

    #[test]
    fn auto_capture_source_uses_adb_or_host_direct_without_screen_share_prompt() {
        assert_eq!(
            CaptureSource::Auto.resolve(true, true, true),
            ResolvedCaptureSource::HeadsetAdb
        );
        assert_eq!(
            CaptureSource::Auto.resolve(false, true, true),
            ResolvedCaptureSource::HostDirect
        );
        assert_eq!(
            CaptureSource::Auto.resolve(false, true, false),
            ResolvedCaptureSource::HostDirect
        );
        assert_eq!(
            CaptureSource::HeadsetScreenShare.resolve(false, true, true),
            ResolvedCaptureSource::HeadsetScreenShare
        );
        assert_eq!(
            CaptureSource::HostDirect.resolve(true, true, true),
            ResolvedCaptureSource::HostDirect
        );
    }

    #[test]
    fn desktop_page_exposes_lift_and_drop_actions_for_open_windows() {
        let page = build_desktop_page(&DesktopPageState {
            display_label: "1920x1080 @ 144 Hz".into(),
            desktop_enabled: Some(true),
            layout_controls: true,
            windows: vec![
                DesktopWindowEntry {
                    window_id: 7,
                    title: "Google Chrome".into(),
                    owner: "Linux".into(),
                    size_px: [1280, 720],
                    lifted: false,
                    liftable: true,
                },
                DesktopWindowEntry {
                    window_id: 9,
                    title: "Files".into(),
                    owner: "CranOS".into(),
                    size_px: [1100, 800],
                    lifted: true,
                    liftable: true,
                },
            ],
        });
        assert_eq!(page.id, "desktop");
        let serialized = serde_json::to_string(&page).unwrap();
        assert!(serialized.contains("\"id\":\"window.lift\""));
        assert!(serialized.contains("\"id\":\"window.drop\""));
    }
}
