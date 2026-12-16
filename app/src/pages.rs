//! The pages of settings and actions that both apps show (see `cranvr_common::menu`), and the one
//! function that applies a press of either app.
//!
//! The window draws these pages with `ui::PageItems`. The headset's console draws them from
//! `vr-menu.json`. Every setting stands once in a table here: its id, its words, its options, how it
//! reads from `Settings` and how a request changes it. A request names a setting or an action by its
//! id. [`apply`] finds it here, checks the value against the setting's options and changes the
//! settings. It returns what the caller must do besides (`Outcome`): save, restart the host, start a
//! game. Nothing here holds Cranpose state, so the tests run it directly.

use crate::{
    backend::{CaptureSource, Model, Settings, StreamPath},
    launch::{self, GameOptions, Graphics, OpenVr, Window},
    microphone::MicrophoneSource,
    pending,
    setup::{self, Progress, Setup},
    steam::{self, Game, SteamState},
    system::Permission,
    usb::{Connection, Download},
};
use cranvr_common::{
    audio::AudioOutput,
    codec::StreamCodec,
    foveation::FoveationLevel,
    menu::{Button, Buttons, Choice, ChoiceShape, Field, Item, Opt, Page, Request, Style, Toggle, Tone, OFF, ON},
};
use std::time::Instant;

/// The id of the page of games, which the console shows first
pub const PLAY: &str = "play";
pub const STEAM: &str = "steam";
pub const STREAM: &str = "stream";
pub const CONNECTION: &str = "connection";
pub const DESKTOP: &str = "desktop";
pub const RECORDING: &str = "recording";
pub const SOUND: &str = "sound";
pub const WINE: &str = "wine";
pub const MAC: &str = "mac";
pub const HEADSET: &str = "headset";
pub const PROGRAMS: &str = "programs";
pub const LOG: &str = "log";
/// The most programs that the page of found programs lists
pub const FOUND_PROGRAMS: usize = 24;
/// How long the log page carries the newest lines after the headset asked for them
pub const LOG_TIME: std::time::Duration = std::time::Duration::from_secs(60);
/// The lines that the log page carries
const LOG_LINES: usize = 14;
/// The id of a game's page: this prefix and the game's program
pub const GAME_PAGE: &str = "game:";

/// The id of the page of a game's options.
pub fn game_page(program: &str) -> String {
    format!("{GAME_PAGE}{program}")
}

/// A setting of the app, as it stands in the pages.
struct Setting {
    id: &'static str,
    label: &'static str,
    /// A change restarts the host
    restarts: bool,
    hint: fn(&Settings) -> &'static str,
    kind: Kind,
}

enum Kind {
    /// The options can depend on the Mac, such as its input devices
    Choice { options: fn(&Settings, &Model) -> Vec<Opt>, get: fn(&Settings) -> String, set: fn(&mut Settings, &Model, &str) },
    Toggle { get: fn(&Settings) -> bool, set: fn(&mut Settings, bool) },
    Field { get: fn(&Settings) -> String, set: fn(&mut Settings, &str) },
}

impl Setting {
    fn item(&self, settings: &Settings, model: &Model) -> Item {
        let hint = (self.hint)(settings).to_string();
        match &self.kind {
            Kind::Choice { options, get, .. } => {
                let shape = shape_of(self.id);
                Item::Choice(Choice { id: self.id.into(), subject: None, label: self.label.into(), options: options(settings, model), value: get(settings), hint, restarts: self.restarts, shape })
            }
            Kind::Toggle { get, .. } => Item::Toggle(Toggle { id: self.id.into(), subject: None, label: self.label.into(), on: get(settings), hint, restarts: self.restarts }),
            Kind::Field { get, .. } => Item::Field(Field { id: self.id.into(), subject: None, label: self.label.into(), value: get(settings), hint }),
        }
    }

    /// Sets the value. False for a value that the setting does not offer.
    fn set(&self, settings: &mut Settings, model: &Model, value: &str) -> bool {
        match &self.kind {
            Kind::Choice { options, set, .. } => {
                if !options(settings, model).iter().any(|option| option.value == value) {
                    return false;
                }
                set(settings, model, value);
                true
            }
            Kind::Toggle { set, .. } => match value {
                ON | OFF => {
                    set(settings, value == ON);
                    true
                }
                _ => false,
            },
            Kind::Field { set, .. } => {
                set(settings, value.trim());
                true
            }
        }
    }
}

fn no_hint(_: &Settings) -> &'static str {
    ""
}

fn numbers<T: ToString>(values: &[T], unit: &str) -> Vec<Opt> {
    values.iter().map(|value| Opt::new(value.to_string(), format!("{}{unit}", value.to_string()))).collect()
}

const MBPS_CHOICES: [u32; 6] = [50, 100, 150, 200, 250, 300];
const GAME_SCALE_CHOICES: [f32; 6] = [0.5, 0.6, 0.7, 0.85, 1.0, 1.25];
const GAME_RENDER_SCALE_CHOICES: [u8; 7] = [40, 50, 60, 70, 85, 100, 125];
const AUTO_SCALE: &str = "auto";
const RENDER_SCALE_HINT: &str = "Render size for this game as a percent of the headset recommended eye (100% is 1680x1760 on Quest 3; 125% matches the 2064x2162 panel with foveated HEVC). Applies when the game starts. As in Stream follows Default render size and Auto-scale slow games. Picking a percentage locks this game to that exact size.";
const REFRESH_RATE_HINT: &str = "Stream refresh rate for this game. Applies when the game starts from Play. As in Stream follows Refresh rate in Stream settings. A lower rate gives the Mac more time for each frame on a heavy game. The host restarts briefly when the rate differs from the active stream and restores Stream settings after exit.";

/// A render size as a request names it: its percent, such as "85"
fn scale_value(scale: f32) -> String {
    format!("{:.0}", scale * 100.0)
}

fn foveation_hint(settings: &Settings) -> &'static str {
    match settings.foveation_level {
        FoveationLevel::Off => match settings.stream_codec {
            StreamCodec::Hevc | StreamCodec::Auto => "Every pixel keeps full edge detail up to 1680 px wide per eye. Encoding adds latency and uses more GPU time.",
            StreamCodec::Eac => "Every pixel keeps full edge detail up to 1680 px wide per eye. Direct GPU textures exceed the USB 3 byte budget with foveation off.",
        },
        FoveationLevel::Low => "The center stays sharp across a wide area with light edge compression. Each frame takes about 2 ms longer to encode than Balanced.",
        FoveationLevel::Medium => "The center stays sharp with moderate edge compression. This balances wide clarity with low latency.",
        FoveationLevel::High => "The center keeps full sharpness while edges compress strongly for the lowest latency and highest bitrate per center pixel. This is the default.",
    }
}

fn mbps_hint(settings: &Settings) -> &'static str {
    match settings.stream_codec {
        StreamCodec::Hevc => "This sets the top HEVC bitrate. The host adjusts the rate for the link. Lower caps reduce latency. Higher caps keep more detail.",
        StreamCodec::Auto => "This sets the top HEVC bitrate. Auto picks direct GPU EAC textures on foveated USB 3 links of 2 Gbps or faster. EAC ignores this bitrate cap.",
        StreamCodec::Eac => "This applies to HEVC only. Direct GPU EAC ignores this bitrate cap.",
    }
}

fn ten_bit_hint(settings: &Settings) -> &'static str {
    match settings.stream_codec {
        StreamCodec::Hevc => "This encodes eye frames in 10-bit HEVC (Main10). It removes banding in dark fog at roughly 0.2 to 0.5 ms extra encode and decode time.",
        StreamCodec::Auto => "This applies to HEVC only. Auto picks 11-bit direct GPU EAC textures on foveated USB 3 links of 2 Gbps or faster.",
        StreamCodec::Eac => "This applies to HEVC only. Direct GPU EAC always sends 11-bit textures.",
    }
}

/// The objects of a setting's options in the headset's 3D console (#111): each shows by its form
/// what its options mean. The other settings draw keys.
fn shape_of(id: &str) -> ChoiceShape {
    match id {
        "fps" => ChoiceShape::Arc,
        "mbps" => ChoiceShape::Gems,
        "foveation_level" | "headset_super_resolution" => ChoiceShape::Petals,
        "game_scale" => ChoiceShape::Cubes,
        "game_msaa_limit" => ChoiceShape::Stepper,
        _ => ChoiceShape::Keys,
    }
}

/// The settings of the stream page, in the order of the page. Each one restarts the host but the
/// anti-aliasing limit, which a game reads when it starts, and the host's start.
const STREAM_SETTINGS: &[Setting] = &[
    Setting {
        id: "fps",
        label: "Refresh rate",
        restarts: true,
        hint: no_hint,
        kind: Kind::Choice {
            options: |_, _| numbers(&launch::REFRESH_RATES, " Hz"),
            get: |s| s.fps.to_string(),
            set: |s, _, v| s.fps = v.parse().unwrap_or(s.fps),
        },
    },
    Setting {
        id: "stream_codec",
        label: "Codec",
        restarts: true,
        hint: |_| "Auto picks 11-bit direct GPU EAC textures on USB 3 links of 2 Gbps or faster when the frame fits the USB 3 byte budget (including 100% and 125% with Strong foveation). Auto picks HEVC for wider foveation or over Wi-Fi. Direct GPU skips video encoding and decoding to reduce latency.",
        kind: Kind::Choice {
            options: |_, _| {
                StreamCodec::ALL
                    .iter()
                    .map(|codec| {
                        let label = match codec {
                            StreamCodec::Auto => "Auto",
                            StreamCodec::Hevc => "HEVC",
                            StreamCodec::Eac => "Direct GPU (USB 3)",
                        };
                        Opt::new(codec.name(), label)
                    })
                    .collect()
            },
            get: |s| s.stream_codec.name().to_string(),
            set: |s, _, v| s.stream_codec = StreamCodec::parse(v).unwrap_or(s.stream_codec),
        },
    },
    Setting {
        id: "mbps",
        label: "Bitrate",
        restarts: true,
        hint: mbps_hint,
        kind: Kind::Choice {
            options: |_, _| numbers(&MBPS_CHOICES, " Mbps"),
            get: |s| s.mbps.to_string(),
            set: |s, _, v| s.mbps = v.parse().unwrap_or(s.mbps),
        },
    },
    Setting {
        id: "ten_bit",
        label: "10-bit color",
        restarts: true,
        hint: ten_bit_hint,
        kind: Kind::Toggle { get: |s| s.ten_bit, set: |s, on| s.ten_bit = on },
    },
    Setting {
        id: "foveation_level",
        label: "Edge foveation",
        restarts: true,
        hint: foveation_hint,
        kind: Kind::Choice {
            options: |_, _| FoveationLevel::ALL.iter().map(|level| Opt::new(level.name(), level_label(*level))).collect(),
            get: |s| s.foveation_level.name().to_string(),
            set: |s, _, v| s.foveation_level = FoveationLevel::parse(v).unwrap_or(s.foveation_level),
        },
    },
    Setting {
        id: "game_scale",
        label: "Default render size",
        restarts: false,
        hint: |_| "Default percent of the headset recommended eye for every game (100% is 1680x1760 on Quest 3; 125% matches the 2064x2162 panel with foveated HEVC). Changes between 50% and 100% apply at each game start. Switching to or from 125% restarts the stream.",
        kind: Kind::Choice {
            options: |_, _| GAME_SCALE_CHOICES.iter().map(|scale| Opt::new(scale_value(*scale), format!("{}%", scale_value(*scale)))).collect(),
            get: |s| GAME_SCALE_CHOICES.iter().find(|scale| (s.game_scale - **scale).abs() < 0.01).map_or_else(|| scale_value(s.game_scale), |scale| scale_value(*scale)),
            set: |s, _, v| s.game_scale = v.parse::<f32>().map_or(s.game_scale, |percent| percent / 100.0),
        },
    },
    Setting {
        id: "auto_game_scale",
        label: "Auto-scale slow games",
        restarts: true,
        hint: |_| "After a run of 5 minutes or more whose median stays below 95% of the refresh rate, lowers that game's render size on its next start. Games with a fixed Render size in Options are never changed.",
        kind: Kind::Toggle { get: |s| s.auto_game_scale, set: |s, on| s.auto_game_scale = on },
    },
    Setting {
        id: "game_msaa_limit",
        label: "Game anti-aliasing",
        restarts: false,
        hint: |_| "Anti-aliasing costs a Windows game far more on the Mac: Beat Saber made 91 frames a second at 4x and 119 at 2x. With the limit, cranvr tells each game that more than 2x does not exist. It applies when a game starts. A game started from the Steam window gets it after a restart of Steam.",
        kind: Kind::Choice {
            options: |_, _| vec![Opt::new("2", "At most 2x"), Opt::new("0", "As the game sets it")],
            get: |s| s.game_msaa_limit.to_string(),
            set: |s, _, v| s.game_msaa_limit = v.parse().unwrap_or(s.game_msaa_limit),
        },
    },
    Setting {
        id: "unscale_displays",
        label: "Panel pixels while a game runs",
        restarts: true,
        hint: |_| "A display in a scaled mode, such as 3008 x 1692 on a 4K TV, makes macOS draw every change at 6016 x 3384 pixels. While a game runs, cranvr gives such a display its panel's own pixels with at least as much room, so windows stay where they are. The mode comes back when the game ends. In a test the Mac's desktop then took about a third of the GPU time.",
        kind: Kind::Toggle { get: |s| s.unscale_displays, set: |s, on| s.unscale_displays = on },
    },
    Setting {
        id: "hand_controllers",
        label: "Controllers from your hands",
        restarts: true,
        hint: |_| "A game that has no hand tracking gets controllers made of your hands, while the headset tracks no controller. A pinch of thumb and index finger pulls the trigger. A fist presses the grip button. A game that tracks hands itself gets your hands and no controllers.",
        kind: Kind::Toggle { get: |s| s.hand_controllers, set: |s, on| s.hand_controllers = on },
    },
    Setting {
        id: "autostart",
        label: "Start the host when cranvr opens",
        restarts: false,
        hint: no_hint,
        kind: Kind::Toggle { get: |s| s.autostart, set: |s, on| s.autostart = on },
    },
];

/// The Connection choice: it reaches a running host at once and counts from the headset's next
/// connection, so the host keeps running.
const CONNECTION_SETTINGS: &[Setting] = &[Setting {
    id: "connection",
    label: "Stream by",
    restarts: false,
    hint: |s| match s.connection {
        Connection::Automatic => "The stream uses the USB cable while the headset is plugged into this Mac. Otherwise it uses Wi-Fi. A change counts from the next connection of the headset.",
        Connection::WiFi => "The stream always uses Wi-Fi. This Mac gives the headset no link over the cable. A change counts from the next connection of the headset.",
        Connection::Usb => "The stream uses the USB cable. The window says when the headset is not on it. A change counts from the next connection of the headset.",
    },
    kind: Kind::Choice {
        options: |_, _| vec![Opt::new("automatic", "Automatic"), Opt::new("wifi", "Wi-Fi"), Opt::new("usb", "USB cable")],
        get: |s| connection_key(s.connection).into(),
        set: |s, _, v| {
            s.connection = match v {
                "wifi" => Connection::WiFi,
                "usb" => Connection::Usb,
                _ => Connection::Automatic,
            }
        },
    },
}];

fn connection_key(connection: Connection) -> &'static str {
    match connection {
        Connection::Automatic => "automatic",
        Connection::WiFi => "wifi",
        Connection::Usb => "usb",
    }
}

/// A choice of the display for the desktop view: its value in a request, its words and the size of
/// the display that the host adds, or none for the main display
type VirtualDisplay = (&'static str, &'static str, Option<(u32, u32)>);

/// The sizes of the 2x HiDPI display that the host adds for the desktop view, in points. This list
/// is the single source of virtual display sizes in the app.
const VIRTUAL_DISPLAYS: [VirtualDisplay; 3] = [
    ("main", "The main display", None),
    ("1920x1080", "1920 x 1080 at 2x", Some((1920, 1080))),
    ("2560x1440", "2560 x 1440 at 2x", Some((2560, 1440))),
];

/// First 2x size in [`VIRTUAL_DISPLAYS`], used when turning on the main-display switch from `"main"`.
fn default_virtual_display() -> Option<(u32, u32)> {
    VIRTUAL_DISPLAYS.iter().find_map(|(_, _, size)| *size)
}

/// The desktop view. Each one restarts the host but the window's move into VR, which the window does.
const DESKTOP_SETTINGS: &[Setting] = &[
    Setting {
        id: "desktop",
        label: "Desktop view",
        restarts: true,
        hint: |_| "A screen in front of you shows the Mac while no game runs.",
        kind: Kind::Toggle { get: |s| s.desktop, set: |s, on| s.desktop = on },
    },
    Setting {
        id: "virtual_display",
        label: "Screen in VR",
        restarts: true,
        hint: |_| "The headset shows your main display as it is. An added display draws macOS at 2x scale, so small text is twice as large in pixels and sharper in VR. Drag windows onto it, or use the switch below so the menu bar, the Dock and new windows open there while the headset is on.",
        kind: Kind::Choice {
            options: |_, _| VIRTUAL_DISPLAYS.iter().map(|(value, label, _)| Opt::new(*value, *label)).collect(),
            get: |s| {
                if !s.desktop {
                    return String::new();
                }
                VIRTUAL_DISPLAYS.iter().find(|(_, _, size)| *size == s.virtual_display).map_or("main", |(value, _, _)| value).into()
            },
            set: |s, _, v| {
                s.desktop = true;
                s.virtual_display = VIRTUAL_DISPLAYS.iter().find(|(value, _, _)| *value == v).and_then(|(_, _, size)| *size);
                if s.virtual_display.is_none() {
                    s.vr_main_display = false;
                }
            },
        },
    },
    Setting {
        id: "vr_main_display",
        label: "Main display while the headset is on",
        restarts: true,
        hint: |_| "As the main display, the added 2x display gets the menu bar, the Dock and new windows, Steam's too. Your other displays go back when the headset leaves.",
        kind: Kind::Toggle {
            get: |s| s.desktop && s.virtual_display.is_some() && s.vr_main_display,
            set: |s, on| {
                s.vr_main_display = on;
                if on {
                    s.desktop = true;
                    if s.virtual_display.is_none() {
                        s.virtual_display = default_virtual_display();
                    }
                }
            },
        },
    },
    Setting {
        id: "window_in_vr",
        label: "Bring the cranvr window into VR",
        restarts: false,
        hint: no_hint,
        kind: Kind::Toggle { get: |s| s.window_in_vr, set: |s, on| s.window_in_vr = on },
    },
    Setting {
        id: "desktop_fps",
        label: "Screen updates",
        restarts: true,
        hint: |_| "60 updates per second move the cursor smoother, but cost frames: each capture of a large display takes GPU time.",
        kind: Kind::Choice { options: |_, _| numbers(&[30, 60], " a second"), get: |s| s.desktop_fps.to_string(), set: |s, _, v| s.desktop_fps = v.parse().unwrap_or(s.desktop_fps) },
    },
];

/// The value of the microphone's choice in a request: "headset", "off" or "mac:" and a device's UID
fn microphone_key(source: &MicrophoneSource) -> String {
    match source {
        MicrophoneSource::Headset => "headset".into(),
        MicrophoneSource::Off => "off".into(),
        MicrophoneSource::Mac { uid, .. } => format!("mac:{uid}"),
    }
}

fn capture_source_hint(settings: &Settings) -> &'static str {
    match settings.capture_source {
        CaptureSource::Auto => "Uses Headset (USB debugging) when the headset is on USB with debugging. Otherwise uses Headset (Screen share) over cranvr's encrypted link so captures always record what you see in VR. Display crop recordings always capture on the Mac.",
        CaptureSource::HeadsetAdb => "Uses Meta's headset recorder over adb. Captures the full headset view with passthrough and floating panels. Needs the USB cable with USB debugging.",
        CaptureSource::HeadsetScreenShare => "Uses Android screen sharing over cranvr's encrypted link without USB debugging. The headset asks once for permission when a capture starts.",
        CaptureSource::Mac => "Captures directly on this Mac with hardware HEVC encoding: full-resolution game eye, Mac display, or a drawn display crop. Adds zero load to the headset and needs no USB debugging.",
    }
}

/// Recording and screenshot settings, shown in both the Mac window and the VR console.
const RECORDING_SETTINGS: &[Setting] = &[
    Setting {
        id: "capture_source",
        label: "Capture source",
        restarts: false,
        hint: capture_source_hint,
        kind: Kind::Choice {
            options: |_, _| CaptureSource::ALL.iter().map(|source| Opt::new(source.key(), source.label())).collect(),
            get: |s| s.capture_source.key().to_string(),
            set: |s, _, v| s.capture_source = CaptureSource::from_key(v).unwrap_or(s.capture_source),
        },
    },
    Setting {
        id: "sync_headset_captures",
        label: "Sync Quest captures",
        restarts: false,
        hint: |_| "Copies new Meta+Trigger screenshots and recordings from the headset to this Mac over cranvr's link without USB debugging. The headset asks once for media read permission.",
        kind: Kind::Toggle { get: |s| s.sync_headset_captures, set: |s, on| s.sync_headset_captures = on },
    },
    Setting {
        id: "recording_microphone",
        label: "Microphone in recordings",
        restarts: false,
        hint: |_| "A recording takes the headset's microphone too. Off by default: a recording then holds the Mac's sound only.",
        kind: Kind::Toggle { get: |s| s.recording_microphone, set: |s, on| s.recording_microphone = on },
    },
];

fn audio_output_hint(settings: &Settings) -> &'static str {
    match settings.audio_output {
        AudioOutput::HeadsetOnly => "Game and Mac sound plays in the headset only. This Mac stays silent while the headset is active and unmutes on disconnect. Requires System Audio Recording.",
        AudioOutput::Both => "Game and Mac sound plays in the headset and on this Mac at the same time. Requires System Audio Recording.",
        AudioOutput::MacOnly => "Sound plays on this Mac only. The host sends no audio to the headset.",
        AudioOutput::Muted => "This Mac stays silent while the headset is active. The host sends no audio to the headset. Requires System Audio Recording.",
    }
}

/// The game sound routing and the microphone. Switching Mac muting applies live; toggling headset
/// sound on or off restarts the host cleanly. The microphone needs no restart.
const SOUND_SETTINGS: &[Setting] = &[
    Setting {
        id: "audio_output",
        label: "Sound output",
        restarts: false,
        hint: audio_output_hint,
        kind: Kind::Choice {
            options: |_, _| AudioOutput::ALL.iter().map(|mode| Opt::new(mode.name(), mode.label())).collect(),
            get: |s| s.audio_output.name().to_string(),
            set: |s, _, v| s.audio_output = AudioOutput::parse(v).unwrap_or(s.audio_output),
        },
    },
    Setting {
        id: "microphone",
        label: "Microphone in games",
        restarts: false,
        hint: |_| "Games under Wine record from the device \"cranvr microphone\". It takes the sound of this choice. The headset records only while a game does. A game hears a change when it opens its microphone again. With a Mac input device, macOS asks once whether cranvr may use the microphone.",
        kind: Kind::Choice {
            options: |s, m| {
                let mut options = vec![Opt::new("headset", "Headset")];
                options.extend(m.input_devices.iter().map(|device| Opt::new(format!("mac:{}", device.uid), device.name.clone())));
                // A chosen device that is not connected stays a choice, so the setting shows it
                if let MicrophoneSource::Mac { uid, name } = &s.microphone {
                    if !m.input_devices.iter().any(|device| device.uid == *uid) {
                        options.push(Opt::new(format!("mac:{uid}"), format!("{name} (not connected)")));
                    }
                }
                options.push(Opt::new("off", "Off"));
                options
            },
            get: |s| microphone_key(&s.microphone),
            set: |s, m, v| {
                s.microphone = match v.strip_prefix("mac:") {
                    Some(uid) => {
                        let name = m.input_devices.iter().find(|device| device.uid == uid).map(|device| device.name.clone());
                        let kept = match &s.microphone {
                            MicrophoneSource::Mac { uid: own, name } if own == uid => Some(name.clone()),
                            _ => None,
                        };
                        MicrophoneSource::Mac { uid: uid.into(), name: name.or(kept).unwrap_or_else(|| uid.into()) }
                    }
                    None if v == "off" => MicrophoneSource::Off,
                    None => MicrophoneSource::Headset,
                }
            },
        },
    },
];

/// The options of every Windows program that cranvr starts. They count at a program's next start.
const WINE_SETTINGS: &[Setting] = &[
    Setting {
        id: "wine.mac_window",
        label: "Game window on the Mac shows the picture",
        restarts: false,
        hint: |_| "Off: a game's own window on the Mac stays empty and costs no GPU time. The headset shows the game either way.",
        kind: Kind::Toggle { get: |s| s.wine.mac_window, set: |s, on| s.wine.mac_window = on },
    },
    Setting {
        id: "wine.openvr",
        label: "OpenVR games",
        restarts: false,
        hint: |_| OPENVR_EVERY_HINT,
        kind: Kind::Choice {
            options: |_, _| OpenVr::ALL.iter().map(|choice| Opt::new(choice.key(), choice.label())).collect(),
            get: |s| s.wine.openvr.key().to_string(),
            set: |s, _, v| s.wine.openvr = OpenVr::from_key(v).unwrap_or(s.wine.openvr),
        },
    },
    Setting {
        id: "wine.dll_overrides",
        label: "DLL overrides",
        restarts: false,
        hint: no_hint,
        kind: Kind::Field { get: |s| s.wine.dll_overrides.clone(), set: |s, v| s.wine.dll_overrides = v.to_owned() },
    },
    Setting {
        id: "wine.env",
        label: "Environment",
        restarts: false,
        hint: |_| "For every program that cranvr starts, before its own options. Steam does not get them.",
        kind: Kind::Field { get: |s| s.wine.env.clone(), set: |s, v| s.wine.env = v.to_owned() },
    },
];

/// The headset's own settings. The headset applies them, the Mac keeps them. A value that the
/// headset has not told yet shows no option.
const HEADSET_SETTINGS: &[Setting] = &[
    Setting {
        id: "headset_room",
        label: "Room",
        restarts: false,
        hint: |_| "What the headset shows behind its panels while no game runs: your room through its cameras, or the host's scene.",
        kind: Kind::Choice {
            options: |_, _| vec![Opt::new("passthrough", "Passthrough"), Opt::new("scene", "Scene")],
            get: |s| s.headset_room.clone().unwrap_or_default(),
            set: |s, _, v| s.headset_room = Some(v.into()),
        },
    },
    Setting {
        id: "headset_volume",
        label: "Volume",
        restarts: false,
        hint: |_| "How loud the headset plays the sound of the Mac and of games, against the level that the host sends. A soft limiter keeps loud parts clean.",
        kind: Kind::Choice {
            options: |_, _| numbers(&[100, 150, 200, 300], "%"),
            get: |s| s.headset_volume.map(|v| v.to_string()).unwrap_or_default(),
            set: |s, _, v| s.headset_volume = v.parse().ok(),
        },
    },
    Setting {
        id: "headset_interface",
        label: "Interface",
        restarts: false,
        hint: |_| "How the headset draws its menus and panels: in 3D as glowing glass holograms, or as flat panels.",
        kind: Kind::Choice {
            options: |_, _| vec![Opt::new("3d", "3D"), Opt::new("flat", "Flat")],
            get: |s| s.headset_interface.clone().unwrap_or_default(),
            set: |s, _, v| s.headset_interface = Some(v.into()),
        },
    },
    Setting {
        id: "headset_theme",
        label: "Theme",
        restarts: false,
        hint: |_| "The colors of the 3D interface and hand gems. Cyan uses cyan glass. Amber uses violet glass with gold for chosen options.",
        kind: Kind::Choice {
            options: |_, _| vec![Opt::new("cyan", "Cyan"), Opt::new("amber", "Amber")],
            get: |s| s.headset_theme.clone().unwrap_or_default(),
            set: |s, _, v| s.headset_theme = Some(v.into()),
        },
    },
    Setting {
        id: "headset_super_resolution",
        label: "Super resolution",
        restarts: false,
        hint: |_| "Upscales and sharpens the stream on the headset in one GPU pass. Takes effect at once.",
        kind: Kind::Choice {
            options: |_, _| vec![Opt::new("off", "Off"), Opt::new("low", "Low"), Opt::new("medium", "Medium"), Opt::new("high", "High")],
            get: |s| s.headset_super_resolution.clone().unwrap_or_default(),
            set: |s, _, v| s.headset_super_resolution = Some(v.into()),
        },
    },
];

/// Every setting of the app, of every page.
fn settings_table() -> impl Iterator<Item = &'static Setting> {
    STREAM_SETTINGS
        .iter()
        .chain(CONNECTION_SETTINGS)
        .chain(DESKTOP_SETTINGS)
        .chain(RECORDING_SETTINGS)
        .chain(SOUND_SETTINGS)
        .chain(WINE_SETTINGS)
        .chain(HEADSET_SETTINGS)
}

fn setting(id: &str) -> Option<&'static Setting> {
    settings_table().find(|setting| setting.id == id)
}

fn level_label(level: FoveationLevel) -> &'static str {
    match level {
        FoveationLevel::Off => "Off (uniform)",
        FoveationLevel::Low => "Light (wide)",
        FoveationLevel::Medium => "Balanced",
        FoveationLevel::High => "Strong (fast)",
    }
}

/// What the OpenVR choice means, in a game's options and for every program
pub const OPENVR_HINT: &str = "OpenComposite runs an OpenVR game through cranvr's runtime without SteamVR. SteamVR runs the game in SteamVR itself, for a game that needs SteamVR. Install SteamVR from your Steam library first. SteamVR starts with the game and closes after it. Off leaves the game no OpenVR runtime, so a game with an OpenXR mode takes that. An OpenXR game ignores the choice. It applies when the game starts.";
const OPENVR_EVERY_HINT: &str = "OpenComposite runs an OpenVR game through cranvr's runtime without SteamVR. SteamVR runs the game in SteamVR itself, for a game that needs SteamVR. Install SteamVR from your Steam library first. SteamVR starts with the game and closes after it. Off leaves the game no OpenVR runtime, so a game with an OpenXR mode takes that. An OpenXR game ignores the choice. It applies when the game starts. Each game can choose otherwise in its options.";

/// A game's own option, as it stands on the game's page.
struct GameSetting {
    id: &'static str,
    label: &'static str,
    kind: GameKind,
}

enum GameKind {
    Choice { options: fn(&Settings) -> Vec<Opt>, get: fn(&GameOptions) -> String, set: fn(&mut GameOptions, &str) },
    Toggle { get: fn(&GameOptions) -> bool, set: fn(&mut GameOptions, bool) },
    Field { get: fn(&GameOptions) -> String, set: fn(&mut GameOptions, &str) },
}

/// The value of a game's VR system that follows the choice for every program
const AS_SETTINGS: &str = "default";
/// The value of a game's graphics choice that adds no argument: the game draws with what it picks itself
const GAME_S_OWN: &str = "own";

const GAME_SETTINGS: &[GameSetting] = &[
    GameSetting {
        id: "game.render_scale",
        label: "Render size",
        kind: GameKind::Choice {
            options: |s| {
                let mut options = vec![Opt::new(AUTO_SCALE, format!("As in Stream ({}%)", scale_value(s.game_scale)))];
                options.extend(GAME_RENDER_SCALE_CHOICES.iter().map(|pct| Opt::new(pct.to_string(), format!("{pct}%"))));
                options
            },
            get: |o| o.render_scale.map_or_else(|| AUTO_SCALE.to_string(), |pct| pct.to_string()),
            set: |o, v| {
                o.render_scale = if v == AUTO_SCALE {
                    None
                } else {
                    v.parse::<u8>().ok().filter(|pct| GAME_RENDER_SCALE_CHOICES.contains(pct))
                };
            },
        },
    },
    GameSetting {
        id: "game.refresh_rate",
        label: "Refresh rate",
        kind: GameKind::Choice {
            options: |s| {
                let mut options = vec![Opt::new(AUTO_SCALE, format!("As in Stream ({} Hz)", s.fps))];
                options.extend(launch::REFRESH_RATES.iter().map(|hz| Opt::new(hz.to_string(), format!("{hz} Hz"))));
                options
            },
            get: |o| launch::refresh_rate_override(o).map_or_else(|| AUTO_SCALE.to_string(), |hz| hz.to_string()),
            set: |o, v| {
                o.refresh_rate = if v == AUTO_SCALE {
                    None
                } else {
                    v.parse::<u32>().ok().filter(|hz| launch::REFRESH_RATES.contains(hz))
                };
            },
        },
    },
    GameSetting {
        id: "game.graphics",
        label: "Graphics",
        kind: GameKind::Choice {
            options: |_| {
                let mut options = vec![Opt::new(GAME_S_OWN, "Game's own")];
                options.extend(Graphics::ALL.iter().map(|choice| Opt::new(choice.key(), choice.label())));
                options
            },
            get: |o| o.graphics.map_or(GAME_S_OWN, Graphics::key).to_string(),
            set: |o, v| o.graphics = Graphics::from_key(v),
        },
    },
    GameSetting {
        id: "game.window",
        label: "Mac window",
        kind: GameKind::Choice {
            options: |s| {
                let mut options = vec![Opt::new(AS_SETTINGS, format!("As in Settings ({})", launch::window(&s.wine, &GameOptions::default()).label()))];
                options.extend(Window::ALL.iter().map(|choice| Opt::new(choice.key(), choice.label())));
                options
            },
            get: |o| o.window.map_or(AS_SETTINGS, Window::key).to_string(),
            set: |o, v| o.window = Window::from_key(v),
        },
    },
    GameSetting {
        id: "game.openvr",
        label: "OpenVR",
        kind: GameKind::Choice {
            options: |s| {
                let mut options = vec![Opt::new(AS_SETTINGS, format!("As in Settings ({})", s.wine.openvr.label()))];
                options.extend(OpenVr::ALL.iter().map(|choice| Opt::new(choice.key(), choice.label())));
                options
            },
            get: |o| o.openvr.map_or(AS_SETTINGS, OpenVr::key).to_string(),
            // The choice is the user's now, so cranvr's reason goes
            set: |o, v| {
                o.openvr = OpenVr::from_key(v);
                o.openvr_reason.clear();
            },
        },
    },
    GameSetting {
        id: "game.eye_per_pass",
        label: "Each eye in its own pass",
        kind: GameKind::Toggle {
            get: |o| o.eye_per_pass,
            set: |o, on| {
                o.eye_per_pass = on;
                o.eye_per_pass_declined = !on;
                o.eye_per_pass_reason.clear();
                // The two options ask for opposite things
                if on {
                    o.eye_one_pass = false;
                    o.eye_one_pass_reason.clear();
                }
            },
        },
    },
    GameSetting {
        id: "game.eye_one_pass",
        label: "Both eyes in one pass",
        kind: GameKind::Toggle {
            get: |o| !o.eye_per_pass && o.eye_one_pass,
            set: |o, on| {
                o.eye_one_pass = on;
                o.eye_one_pass_declined = !on;
                o.eye_one_pass_reason.clear();
                if on {
                    o.eye_per_pass = false;
                    o.eye_per_pass_reason.clear();
                }
            },
        },
    },
    GameSetting {
        id: "game.legacy_opengl",
        label: "Legacy OpenGL (2.1)",
        kind: GameKind::Toggle {
            get: |o| o.legacy_opengl,
            set: |o, on| o.legacy_opengl = on,
        },
    },
    GameSetting {
        id: "game.dll_overrides",
        label: "Wine DLL overrides",
        kind: GameKind::Field {
            get: |o| o.dll_overrides.clone(),
            set: |o, v| o.dll_overrides = v.to_owned(),
        },
    },
    GameSetting {
        id: "game.steam_app_id",
        label: "Steam app ID",
        kind: GameKind::Field {
            get: |o| o.steam_app_id.clone(),
            // A value that the user changed has no reason of cranvr's any more
            set: |o, v| {
                if v != o.steam_app_id {
                    o.steam_app_id_reason.clear();
                }
                o.steam_app_id = v.to_owned();
            },
        },
    },
    GameSetting {
        id: "game.env",
        label: "Environment",
        kind: GameKind::Field {
            get: |o| o.env.clone(),
            set: |o, v| o.env = v.to_owned(),
        },
    },
    GameSetting {
        id: "game.args",
        label: "Arguments",
        kind: GameKind::Field {
            get: |o| o.args.clone(),
            set: |o, v| o.args = v.to_owned(),
        },
    },
    GameSetting {
        id: "game.vulkan_args",
        label: "Vulkan arguments",
        kind: GameKind::Field {
            get: |o| o.vulkan_args.clone(),
            set: |o, v| o.vulkan_args = v.to_owned(),
        },
    },
    GameSetting {
        id: "game.direct3d_args",
        label: "Direct3D 11 arguments",
        kind: GameKind::Field {
            get: |o| o.direct3d_args.clone(),
            set: |o, v| o.direct3d_args = v.to_owned(),
        },
    },
];

const DLL_OVERRIDES_HINT: &str = "As WINEDLLOVERRIDES takes them, such as winhttp=n,b. The program then loads a winhttp.dll from its own folder before Wine's. Use it only for a mod loader that does not start without it: a loader that patched the game's files already starts twice with it.";
const STEAM_APP_ID_HINT: &str = "The ID that the program's Steam check asks for. A copy of a Steam game needs the ID of the original. Empty: a program in a Steam library gets the ID of its folder's manifest, and any other program gets none. A program with an ID starts Steam first.";
const ENV_HINT: &str = "NAME=value entries, separated by spaces.";
const GRAPHICS_ARGS_HINT: &str = "What the Graphics choice adds for this game, such as +gfx_strAPI VLK. Empty: the argument of the game's engine, when cranvr knows the engine.";

const GRAPHICS_HINT: &str = "For a game that draws with Vulkan or with Direct3D 11 as an argument tells it. Game's own adds no argument. Vulkan runs on the Mac's GPU through MoltenVK, Direct3D 11 through DXMT: try the other one for a game that draws wrong or slowly. cranvr adds the argument of the game's engine when the game's files show the engine. For another game, type the argument under Advanced in the Mac's window. A game that was built without the API does not start with it: its log says so. It applies when the game starts.";

/// The line under a game's graphics choice: which argument the choice adds and where it comes from
fn graphics_line(options: &GameOptions, engine: Option<launch::Engine>) -> String {
    let added = launch::graphics_arguments(options, engine);
    match (options.graphics, engine) {
        (None, Some(engine)) => format!(
            "cranvr found a game of {} ({} next to the program): Vulkan adds {}, Direct3D 11 adds {}.",
            engine.name, engine.sign, engine.vulkan, engine.direct3d
        ),
        (None, None) => String::new(),
        (Some(graphics), _) if added.is_empty() => format!(
            "cranvr does not know the argument for {} of this game. Type it under Advanced in the Mac's window.",
            graphics.label()
        ),
        (Some(graphics), Some(engine)) if added == engine.arguments(graphics) => {
            format!("The game gets {added}, the argument of {} games ({} next to the program).", engine.name, engine.sign)
        }
        (Some(_), _) => format!("The game gets {added}, as typed under Advanced."),
    }
}

const WINDOW_HINT: &str = "The game's own window on the Mac. Small: cranvr gives the game a small window by the arguments of its engine. Game's own: the game picks its window, often one that covers the whole screen. As in Settings: a small window while the game's window on the Mac shows no picture, the game's own while it shows the picture. A Unity game keeps the window of its last start in its settings, so after a small start it opens the small window again with Game's own. For the full screen again, give it -screen-fullscreen 1 with -screen-width and -screen-height of the display under Advanced for one start. It applies when the game starts.";

/// The line under a game's window choice: which arguments the choice adds and why
fn window_line(wine: &launch::WineOptions, options: &GameOptions, engine: Option<launch::Engine>) -> String {
    let small = engine.and_then(|engine| engine.small_window);
    match (launch::window(wine, options), engine, small) {
        (Window::Small, Some(engine), Some(small)) => {
            let why = if wine.mac_window { "" } else { " Its window on the Mac shows no picture, so a full-screen window would only cover the Mac's desktop." };
            format!("The game gets {small}, the small window of {} games ({} next to the program).{why}", engine.name, engine.sign)
        }
        (Window::Small, Some(engine), None) => format!(
            "cranvr knows no arguments of a small window for {} games. The game keeps its own window. Type its arguments under Advanced in the Mac's window.",
            engine.name
        ),
        (Window::Small, None, _) => "cranvr knows no arguments of a small window for this game. The game keeps its own window. Type its arguments under Advanced in the Mac's window.".into(),
        (Window::Own, _, _) if options.window.is_none() => "The game's window on the Mac shows its picture (Settings), so the game keeps its own window.".into(),
        (Window::Own, _, _) => String::new(),
    }
}

const EYE_HINT: &str = "\"Both eyes in one pass\" is on by default so games draw both eyes together at full speed. If an eye stays black, cranvr switches to \"Each eye in its own pass\", which draws each eye apart at a lower frame rate.";

const LEGACY_OPENGL_HINT: &str = "For an older OpenGL game that draws a blank picture. Off by default: a game that asks for no OpenGL version gets OpenGL 4.1 core profile. Turn this on to keep OpenGL 2.1 for fixed-function calls (glBegin, the matrix stack, glLight). Direct3D and Vulkan games ignore it. It applies when the game starts.";

/// Whether the request of a button runs now, as the window's pending request says.
fn busy(model: &Model, request: &pending::Request) -> bool {
    model.pending.as_ref().is_some_and(|p| &p.request == request && p.progress(model, Instant::now()) == pending::Progress::Running)
}

/// Every page, in the order of the console's list. The first one is the console's main page.
pub fn pages(settings: &Settings, model: &Model) -> Vec<Page> {
    let mut pages = vec![
        play_page(settings, model),
        steam_page(model),
        stream_page(settings, model),
        connection_page(settings, model),
        desktop_page(settings, model),
        recording_page(settings, model),
        sound_page(settings, model),
        wine_page(settings, model),
        headset_page(settings, model),
        mac_page(model),
        programs_page(model),
        log_page(model),
    ];
    for game in &model.games {
        if let Some(page) = game_page_of(settings, model, game) {
            pages.push(page);
        }
    }
    pages
}

/// The games, each with Play, Options and Stop while it runs.
fn play_page(settings: &Settings, model: &Model) -> Page {
    let mut items = Vec::new();
    // A Mac that cannot run games yet says so first, with the way to the setup
    if let Some(words) = steam_trouble(model) {
        let mut buttons = Vec::new();
        if model.game_support_outdated {
            let running = model.setup.as_ref().is_some_and(Setup::running);
            buttons.push(Button::run("Update game support", "setup.start").styled(Style::Primary).running("Setting up...", running));
        }
        buttons.push(Button::open("Steam", STEAM));
        items.push(Item::Buttons(Buttons { title: words.into(), buttons, ..Default::default() }));
    }
    items.push(Item::Heading { text: "Games".into() });
    if let Some(status) = game_startup_status(model, Instant::now()) {
        items.push(Item::Text { text: status, tone: Tone::Normal });
    }
    if model.games.is_empty() {
        items.push(Item::Text { text: "No games installed in cranvr's Steam".into(), tone: Tone::Muted });
    }
    for game in &model.games {
        let Some(program) = steam::program(game) else { continue };
        let runs = runs(model, &program);
        let options = settings.launch.get(&program).cloned().unwrap_or_default();
        let vr = launch::openvr(&settings.wine, &options);
        let detail = game_row_detail(vr.label(), settings.game_scale, &options, learned_share(model, &program));
        let mut buttons = Vec::new();
        if game.exe.is_some() {
            let label = if runs { "Playing" } else { "Play" };
            buttons.push(Button::run(label, "game.play").of(program.clone()).styled(Style::Primary).running("Starting...", busy(model, &pending::Request::Play(program.clone()))));
        }
        buttons.push(Button::open("Options", game_page(&program)));
        if runs {
            buttons.push(Button::run("Stop", "steam.stop").styled(Style::Danger).running("Stopping...", busy(model, &pending::Request::StopSteam)));
        }
        items.push(Item::Buttons(Buttons { title: game.name.clone(), detail, buttons, hint: String::new() }));
        items.extend(cloud_note(settings, model, game, &program));
    }
    items.push(Item::Buttons(Buttons {
        buttons: vec![Button::run("Stop Steam and games", "steam.stop").styled(Style::Danger).running("Stopping...", busy(model, &pending::Request::StopSteam))],
        ..Default::default()
    }));
    Page { id: PLAY.into(), title: "Play".into(), short: "Play".into(), listed: true, items }
}

/// What keeps this Mac from running games now, in a few words, or `None` when nothing does.
fn steam_trouble(model: &Model) -> Option<&'static str> {
    if model.setup.as_ref().is_some_and(Setup::running) {
        return Some("The setup of games runs");
    }
    if !model.rosetta || model.steam == SteamState::NoWine {
        return Some("This Mac needs a setup for games");
    }
    if model.game_support_outdated {
        return Some("The game support needs an update");
    }
    match model.steam {
        SteamState::NotInstalled => Some("Steam is not installed"),
        SteamState::NeedsSetup => Some("Steam needs a repair"),
        _ => None,
    }
}

/// Steam and the game support: their state, the setup's steps and the buttons that set up, update,
/// repair, open and stop. The Rosetta step and the Steam sign-in need the Mac: the page says so.
fn steam_page(model: &Model) -> Page {
    let mut items = vec![Item::Heading { text: "Game support".into() }];
    let newest = steam::game_support_expected();
    items.push(match (&model.game_support, model.game_support_outdated, model.steam) {
        (_, _, SteamState::NoWine) => Item::Text { text: "No game support yet: Wine, DXMT and cranvr's runtime are missing".into(), tone: Tone::Warn },
        (Some(version), false, _) => Item::Text { text: format!("Game support version {version}"), tone: Tone::Good },
        (Some(version), true, _) => Item::Text { text: format!("Game support version {version}. Version {newest} is available."), tone: Tone::Warn },
        (None, true, _) => Item::Text { text: format!("The game support is older than version {newest}."), tone: Tone::Warn },
        (None, false, _) => Item::Text { text: "Game support without a version stamp".into(), tone: Tone::Muted },
    });
    if !model.rosetta {
        items.push(Item::Text { text: "Rosetta 2 is missing. Wine needs it. Its install asks for the Mac's password on the Mac.".into(), tone: Tone::Warn });
    }
    items.push(Item::Heading { text: "Steam".into() });
    let (state, tone) = match model.steam {
        SteamState::NoWine => ("Steam waits for the game support", Tone::Muted),
        SteamState::NotInstalled => ("Steam for Windows is not installed", Tone::Warn),
        SteamState::NeedsSetup => ("Steam needs its 64-bit update or web helper repair", Tone::Warn),
        SteamState::Ready if model.steam_running => ("Steam is running", Tone::Good),
        SteamState::Ready => ("Steam is installed and ready", Tone::Good),
    };
    items.push(Item::Text { text: state.into(), tone });
    if model.steam == SteamState::Ready && !model.steam_signed_in {
        items.push(Item::Text { text: "Sign in to Steam once, in the Steam window on the Mac. Steam remembers you after that.".into(), tone: Tone::Warn });
    }
    // The steps of the setup: what each does before it runs, its progress while it runs
    let setup = model.setup.clone().filter(|setup| setup.running() || setup.failed());
    let plan = setup::plan(model.rosetta, model.steam, model.game_support_outdated);
    if setup.is_some() || !plan.is_empty() {
        items.push(Item::Heading { text: "Setup".into() });
    }
    match &setup {
        Some(setup) => {
            for (step, progress) in &setup.steps {
                let (words, tone) = match progress {
                    Progress::Waiting => ("Waiting".to_string(), Tone::Muted),
                    Progress::Working(text) => (text.clone(), Tone::Normal),
                    Progress::Done => ("Done".to_string(), Tone::Good),
                    Progress::Failed(message) => (format!("Failed: {message}"), Tone::Warn),
                };
                items.push(Item::Text { text: format!("{}: {words}", step.title()), tone });
            }
        }
        None => {
            for step in &plan {
                items.push(Item::Text { text: format!("{}: {}", step.title(), step.describe(model.steam)), tone: Tone::Muted });
            }
        }
    }
    let running = setup.as_ref().is_some_and(Setup::running);
    let failed = setup.as_ref().is_some_and(Setup::failed);
    if running || !plan.is_empty() {
        let label = if failed {
            "Retry"
        } else if model.steam == SteamState::NoWine || !model.rosetta {
            "Set up games"
        } else if model.game_support_outdated {
            "Update game support"
        } else if model.steam == SteamState::NeedsSetup {
            "Repair Steam"
        } else {
            "Install Steam"
        };
        let hint = if plan.contains(&setup::Step::Steam) {
            "Keep cranvr open. This takes a few minutes. Steam opens at the end: sign in there once."
        } else if model.steam_running {
            "Keep cranvr open. Steam stops during the update and starts again at the end. Your games and your Steam login stay."
        } else {
            "Keep cranvr open. Steam and running games stop while this runs. Your games and your Steam login stay."
        };
        items.push(Item::Buttons(Buttons { buttons: vec![Button::run(label, "setup.start").styled(Style::Primary).running("Setting up...", running)], hint: hint.into(), ..Default::default() }));
    }
    if model.steam == SteamState::Ready && !running {
        let mut buttons = Vec::new();
        if !model.steam_running {
            buttons.push(Button::run("Open Steam", "steam.open").styled(Style::Primary).running("Opening Steam...", busy(model, &pending::Request::OpenSteam)));
        }
        buttons.push(Button::run("Stop Steam and games", "steam.stop").styled(Style::Danger).running("Stopping...", busy(model, &pending::Request::StopSteam)));
        let hint = "Games on another disk: in the Steam window, open Settings, then Storage, and add a folder on that disk (it sits under Z:\\Volumes). The games installed there show up in the list.";
        items.push(Item::Buttons(Buttons { buttons, hint: hint.into(), ..Default::default() }));
    }
    Page { id: STEAM.into(), title: "Steam and game support".into(), short: "Steam".into(), listed: true, items }
}

/// Human-readable startup and shader-compilation progress while a game launches or waits for its
/// first rendered frame. Returns `None` when idle or after the first game frame arrives.
///
/// Elapsed time is rounded down to 15-second steps so `vr-menu.json` updates rarely.
pub fn game_startup_status(model: &Model, now: Instant) -> Option<String> {
    if let Some(program) = model.game_program.as_deref() {
        if model.game_drew_frame {
            return None;
        }
        let name = model
            .game
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| program_display_name(model, program));
        if model.headset.is_none() {
            return Some(format!("{name} connected to VR. Connect the headset to show frames."));
        }
        let suffix = model
            .game_connected_at
            .and_then(|at| elapsed_bucket(now.saturating_duration_since(at)))
            .map(|text| format!(" ({text})"))
            .unwrap_or_default();
        return Some(format!(
            "{name} connected{suffix}. Waiting for the first frame. First launch can take a few minutes to compile shaders."
        ));
    }
    let pending = model.pending.as_ref()?;
    let pending::Request::Play(program) = &pending.request else {
        return None;
    };
    let progress = pending.progress(model, now);
    if progress == pending::Progress::Done {
        return None;
    }
    let name = program_display_name(model, program);
    let suffix = elapsed_bucket(now.saturating_duration_since(pending.since()))
        .map(|text| format!(" ({text})"))
        .unwrap_or_default();
    if progress == pending::Progress::NoAnswer {
        return Some(format!(
            "Still starting {name}{suffix}. Heavy games compile shaders before opening VR. Press Stop to cancel."
        ));
    }
    if !model.steam_running {
        Some(format!(
            "Starting Steam and Wine for {name}{suffix}. First launch can take a few minutes to compile shaders."
        ))
    } else {
        Some(format!(
            "Starting {name} in Wine{suffix}. First launch can take a few minutes to compile shaders."
        ))
    }
}

fn program_display_name(model: &Model, program: &str) -> String {
    model
        .games
        .iter()
        .find(|game| steam::program(game).as_deref().is_some_and(|path| pending::same_program(path, program)))
        .map(|game| game.name.clone())
        .unwrap_or_else(|| program.rsplit(['\\', '/']).next().unwrap_or(program).to_string())
}

fn elapsed_bucket(elapsed: std::time::Duration) -> Option<String> {
    let secs = elapsed.as_secs();
    if secs < 15 {
        return None;
    }
    let bucket = (secs / 15) * 15;
    let minutes = bucket / 60;
    let rem = bucket % 60;
    Some(match (minutes, rem) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    })
}

/// Whether the game of `program` runs: the host names its program.
fn runs(model: &Model, program: &str) -> bool {
    model.game_program.as_deref().is_some_and(|running| pending::same_program(running, program))
}

/// Auto-learned render scale share of `program`, when `game-sizes.txt` holds an unlocked entry.
fn learned_share(model: &Model, program: &str) -> Option<f32> {
    model.learned_sizes.iter().find(|entry| entry.program.eq_ignore_ascii_case(program)).map(|entry| entry.share)
}

/// Detail line under a game on the Play page: its OpenVR runtime, pinned or auto-scaled render
/// size (as an absolute percent of the headset eye) and pinned refresh rate when set.
fn game_row_detail(vr_label: &str, global_scale: f32, options: &GameOptions, learned: Option<f32>) -> String {
    let mut parts = vec![vr_label.to_string()];
    if let Some(pct) = options.render_scale {
        parts.push(format!("{pct}%"));
    } else if let Some(share) = learned.filter(|&s| s < 0.995) {
        parts.push(format!("{:.0}% auto", share * global_scale * 100.0));
    }
    if let Some(hz) = launch::refresh_rate_override(options) {
        parts.push(format!("{hz} Hz"));
    }
    parts.join(" · ")
}

/// Status line under a game's Refresh rate option describing the pinned stream rate.
fn refresh_rate_line(global_fps: u32, override_fps: Option<u32>) -> String {
    let Some(hz) = override_fps else {
        return String::new();
    };
    if hz == global_fps {
        return format!("Locked to {hz} Hz. This matches the current Stream setting.");
    }
    format!("Switches the stream to {hz} Hz when this game starts. Restores {global_fps} Hz after exit.")
}

/// Status line under a game's Render size option explaining either the fixed lock or the learned scale.
fn render_scale_line(global_scale: f32, manual: Option<u8>, learned: Option<f32>) -> String {
    let global_pct = (global_scale * 100.0).round() as u32;
    if let Some(pct) = manual {
        if u32::from(pct) == global_pct {
            return format!("Locked to {pct}% of the headset eye. Matches Stream; auto-scaling skips this game.");
        }
        return format!("Overrides Stream ({global_pct}%) for this game: renders at {pct}% of the headset eye. Auto-scaling skips this game.");
    }
    let Some(share) = learned else {
        return String::new();
    };
    if share >= 0.995 {
        return format!("Kept at {global_pct}%: a smaller size did not raise frame rate.");
    }
    let eff = (share * global_scale * 100.0).round() as u32;
    format!("Auto-scaled to {eff}% of the headset eye after a slow run.")
}

fn eac_active(settings: &Settings, model: &Model) -> bool {
    match model.headset.as_ref().and_then(|headset| headset.codec) {
        Some(codec) => codec == StreamCodec::Eac,
        None => settings.stream_codec == StreamCodec::Eac,
    }
}

fn recommend_items(settings: &Settings, model: &Model) -> Vec<Item> {
    match &model.recommend {
        crate::recommend::State::Idle => vec![Item::Buttons(Buttons {
            title: "Recommended settings".into(),
            detail: "Measure this Mac and the active link to get Extra reaction and Extra clarity presets.".into(),
            buttons: vec![Button::run("Test for recommended settings", "stream.recommend.test").styled(Style::Primary)],
            hint: "Runs a 2-second GPU and encoder check and inspects the connected USB or Wi-Fi link.".into(),
        })],
        crate::recommend::State::Running => vec![Item::Buttons(Buttons {
            title: "Recommended settings".into(),
            detail: "Measuring this Mac and the active link. This takes about 2 seconds.".into(),
            buttons: vec![Button::run("Test for recommended settings", "stream.recommend.test").styled(Style::Primary).running("Testing...", true)],
            hint: String::new(),
        })],
        crate::recommend::State::Ready(rec) => {
            let mut items = Vec::new();
            for preset in [&rec.reaction, &rec.clarity] {
                let active = preset.settings.matches(settings);
                let buttons = if active {
                    Vec::new()
                } else {
                    vec![Button::run(format!("Apply {}", preset.title.to_lowercase()), "stream.recommend.apply")
                        .of(preset.key)
                        .styled(Style::Primary)]
                };
                items.push(Item::Buttons(Buttons {
                    title: preset.title.into(),
                    detail: preset.summary.clone(),
                    buttons,
                    hint: String::new(),
                }));
                if active {
                    items.push(Item::Text {
                        text: format!("{} settings are active.", preset.title),
                        tone: Tone::Good,
                    });
                }
            }
            items.push(Item::Text {
                text: rec.measurements.clone(),
                tone: Tone::Muted,
            });
            items.push(Item::Buttons(Buttons {
                buttons: vec![Button::run("Test again", "stream.recommend.test")],
                ..Default::default()
            }));
            items
        }
        crate::recommend::State::Failed(err) => vec![
            Item::Text { text: format!("Settings test failed: {err}"), tone: Tone::Warn },
            Item::Buttons(Buttons {
                title: "Recommended settings".into(),
                detail: String::new(),
                buttons: vec![Button::run("Try again", "stream.recommend.test").styled(Style::Primary)],
                hint: String::new(),
            }),
        ],
    }
}

fn stream_page(settings: &Settings, model: &Model) -> Page {
    let mut items = vec![Item::Heading { text: "Stream".into() }];
    items.extend(recommend_items(settings, model));
    let using_eac = eac_active(settings, model);
    for setting in STREAM_SETTINGS {
        // Direct GPU EAC ignores HEVC bitrate caps and 10-bit toggles.
        if using_eac && matches!(setting.id, "mbps" | "ten_bit") {
            continue;
        }
        if setting.id == "game_scale" {
            items.push(Item::Heading { text: "Default game settings".into() });
            items.push(Item::Text {
                text: "Defaults for every game. Override render size or refresh rate per game in Play -> Options.".into(),
                tone: Tone::Muted,
            });
        }
        items.push(setting.item(settings, model));
        if using_eac && setting.id == "stream_codec" {
            items.push(Item::Text {
                text: "Direct GPU EAC sends fixed 11-bit textures. Choose HEVC to set bitrate or 10-bit color.".into(),
                tone: Tone::Muted,
            });
        }
    }
    // The sizes that the host learned for games that stayed below the refresh rate
    let sizes = model
        .learned_sizes
        .iter()
        .map(|entry| format!("{} {:.0}%", entry.name(), entry.share * settings.game_scale * 100.0))
        .collect::<Vec<_>>();
    items.push(Item::Buttons(Buttons {
        title: if sizes.is_empty() { "No learned game sizes".into() } else { format!("Learned: {}", sizes.join(", ")) },
        detail: String::new(),
        buttons: if sizes.is_empty() { Vec::new() } else { vec![Button::run("Forget learned sizes", "sizes.forget")] },
        hint: "Auto-learned render sizes (% of headset eye). Each game can lock its own Render size or reset its learned size in Play -> Options. Locked sizes stay when forgetting learned sizes.".into(),
    }));
    Page { id: STREAM.into(), title: "Stream".into(), short: "Stream".into(), listed: true, items }
}

/// How the stream reaches the headset: the choice, the path that it takes now, the cable's state and
/// the download of the tool that the cable needs.
fn connection_page(settings: &Settings, model: &Model) -> Page {
    let mut items = vec![Item::Heading { text: "Connection".into() }];
    items.extend(CONNECTION_SETTINGS.iter().map(|setting| setting.item(settings, model)));
    if let Some(headset) = &model.headset {
        if let Some(path) = headset.path {
            let words = match path {
                StreamPath::Usb => match headset.link_kbps {
                    Some(kbps) if kbps >= 1_000_000 => {
                        format!("The headset is connected by USB cable ({:.1} Gbps)", f64::from(kbps) / 1_000_000.0)
                    }
                    Some(kbps) => {
                        format!("The headset is connected by USB cable ({:.0} Mbps)", f64::from(kbps) / 1_000.0)
                    }
                    None => "The headset is connected by USB cable".into(),
                },
                StreamPath::WiFi => "The headset is connected over Wi-Fi".into(),
            };
            items.push(Item::Text { text: words, tone: Tone::Good });
            if settings.connection == Connection::Usb && path == StreamPath::WiFi {
                items.push(Item::Text { text: "The USB cable is chosen, but this headset is not on it. Plug it into this Mac.".into(), tone: Tone::Warn });
            }
        }
    }
    let usb = &model.usb;
    if settings.connection.allows_usb() {
        if let Some(blocked) = &usb.blocked {
            items.push(Item::Text { text: blocked.clone(), tone: Tone::Warn });
        }
        if usb.unauthorized {
            items.push(Item::Text { text: "Put on the headset and allow USB debugging.".into(), tone: Tone::Warn });
        }
        if usb.adb.is_none() && usb.looked {
            items.push(Item::Text { text: "The USB cable needs a tool from Google that this Mac does not have.".into(), tone: Tone::Warn });
            let hint = format!("The button downloads Google's Android platform-tools for macOS ({}) from dl.google.com into {}.", crate::usb::TOOLS_SIZE, crate::backend::config_dir().display());
            match &usb.download {
                Download::Working(text) => items.push(Item::Text { text: text.clone(), tone: Tone::Normal }),
                Download::Failed(text) => {
                    items.push(Item::Text { text: text.clone(), tone: Tone::Warn });
                    items.push(Item::Buttons(Buttons { buttons: vec![Button::run("Try again", "usb.download").styled(Style::Primary)], hint, ..Default::default() }));
                }
                Download::Idle => items.push(Item::Buttons(Buttons { buttons: vec![Button::run("Add USB support", "usb.download").styled(Style::Primary)], hint, ..Default::default() })),
            }
        }
    }
    items.push(Item::Text { text: "The headset connects over the USB cable without developer mode. Developer mode adds fallback adb support and recording.".into(), tone: Tone::Muted });
    for note in &model.network {
        items.push(Item::Text { text: note.clone(), tone: Tone::Warn });
    }
    Page { id: CONNECTION.into(), title: "Connection".into(), short: "Connection".into(), listed: true, items }
}

/// The Mac's desktop in the headset, and the permissions that it needs.
fn desktop_page(settings: &Settings, model: &Model) -> Page {
    let mut items = vec![Item::Heading { text: "Mac desktop in VR".into() }];
    for setting in DESKTOP_SETTINGS {
        // Moving the cranvr window into VR applies only while Desktop view runs with an added display
        if setting.id == "window_in_vr" && (!settings.desktop || settings.virtual_display.is_none()) {
            continue;
        }
        // Screen update rate is passed to the host only while Desktop view is enabled.
        if setting.id == "desktop_fps" && !settings.desktop {
            continue;
        }
        items.push(setting.item(settings, model));
        if setting.id == "desktop" && !settings.desktop {
            items.push(Item::Text {
                text: "Desktop view is off. Turn it on or pick a screen below to show Mac displays in VR.".into(),
                tone: Tone::Warn,
            });
        }
    }
    if let Some((ok, message)) = &model.desktop {
        if !ok && !message.is_empty() {
            items.push(Item::Text { text: message.clone(), tone: Tone::Warn });
        }
    }
    items.push(Item::Heading { text: "Permissions".into() });
    for (permission, granted) in crate::run::PERMISSIONS.into_iter().zip(model.permissions) {
        let state = if granted { "allowed" } else { "not allowed" };
        let mut row = Buttons { title: format!("{}: {state}", permission.title()), detail: permission.reason().into(), ..Default::default() };
        if !granted {
            let key = permission_key(permission);
            row.buttons = vec![Button::run("Ask", "permission.ask").of(key).styled(Style::Primary), Button::run("Open Settings", "permission.settings").of(key)];
            row.hint = "macOS asks on the Mac's screen. In System Settings, turn on the switch next to cranvr. After that macOS may ask to quit and reopen cranvr.".into();
        }
        items.push(Item::Buttons(row));
    }
    Page { id: DESKTOP.into(), title: "Mac desktop".into(), short: "Desktop".into(), listed: true, items }
}

fn recording_page(settings: &Settings, model: &Model) -> Page {
    let mut items = vec![Item::Heading { text: "Recording and screenshots".into() }];
    items.extend(RECORDING_SETTINGS.iter().map(|setting| setting.item(settings, model)));
    if settings.sync_headset_captures && model.media_sync_blocked {
        items.push(Item::Text {
            text: "Media read permission is blocked on the headset. Allow Photos and videos in the headset's app settings to sync native captures.".into(),
            tone: Tone::Warn,
        });
    }
    Page { id: RECORDING.into(), title: "Recording".into(), short: "Record".into(), listed: true, items }
}

fn sound_page(settings: &Settings, model: &Model) -> Page {
    let mut items = vec![Item::Heading { text: "Sound".into() }];
    items.extend(SOUND_SETTINGS.iter().map(|setting| setting.item(settings, model)));
    if settings.audio_output.needs_tap() {
        if let Some((false, why)) = &model.audio {
            items.push(Item::Text { text: format!("Sound capture issue: {why}"), tone: Tone::Warn });
        }
    }
    if let MicrophoneSource::Mac { uid, name } = &settings.microphone {
        if !model.input_devices.iter().any(|device| device.uid == *uid) {
            items.push(Item::Text { text: format!("{name} is not connected. Games hear silence until it is."), tone: Tone::Warn });
        }
    }
    Page { id: SOUND.into(), title: "Sound".into(), short: "Sound".into(), listed: true, items }
}

/// The Wine that runs the games and the options of every program that cranvr starts.
fn wine_page(settings: &Settings, model: &Model) -> Page {
    let mut items = vec![Item::Heading { text: "Wine".into() }];
    items.push(Item::Text { text: format!("Wine: {}", steam::engine().display()), tone: Tone::Muted });
    items.push(Item::Text { text: format!("Prefix: {}", steam::prefix().display()), tone: Tone::Muted });
    items.extend(WINE_SETTINGS.iter().map(|setting| setting.item(settings, model)));
    if settings.wine.openvr == OpenVr::SteamVr && model.steam == SteamState::Ready && !model.steamvr_installed {
        items.push(steamvr_install_item());
    }
    Page { id: WINE.into(), title: "Wine".into(), short: "Wine".into(), listed: true, items }
}

fn steamvr_install_item() -> Item {
    Item::Buttons(Buttons {
        title: "SteamVR is not installed".into(),
        detail: "SteamVR mode needs SteamVR in your Steam library.".into(),
        buttons: vec![Button::run("Install SteamVR", "steam.install_steamvr").styled(Style::Primary)],
        hint: "Opens Steam's install dialog for SteamVR on this Mac.".into(),
    })
}

/// The headset's room and volume, which the headset applies and the Mac keeps.
fn headset_page(settings: &Settings, model: &Model) -> Page {
    let mut items = vec![Item::Heading { text: "Headset".into() }];
    items.extend(HEADSET_SETTINGS.iter().map(|setting| setting.item(settings, model)));
    if settings.headset_room.is_none()
        || settings.headset_volume.is_none()
        || settings.headset_interface.is_none()
        || settings.headset_theme.is_none()
        || settings.headset_super_resolution.is_none()
    {
        items.push(Item::Text { text: "The headset tells its own choice when it connects.".into(), tone: Tone::Muted });
    }
    Page { id: HEADSET.into(), title: "Headset".into(), short: "Headset".into(), listed: true, items }
}

/// The Windows programs that the Mac found, with Add and Run once: the headset has no file chooser,
/// so it adds a game from this list. The window lists them too, beside its file chooser.
fn programs_page(model: &Model) -> Page {
    let mut items = vec![Item::Heading { text: "Programs on this Mac".into() }];
    if model.found_programs.is_empty() {
        items.push(Item::Text { text: "No other Windows program in the Steam libraries or in C:\\Games.".into(), tone: Tone::Muted });
    }
    for path in &model.found_programs {
        let folder = path.parent().and_then(|folder| folder.file_name()).map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let file = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let subject = path.display().to_string();
        items.push(Item::Buttons(Buttons {
            title: folder,
            detail: file,
            buttons: vec![Button::run("Add", "programs.add").of(subject.clone()).styled(Style::Primary), Button::run("Run once", "programs.run").of(subject)],
            hint: String::new(),
        }));
    }
    items.push(Item::Text { text: "Add puts the program in the list of games with its own options. Run once starts it as it is.".into(), tone: Tone::Muted });
    Page { id: PROGRAMS.into(), title: "Add a game".into(), short: "Add game".into(), listed: true, items }
}

/// The newest lines of the log, for a minute after the headset asked: the lines change all the
/// time, and the menu goes to the headset at each change.
fn log_page(model: &Model) -> Page {
    let mut items = vec![Item::Heading { text: "Log".into() }];
    if model.log_until.is_some() {
        let lines: Vec<&String> = model.log.iter().rev().take(LOG_LINES).collect();
        for line in lines.into_iter().rev() {
            items.push(Item::Text { text: line.chars().take(140).collect(), tone: Tone::Muted });
        }
    } else {
        items.push(Item::Text { text: "The newest lines of the log show here for a minute.".into(), tone: Tone::Muted });
    }
    items.push(Item::Buttons(Buttons { buttons: vec![Button::run("Show the newest lines", "log.watch")], ..Default::default() }));
    Page { id: LOG.into(), title: "Log".into(), short: "Log".into(), listed: true, items }
}

/// The host, the settings file, the paired headsets and the Mac's addresses.
fn mac_page(model: &Model) -> Page {
    let mut items = vec![Item::Heading { text: "This Mac".into() }];
    items.push(Item::Buttons(Buttons {
        title: if model.running { "The host runs".into() } else { "The host is stopped".into() },
        buttons: vec![Button::run(if model.running { "Restart the host" } else { "Start the host" }, "host.restart")],
        hint: "A new start of the host stops the stream for a moment. The headset reconnects by itself.".into(),
        ..Default::default()
    }));
    if let Some(problem) = &model.settings_problem {
        items.push(Item::Text { text: problem.clone(), tone: Tone::Warn });
        if model.settings_broken {
            items.push(Item::Buttons(Buttons {
                title: "Reset broken settings".into(),
                detail: String::new(),
                buttons: vec![Button::run("Reset settings", "settings.reset").styled(Style::Danger)],
                hint: "This moves the unreadable file to app.json.broken and writes the standard settings.".into(),
            }));
        }
    }
    match &model.native {
        None => items.push(Item::Text { text: "The host tells which headsets are paired while it runs.".into(), tone: Tone::Normal }),
        Some(native) if native.paired.is_empty() => items.push(Item::Text { text: "No headset is paired yet.".into(), tone: Tone::Normal }),
        Some(native) => {
            items.push(Item::Heading { text: "Paired headsets".into() });
            for headset in &native.paired {
                let duplicate = native.paired.iter().filter(|other| other.name == headset.name).count() > 1;
                let detail = if duplicate { headset.key.get(..8).unwrap_or(&headset.key).to_string() } else { String::new() };
                items.push(Item::Buttons(Buttons {
                    title: headset.name.clone(),
                    detail,
                    buttons: vec![Button::run("Forget", "pairing.forget").of(headset.key.clone()).styled(Style::Danger)],
                    hint: String::new(),
                }));
            }
            items.push(Item::Text { text: "A forgotten headset must pair again with Allow on this Mac.".into(), tone: Tone::Muted });
        }
    }
    let port = model.native.as_ref().map_or(crate::backend::native_port(), |native| native.port);
    let addresses: Vec<String> = model.lan.iter().map(|ip| format!("{ip}:{port}")).collect();
    items.push(Item::Text {
        text: if addresses.is_empty() { "This Mac has no address on a local network.".into() } else { format!("Addresses of this Mac: {}", addresses.join(", ")) },
        tone: Tone::Muted,
    });
    Page { id: MAC.into(), title: "This Mac".into(), short: "Mac".into(), listed: true, items }
}

/// A game's page: its VR system, the eye options and what it starts with. `None` for a game whose
/// program cranvr does not know.
fn game_page_of(settings: &Settings, model: &Model, game: &Game) -> Option<Page> {
    let program = steam::program(game)?;
    let mut page = options_page(settings, model, &program);
    page.title = game.name.clone();
    let runs = runs(model, &program);
    let mut buttons = Vec::new();
    if game.exe.is_some() {
        buttons.push(Button::run(if runs { "Playing" } else { "Play" }, "game.play").of(program.clone()).styled(Style::Primary).running("Starting...", busy(model, &pending::Request::Play(program.clone()))));
    }
    if runs {
        buttons.push(Button::run("Stop", "steam.stop").styled(Style::Danger).running("Stopping...", busy(model, &pending::Request::StopSteam)));
    }
    // A game that the user added has no Steam manifest: only the list holds it
    if game.app_id.is_empty() {
        buttons.push(Button::run("Remove", "game.remove").of(program.clone()).styled(Style::Danger));
    }
    if !buttons.is_empty() {
        page.items.push(Item::Buttons(Buttons { buttons, ..Default::default() }));
    }
    page.items.extend(cloud_note(settings, model, game, &program));
    Some(page)
}

/// The words about the game's Steam Cloud files under its row: files that are not on this Mac yet, their download
/// or a start that did not happen (steam_cloud.rs).
fn cloud_note(settings: &Settings, model: &Model, game: &Game, program: &str) -> Option<Item> {
    let app_id = steam::app_id(settings.launch.get(program), Some(&game.app_id))?;
    let text = model.cloud.get(&app_id)?;
    Some(Item::Text { text: text.clone(), tone: Tone::Warn })
}

/// The launch options of the program `program` as a page: its VR system, the eye options, cranvr's
/// reasons and what the program starts with. A game's page has them, and so has the program that the
/// window started last with "Choose a program".
pub fn options_page(settings: &Settings, model: &Model, program: &str) -> Page {
    let options = settings.launch.get(program).cloned().unwrap_or_default();
    // The engine of a game in the list was found with the list. The program that the window started last
    // gets a look at its folder.
    let engine = match model.games.iter().find(|game| steam::program(game).as_deref() == Some(program)) {
        Some(game) => game.engine,
        None if settings.game.starts_with('/') => launch::engine(std::path::Path::new(&settings.game)),
        None => None,
    };
    let mut items = vec![Item::Heading { text: "Overrides for this game".into() }];
    for setting in GAME_SETTINGS {
        if setting.id == "game.graphics" {
            items.push(Item::Heading { text: "Compatibility".into() });
        }
        items.push(match &setting.kind {
            GameKind::Choice { options: offered, get, .. } => Item::Choice(Choice {
                id: setting.id.into(),
                subject: Some(program.to_string()),
                label: setting.label.into(),
                options: offered(settings),
                value: get(&options),
                hint: match setting.id {
                    "game.render_scale" => RENDER_SCALE_HINT.into(),
                    "game.refresh_rate" => REFRESH_RATE_HINT.into(),
                    "game.openvr" => OPENVR_HINT.into(),
                    "game.graphics" => GRAPHICS_HINT.into(),
                    "game.window" => WINDOW_HINT.into(),
                    _ => String::new(),
                },
                restarts: false,
                shape: ChoiceShape::Keys,
            }),
            GameKind::Toggle { get, .. } => Item::Toggle(Toggle {
                id: setting.id.into(),
                subject: Some(program.to_string()),
                label: setting.label.into(),
                on: get(&options),
                hint: match setting.id {
                    "game.eye_one_pass" => EYE_HINT.into(),
                    "game.legacy_opengl" => LEGACY_OPENGL_HINT.into(),
                    _ => String::new(),
                },
                restarts: false,
            }),
            GameKind::Field { get, .. } => Item::Field(Field {
                id: setting.id.into(),
                subject: Some(program.to_string()),
                label: setting.label.into(),
                value: get(&options),
                hint: match setting.id {
                    "game.dll_overrides" => DLL_OVERRIDES_HINT.into(),
                    "game.steam_app_id" => STEAM_APP_ID_HINT.into(),
                    "game.env" => ENV_HINT.into(),
                    "game.direct3d_args" => GRAPHICS_ARGS_HINT.into(),
                    _ => String::new(),
                },
            }),
        });
        // cranvr's reason for a value that it chose stands under the setting
        let learned = learned_share(model, program);
        let reason = match setting.id {
            "game.render_scale" => render_scale_line(settings.game_scale, options.render_scale, learned),
            "game.refresh_rate" => refresh_rate_line(settings.fps, launch::refresh_rate_override(&options)),
            "game.graphics" => graphics_line(&options, engine),
            "game.window" => window_line(&settings.wine, &options, engine),
            "game.openvr" if options.openvr.is_some() => options.openvr_reason.clone(),
            "game.eye_per_pass" if options.eye_per_pass => options.eye_per_pass_reason.clone(),
            "game.eye_one_pass" if options.eye_one_pass => options.eye_one_pass_reason.clone(),
            "game.steam_app_id" if !options.steam_app_id.is_empty() => options.steam_app_id_reason.clone(),
            _ => String::new(),
        };
        if !reason.is_empty() {
            items.push(Item::Text { text: reason, tone: Tone::Muted });
        }
        if setting.id == "game.render_scale" && options.render_scale.is_none() && learned.is_some() {
            items.push(Item::Buttons(Buttons {
                buttons: vec![Button::run("Reset learned size", "game.size.forget").of(program.to_string())],
                ..Default::default()
            }));
        }
    }
    if launch::openvr(&settings.wine, &options) == OpenVr::SteamVr && model.steam == SteamState::Ready && !model.steamvr_installed {
        items.push(steamvr_install_item());
    }
    let summary = launch::summary(&settings.wine, &options, engine);
    items.push(Item::Text { text: if summary.is_empty() { "The game starts with nothing added.".into() } else { format!("The game starts with: {summary}") }, tone: Tone::Muted });
    Page { id: game_page(program), title: program.rsplit('\\').next().unwrap_or(program).to_string(), short: "Options".into(), listed: false, items }
}

/// Whether `program` has launch options that a request may change: a game's program, or the program
/// that the window started last.
fn known_program(settings: &Settings, games: &[Game], program: &str) -> bool {
    games.iter().any(|game| steam::program(game).as_deref() == Some(program))
        || (settings.game.starts_with('/') && steam::mac_to_windows(std::path::Path::new(&settings.game)) == program)
}

/// What a request asks of the caller besides the new settings.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Starts this game, as its Play button does
    Play(Game),
    /// Ends every game and Steam
    StopAll,
    /// Forgets the render sizes that the host learned
    ForgetSizes,
    /// Forgets the auto-learned render size for a single game program
    ForgetGameSize(String),
    /// Writes manually locked per-game render sizes to `game-sizes.txt` and `game-sizes-locked.txt`
    SyncGameSizes,
    /// Runs the steps of the setup that this Mac needs: Rosetta, the game support, Steam
    Setup,
    /// Starts Steam
    OpenSteam,
    /// Opens Steam's install dialog for SteamVR (app 250820)
    InstallSteamVr,
    /// Moves an unreadable `app.json` aside to `app.json.broken` and restores standard settings
    ResetBrokenSettings,
    /// Tells a running host the Connection choice
    TellConnection(Connection),
    /// Downloads Google's platform-tools for the USB cable
    DownloadUsb,
    /// Starts the host again with the saved settings: the headset reconnects by itself
    RestartHost,
    /// Shows macOS's prompt for a permission on the Mac's screen
    AskPermission(Permission),
    /// Opens System Settings at a permission's pane on the Mac's screen
    PermissionSettings(Permission),
    /// Hands a press on the headset's own page to the headset
    ToHeadset(Request),
    /// Adds a program that the Mac found to the games
    AddProgram(std::path::PathBuf),
    /// Starts a program that the Mac found once
    RunProgram(std::path::PathBuf),
    /// The log page carries the newest lines for a while
    WatchLog,
    /// Starts a recording of what the headset shows, or stops the one that runs (see recorder.rs)
    ToggleRecording,
    /// Starts a Mac-side cropped video recording of one display rectangle (`[u0, v0, u1, v1]`)
    StartCropRecording { stream: u8, bounds_uv: [f32; 4] },
    /// Takes a headset screenshot on the Mac (see recorder.rs)
    TakeScreenshot,
    /// Updates capture source and native headset capture auto-sync without restarting the host
    SetCaptureConfig(CaptureSource, bool),
    /// Forgets the paired headset with this key in the running host
    ForgetPairing(String),
    /// Tells the host whether the Mac window shows the Headset card and wants the headset's counters
    SetHeadsetCounters(bool),
    /// Runs the hardware and link benchmark to recommend stream settings
    TestRecommendedSettings,
    /// Updates the running host's `runtime-control.txt` render scale live without restarting
    TellGameScale(f32),
    /// Updates the running host's audio output route live without restarting
    TellAudioOutput(AudioOutput),
}

/// What a request did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Outcome {
    /// The settings changed: save them
    pub changed: bool,
    /// The change needs a new start of the host
    pub restart: bool,
    pub effects: Vec<Effect>,
    /// The request that runs from now on, for the button that asked for it
    pub pending: Option<pending::Request>,
    /// Why the app did nothing, for the window and the console
    pub refused: Option<String>,
}

impl Outcome {
    fn refused(why: String) -> Self {
        Self { refused: Some(why), ..Default::default() }
    }
}

/// Applies a press of either app to `settings`. `model` is the app's state: its games and the Mac's
/// devices. The caller saves the settings when the outcome says that they changed, and does its
/// effects.
pub fn apply(settings: &mut Settings, model: &Model, request: &Request) -> Outcome {
    let games = &model.games;
    // Whether the Mac window shows the Headset card and wants the headset's own counters
    if let Request::Set { id, subject: None, value } = request {
        if id == "headset.counters" {
            return match value.as_str() {
                ON => Outcome { effects: vec![Effect::SetHeadsetCounters(true)], ..Default::default() },
                OFF => Outcome { effects: vec![Effect::SetHeadsetCounters(false)], ..Default::default() },
                _ => Outcome::refused(format!("headset.counters has no choice {value}")),
            };
        }
    }
    // The headset's own page belongs to the headset: the press goes there
    if request.id().starts_with("headset.") {
        return Outcome { effects: vec![Effect::ToHeadset(request.clone())], ..Default::default() };
    }
    match request {
        Request::Set { id, subject: None, value } if id == "controls" => match cranvr_common::controls::Controls::from_json(value) {
            Some(controls) => {
                let changed = settings.controls != controls;
                settings.controls = controls;
                Outcome { changed, ..Default::default() }
            }
            None => Outcome::refused("The headset sent controls that cranvr cannot read".into()),
        },
        Request::Set { id, subject: None, value } => {
            let Some(setting) = setting(id) else {
                return Outcome::refused(format!("cranvr has no setting {id}"));
            };
            let before = settings.clone();
            if !setting.set(settings, model, value) {
                return Outcome::refused(format!("{} has no choice {value}", setting.label));
            }
            let changed = *settings != before;
            let crosses_panel = setting.id == "game_scale" && (before.game_scale > 1.005) != (settings.game_scale > 1.005);
            let audio_headset_changed = setting.id == "audio_output"
                && before.audio_output.sends_to_headset() != settings.audio_output.sends_to_headset();
            // Connection, Recording, live audio muting and Default render size (up to 100%) apply live.
            // Crossing the 100% / 125% panel boundary or toggling headset audio restarts the host.
            let effects = if changed && setting.id == "connection" {
                vec![Effect::TellConnection(settings.connection)]
            } else if changed && matches!(setting.id, "capture_source" | "sync_headset_captures") {
                vec![Effect::SetCaptureConfig(settings.capture_source, settings.sync_headset_captures)]
            } else if changed && setting.id == "audio_output" && !audio_headset_changed {
                vec![Effect::TellAudioOutput(settings.audio_output)]
            } else if changed && setting.id == "game_scale" && crosses_panel {
                vec![Effect::SyncGameSizes]
            } else if changed && setting.id == "game_scale" {
                vec![Effect::TellGameScale(settings.game_scale), Effect::SyncGameSizes]
            } else {
                Vec::new()
            };
            let live_setting = match setting.id {
                "mbps" | "ten_bit" => !eac_active(settings, model),
                "desktop_fps" => settings.desktop,
                _ => true,
            };
            Outcome {
                changed,
                restart: changed && ((setting.restarts && live_setting) || crosses_panel || audio_headset_changed),
                effects,
                ..Default::default()
            }
        }
        Request::Set { id, subject: Some(program), value } => {
            let Some(setting) = GAME_SETTINGS.iter().find(|setting| setting.id == id) else {
                return Outcome::refused(format!("cranvr has no game setting {id}"));
            };
            if !known_program(settings, games, program) {
                return Outcome::refused(format!("cranvr knows no game with the program {program}"));
            }
            let mut options = settings.launch.get(program).cloned().unwrap_or_default();
            let ok = match &setting.kind {
                GameKind::Choice { options: offered, set, .. } => {
                    let ok = offered(settings).iter().any(|option| option.value == *value);
                    if ok {
                        set(&mut options, value);
                    }
                    ok
                }
                GameKind::Toggle { set, .. } => {
                    let ok = value == ON || value == OFF;
                    if ok {
                        set(&mut options, value == ON);
                    }
                    ok
                }
                GameKind::Field { set, .. } => {
                    set(&mut options, value.trim());
                    true
                }
            };
            if !ok {
                return Outcome::refused(format!("{} has no choice {value}", setting.label));
            }
            let before = settings.launch.clone();
            // Options equal to the defaults leave no entry
            if options.is_default() {
                settings.launch.remove(program);
            } else {
                settings.launch.insert(program.clone(), options);
            }
            let changed = settings.launch != before;
            let effects = if changed && setting.id == "game.render_scale" {
                vec![Effect::SyncGameSizes]
            } else {
                Vec::new()
            };
            Outcome { changed, effects, ..Default::default() }
        }
        Request::Run { id, subject } if id.starts_with("programs.") => {
            // Only a program that the Mac found itself: a request names no other path to start
            match model.found_programs.iter().find(|path| Some(path.display().to_string().as_str()) == subject.as_deref()) {
                Some(path) if id == "programs.add" => Outcome { effects: vec![Effect::AddProgram(path.clone())], ..Default::default() },
                Some(path) if id == "programs.run" => Outcome { effects: vec![Effect::RunProgram(path.clone())], ..Default::default() },
                Some(_) => Outcome::refused(format!("cranvr has no action {id}")),
                None => Outcome::refused("cranvr found no such program on this Mac".into()),
            }
        }
        Request::Run { id, subject } if id == "pairing.forget" => {
            match model.native.as_ref().and_then(|native| native.paired.iter().find(|headset| Some(headset.key.as_str()) == subject.as_deref())) {
                Some(headset) => Outcome { effects: vec![Effect::ForgetPairing(headset.key.clone())], ..Default::default() },
                None => Outcome::refused("That headset is not paired with this Mac".into()),
            }
        }
        Request::Run { id, subject } => run(settings, model, id, subject.as_deref()),
    }
}

/// The permission that a request names by its key
fn permission_of(key: Option<&str>) -> Option<Permission> {
    crate::run::PERMISSIONS.into_iter().find(|permission| Some(permission_key(*permission)) == key)
}

fn permission_key(permission: Permission) -> &'static str {
    match permission {
        Permission::ScreenRecording => "screen_recording",
        Permission::SystemAudio => "system_audio",
        Permission::Accessibility => "accessibility",
    }
}

fn run(settings: &mut Settings, model: &Model, id: &str, subject: Option<&str>) -> Outcome {
    let games = &model.games;
    let game = || subject.and_then(|program| games.iter().find(|game| steam::program(game).as_deref() == Some(program)));
    match id {
        "game.play" => match game() {
            Some(game) if game.exe.is_some() => {
                if model.game_support_outdated {
                    return Outcome::refused(steam::GAME_SUPPORT_OUTDATED_MESSAGE.into());
                }
                let program = steam::program(game).unwrap_or_default();
                if runs(model, &program) || busy(model, &pending::Request::Play(program.clone())) {
                    return Outcome::default();
                }
                if model.pending.as_ref().is_some_and(|p| {
                    matches!(p.request, pending::Request::Play(_)) && p.progress(model, Instant::now()) == pending::Progress::Running
                }) {
                    return Outcome::refused("Another game is already starting. Wait for it or press Stop first.".into());
                }
                if model.game_program.is_some() {
                    return Outcome::refused("A game is already running. Press Stop first.".into());
                }
                Outcome { effects: vec![Effect::Play(game.clone())], pending: Some(pending::Request::Play(program)), ..Default::default() }
            }
            _ => Outcome::refused(format!("The console asked for {}, which is not installed", subject.unwrap_or("a game"))),
        },
        "steam.stop" => {
            if busy(model, &pending::Request::StopSteam) {
                return Outcome::default();
            }
            Outcome { effects: vec![Effect::StopAll], pending: Some(pending::Request::StopSteam), ..Default::default() }
        }
        "sizes.forget" => Outcome { effects: vec![Effect::ForgetSizes], ..Default::default() },
        "game.size.forget" => match subject {
            Some(program) if known_program(settings, games, program) => {
                Outcome { effects: vec![Effect::ForgetGameSize(program.to_string())], ..Default::default() }
            }
            _ => Outcome::refused(format!("cranvr knows no game with the program {}", subject.unwrap_or("without a path"))),
        },
        "setup.start" => {
            if model.setup.as_ref().is_some_and(Setup::running) {
                return Outcome::default();
            }
            Outcome { effects: vec![Effect::Setup], ..Default::default() }
        }
        "steam.open" => {
            if model.game_support_outdated {
                return Outcome::refused(steam::GAME_SUPPORT_OUTDATED_MESSAGE.into());
            }
            if model.steam_running || busy(model, &pending::Request::OpenSteam) {
                return Outcome::default();
            }
            Outcome { effects: vec![Effect::OpenSteam], pending: Some(pending::Request::OpenSteam), ..Default::default() }
        }
        "steam.install_steamvr" => Outcome { effects: vec![Effect::InstallSteamVr], ..Default::default() },
        "settings.reset" => Outcome { effects: vec![Effect::ResetBrokenSettings], ..Default::default() },
        "usb.download" => Outcome { effects: vec![Effect::DownloadUsb], ..Default::default() },
        "host.restart" => Outcome { effects: vec![Effect::RestartHost], ..Default::default() },
        "stream.recommend.test" => {
            if matches!(model.recommend, crate::recommend::State::Running) {
                return Outcome::default();
            }
            if model.game.is_some() || model.game_program.is_some() {
                return Outcome::refused("Stop the running game before testing for recommended settings.".into());
            }
            Outcome { effects: vec![Effect::TestRecommendedSettings], ..Default::default() }
        }
        "stream.recommend.apply" => match &model.recommend {
            crate::recommend::State::Ready(rec) => {
                let key = subject.unwrap_or("clarity");
                let Some(preset) = rec.preset(key) else {
                    return Outcome::refused(format!("cranvr has no preset {key}"));
                };
                let using_eac = eac_active(settings, model);
                let applied = preset.settings.apply_to(settings);
                let restart = applied.needs_restart(using_eac);
                let mut effects = Vec::new();
                if applied.game_scale_changed {
                    effects.push(Effect::SyncGameSizes);
                    if !restart {
                        effects.push(Effect::TellGameScale(settings.game_scale));
                    }
                }
                Outcome { changed: applied.changed, restart, effects, ..Default::default() }
            }
            _ => Outcome::refused("Run the recommended settings test first.".into()),
        },
        "log.watch" => Outcome { effects: vec![Effect::WatchLog], ..Default::default() },
        "recording.toggle" => Outcome { effects: vec![Effect::ToggleRecording], ..Default::default() },
        "recording.crop" => match parse_crop_subject(subject) {
            Some((stream, bounds_uv)) => Outcome { effects: vec![Effect::StartCropRecording { stream, bounds_uv }], ..Default::default() },
            None => Outcome::refused("cranvr could not read the display crop bounds".into()),
        },
        "screenshot.take" => Outcome { effects: vec![Effect::TakeScreenshot], ..Default::default() },
        "permission.ask" | "permission.settings" => match permission_of(subject) {
            Some(permission) if id == "permission.ask" => Outcome { effects: vec![Effect::AskPermission(permission)], ..Default::default() },
            Some(permission) => Outcome { effects: vec![Effect::PermissionSettings(permission)], ..Default::default() },
            None => Outcome::refused(format!("cranvr has no permission {}", subject.unwrap_or("without a name"))),
        },
        "game.remove" => match game() {
            Some(game) if game.app_id.is_empty() => {
                let exe = game.exe.clone().unwrap_or_default();
                steam::remove_game(settings, &exe);
                Outcome { changed: true, ..Default::default() }
            }
            _ => Outcome::refused("Only a game that you added from a folder can be removed".into()),
        },
        _ => Outcome::refused(format!("cranvr has no action {id}")),
    }
}

/// Parses `"stream,u0,v0,u1,v1"` sent by `CutoutOverlay` in `Record crop` mode.
fn parse_crop_subject(subject: Option<&str>) -> Option<(u8, [f32; 4])> {
    cranvr_host_core::parse_crop_subject(subject)
}

#[cfg(test)]
#[path = "pages_tests.rs"]
mod tests;
