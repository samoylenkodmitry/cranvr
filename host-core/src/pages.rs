//! Canonical CranVR menu pages and request applicator shared by macOS `cranvr-app`,
//! bare-metal `cranos`, and Linux hosts.
//!
//! Every setting, 3D hologram `ChoiceShape`, hint, recommendation preset, game option,
//! and action lives here once so the headset console and host windows stay 100% identical
//! across operating systems.

use crate::{
    app_model::{
        same_program, setup_plan, AppModel, AppSettings, Connection, GameEntry, HostPlatform,
        MicrophoneSource, PendingProgress, PendingRequest, PermissionKind, SetupProgress,
        SetupState, SetupStep, SteamState, UsbDownload,
    },
    launch::{self, Engine, GameOptions, Graphics, OpenVr, Window, WineOptions},
    recommend::{RecommendState, StreamPath},
    CaptureSource,
};
use cranvr_common::{
    audio::AudioOutput,
    codec::StreamCodec,
    foveation::FoveationLevel,
    menu::{
        Button, Buttons, Choice, ChoiceShape, Field, Item, Opt, Page, Request, Style, Toggle, Tone,
        OFF, ON,
    },
};
use std::path::PathBuf;

/// The id of the page of games, which the console shows first.
pub const PLAY: &str = "play";
pub const STEAM: &str = "steam";
pub const STREAM: &str = "stream";
pub const CONNECTION: &str = "connection";
pub const DESKTOP: &str = "desktop";
pub const RECORDING: &str = "recording";
pub const SOUND: &str = "sound";
pub const WINE: &str = "wine";
pub const MAC: &str = "mac";
pub const HOST: &str = "host";
pub const HEADSET: &str = "headset";
pub const PROGRAMS: &str = "programs";
pub const LOG: &str = "log";
/// The most programs that the page of found programs lists.
pub const FOUND_PROGRAMS: usize = 24;
/// The lines that the log page carries.
pub const LOG_LINES: usize = 14;
/// The id of a game's page: this prefix and the game's program.
pub const GAME_PAGE: &str = "game:";

/// The id of the page of a game's options.
pub fn game_page(program: &str) -> String {
    format!("{GAME_PAGE}{program}")
}

/// A setting of the app, as it stands in the pages.
struct Setting {
    id: &'static str,
    label: &'static str,
    restarts: bool,
    hint: fn(&AppSettings, HostPlatform) -> String,
    kind: Kind,
}

enum Kind {
    Choice {
        options: fn(&AppSettings, &AppModel) -> Vec<Opt>,
        get: fn(&AppSettings) -> String,
        set: fn(&mut AppSettings, &AppModel, &str),
    },
    Toggle {
        get: fn(&AppSettings) -> bool,
        set: fn(&mut AppSettings, bool),
    },
    Field {
        get: fn(&AppSettings) -> String,
        set: fn(&mut AppSettings, &str),
    },
}

impl Setting {
    fn item(&self, settings: &AppSettings, model: &AppModel) -> Item {
        let hint = (self.hint)(settings, model.platform);
        let label = match (self.id, model.platform) {
            ("wine.mac_window", HostPlatform::Mac) => String::from(self.label),
            ("wine.mac_window", platform) => {
                format!("Game window on {} shows the picture", platform.noun())
            }
            _ => String::from(self.label),
        };
        match &self.kind {
            Kind::Choice { options, get, .. } => Item::Choice(Choice {
                id: self.id.into(),
                subject: None,
                label,
                options: options(settings, model),
                value: get(settings),
                hint,
                restarts: self.restarts,
                shape: shape_of(self.id),
            }),
            Kind::Toggle { get, .. } => Item::Toggle(Toggle {
                id: self.id.into(),
                subject: None,
                label,
                on: get(settings),
                hint,
                restarts: self.restarts,
            }),
            Kind::Field { get, .. } => Item::Field(Field {
                id: self.id.into(),
                subject: None,
                label,
                value: get(settings),
                hint,
            }),
        }
    }

    fn set(&self, settings: &mut AppSettings, model: &AppModel, value: &str) -> bool {
        match &self.kind {
            Kind::Choice { options, set, .. } => {
                if !options(settings, model)
                    .iter()
                    .any(|option| option.value == value)
                {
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

fn no_hint(_: &AppSettings, _: HostPlatform) -> String {
    String::new()
}

fn numbers<T: ToString>(values: &[T], unit: &str) -> Vec<Opt> {
    values
        .iter()
        .map(|value| Opt::new(value.to_string(), format!("{}{unit}", value.to_string())))
        .collect()
}

const MBPS_CHOICES: [u32; 6] = [50, 100, 150, 200, 250, 300];
const GAME_SCALE_CHOICES: [f32; 6] = [0.5, 0.6, 0.7, 0.85, 1.0, 1.25];
const GAME_RENDER_SCALE_CHOICES: [u8; 7] = [40, 50, 60, 70, 85, 100, 125];
const FLOOR_HEIGHT_CM_CHOICES: [(&str, &str); 6] = [
    ("stage", "Headset stage floor (Auto)"),
    ("150", "1.50 m"),
    ("165", "1.65 m"),
    ("175", "1.75 m"),
    ("185", "1.85 m"),
    ("195", "1.95 m"),
];
const AUTO_SCALE: &str = "auto";
const RENDER_SCALE_HINT: &str = "Render size for this game as a percent of the headset recommended eye (100% is 1680x1760 on Quest 3; 125% matches the 2064x2162 panel with foveated HEVC). Applies when the game starts. As in Stream follows Default render size and Auto-scale slow games. Picking a percentage locks this game to that exact size.";
const REFRESH_RATE_HINT_MAC: &str = "Stream refresh rate for this game. Applies when the game starts from Play. As in Stream follows Refresh rate in Stream settings. A lower rate gives the Mac more time for each frame on a heavy game. The host restarts briefly when the rate differs from the active stream and restores Stream settings after exit.";
const REFRESH_RATE_HINT_HOST: &str = "Stream refresh rate for this game. Applies when the game starts from Play. As in Stream follows Refresh rate in Stream settings. A lower rate gives the host GPU more time for each frame on a heavy game.";

fn scale_value(scale: f32) -> String {
    format!("{:.0}", scale * 100.0)
}

fn foveation_hint(settings: &AppSettings, _: HostPlatform) -> String {
    match settings.foveation_level {
        FoveationLevel::Off => match settings.stream_codec {
            StreamCodec::Hevc | StreamCodec::Auto => "Every pixel keeps full edge detail up to 1680 px wide per eye. Encoding adds latency and uses more GPU time.".into(),
            StreamCodec::Eac => "Every pixel keeps full edge detail up to 1680 px wide per eye. Direct GPU textures exceed the USB 3 byte budget with foveation off.".into(),
        },
        FoveationLevel::Low => "The center stays sharp across a wide area with light edge compression. Each frame takes about 2 ms longer to encode than Balanced.".into(),
        FoveationLevel::Medium => "The center stays sharp with moderate edge compression. This balances wide clarity with low latency.".into(),
        FoveationLevel::High => "The center keeps full sharpness while edges compress strongly for the lowest latency and highest bitrate per center pixel. This is the default.".into(),
    }
}

fn mbps_hint(settings: &AppSettings, _: HostPlatform) -> String {
    match settings.stream_codec {
        StreamCodec::Hevc => "This sets the top HEVC bitrate. The host adjusts the rate for the link. Lower caps reduce latency. Higher caps keep more detail.".into(),
        StreamCodec::Auto => "This sets the top HEVC bitrate. Auto picks direct GPU EAC textures on foveated USB 3 links of 2 Gbps or faster. EAC ignores this bitrate cap.".into(),
        StreamCodec::Eac => "This applies to HEVC only. Direct GPU EAC ignores this bitrate cap.".into(),
    }
}

fn ten_bit_hint(settings: &AppSettings, _: HostPlatform) -> String {
    match settings.stream_codec {
        StreamCodec::Hevc => "This encodes eye frames in 10-bit HEVC (Main10). It removes banding in dark fog at roughly 0.2 to 0.5 ms extra encode and decode time.".into(),
        StreamCodec::Auto => "This applies to HEVC only. Auto picks 11-bit direct GPU EAC textures on foveated USB 3 links of 2 Gbps or faster.".into(),
        StreamCodec::Eac => "This applies to HEVC only. Direct GPU EAC always sends 11-bit textures.".into(),
    }
}

/// The objects of a setting's options in the headset's 3D console (#111).
fn shape_of(id: &str) -> ChoiceShape {
    match id {
        "fps" => ChoiceShape::Arc,
        "mbps" => ChoiceShape::Gems,
        "foveation_level" | "headset_super_resolution" => ChoiceShape::Petals,
        "game_scale" => ChoiceShape::Cubes,
        "game_msaa_limit" | "vr.floor_height" => ChoiceShape::Stepper,
        _ => ChoiceShape::Keys,
    }
}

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
        hint: |_, _| "Auto picks 11-bit direct GPU EAC textures on USB 3 links of 2 Gbps or faster when the frame fits the USB 3 byte budget (including 100% and 125% with Strong foveation). Auto picks HEVC for wider foveation or over Wi-Fi. Direct GPU skips video encoding and decoding to reduce latency.".into(),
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
        kind: Kind::Toggle {
            get: |s| s.ten_bit,
            set: |s, on| s.ten_bit = on,
        },
    },
    Setting {
        id: "foveation_level",
        label: "Edge foveation",
        restarts: true,
        hint: foveation_hint,
        kind: Kind::Choice {
            options: |_, _| {
                FoveationLevel::ALL
                    .iter()
                    .map(|level| Opt::new(level.name(), level_label(*level)))
                    .collect()
            },
            get: |s| s.foveation_level.name().to_string(),
            set: |s, _, v| {
                s.foveation_level = FoveationLevel::parse(v).unwrap_or(s.foveation_level)
            },
        },
    },
    Setting {
        id: "game_scale",
        label: "Default render size",
        restarts: false,
        hint: |_, _| "Default percent of the headset recommended eye for every game (100% is 1680x1760 on Quest 3; 125% matches the 2064x2162 panel with foveated HEVC). Changes between 50% and 100% apply at each game start. Switching to or from 125% restarts the stream.".into(),
        kind: Kind::Choice {
            options: |_, _| {
                GAME_SCALE_CHOICES
                    .iter()
                    .map(|scale| Opt::new(scale_value(*scale), format!("{}%", scale_value(*scale))))
                    .collect()
            },
            get: |s| {
                GAME_SCALE_CHOICES
                    .iter()
                    .find(|scale| (s.game_scale - **scale).abs() < 0.01)
                    .map_or_else(|| scale_value(s.game_scale), |scale| scale_value(*scale))
            },
            set: |s, _, v| {
                s.game_scale = v.parse::<f32>().map_or(s.game_scale, |percent| percent / 100.0)
            },
        },
    },
    Setting {
        id: "auto_game_scale",
        label: "Auto-scale slow games",
        restarts: true,
        hint: |_, _| "After a run of 5 minutes or more whose median stays below 95% of the refresh rate, lowers that game's render size on its next start. Games with a fixed Render size in Options are never changed.".into(),
        kind: Kind::Toggle {
            get: |s| s.auto_game_scale,
            set: |s, on| s.auto_game_scale = on,
        },
    },
    Setting {
        id: "game_msaa_limit",
        label: "Game anti-aliasing",
        restarts: false,
        hint: |_, platform| match platform {
            HostPlatform::Mac => "Anti-aliasing costs a Windows game far more on the Mac: Beat Saber made 91 frames a second at 4x and 119 at 2x. With the limit, cranvr tells each game that more than 2x does not exist. It applies when a game starts. A game started from the Steam window gets it after a restart of Steam.".into(),
            _ => "Limits Windows games to at most 2x MSAA to preserve frame pacing at high refresh rates. Applies when a game starts.".into(),
        },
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
        hint: |_, _| "A display in a scaled mode, such as 3008 x 1692 on a 4K TV, makes macOS draw every change at 6016 x 3384 pixels. While a game runs, cranvr gives such a display its panel's own pixels with at least as much room, so windows stay where they are. The mode comes back when the game ends. In a test the Mac's desktop then took about a third of the GPU time.".into(),
        kind: Kind::Toggle {
            get: |s| s.unscale_displays,
            set: |s, on| s.unscale_displays = on,
        },
    },
    Setting {
        id: "hand_controllers",
        label: "Controllers from your hands",
        restarts: true,
        hint: |_, _| "A game that has no hand tracking gets controllers made of your hands, while the headset tracks no controller. A pinch of thumb and index finger pulls the trigger. A fist presses the grip button. A game that tracks hands itself gets your hands and no controllers.".into(),
        kind: Kind::Toggle {
            get: |s| s.hand_controllers,
            set: |s, on| s.hand_controllers = on,
        },
    },
    Setting {
        id: "vr.floor_height",
        label: "Playspace floor height",
        restarts: false,
        hint: |_, _| "Stage floor uses the headset Guardian floor automatically. Pick a fixed standing height if a game spawns the camera at the floor.".into(),
        kind: Kind::Choice {
            options: |_, _| {
                FLOOR_HEIGHT_CM_CHOICES
                    .iter()
                    .map(|(v, l)| Opt::new(*v, *l))
                    .collect()
            },
            get: |s| {
                s.floor_height_cm
                    .map_or_else(|| String::from("stage"), |cm| cm.to_string())
            },
            set: |s, _, v| {
                s.floor_height_cm = if v == "stage" {
                    None
                } else {
                    v.parse::<i16>().ok()
                };
            },
        },
    },
    Setting {
        id: "vr.predict_poses",
        label: "Pose prediction",
        restarts: false,
        hint: |_, _| "Predicts head and controller poses forward to the headset display time to minimize motion-to-photon latency.".into(),
        kind: Kind::Toggle {
            get: |s| s.predict_poses,
            set: |s, on| s.predict_poses = on,
        },
    },
    Setting {
        id: "autostart",
        label: "Start the host when cranvr opens",
        restarts: false,
        hint: no_hint,
        kind: Kind::Toggle {
            get: |s| s.autostart,
            set: |s, on| s.autostart = on,
        },
    },
];

const CONNECTION_SETTINGS: &[Setting] = &[Setting {
    id: "connection",
    label: "Stream by",
    restarts: false,
    hint: |s, platform| match s.connection {
        Connection::Automatic => format!(
            "The stream uses the USB cable while the headset is plugged into {}. Otherwise it uses Wi-Fi. A change counts from the next connection of the headset.",
            platform.this_host()
        ),
        Connection::WiFi => format!(
            "The stream always uses Wi-Fi. {} gives the headset no link over the cable. A change counts from the next connection of the headset.",
            if platform.is_mac() { "This Mac" } else { platform.noun() }
        ),
        Connection::Usb => "The stream uses the USB cable. The window says when the headset is not on it. A change counts from the next connection of the headset.".into(),
    },
    kind: Kind::Choice {
        options: |_, _| {
            vec![
                Opt::new("automatic", "Automatic"),
                Opt::new("wifi", "Wi-Fi"),
                Opt::new("usb", "USB cable"),
            ]
        },
        get: |s| s.connection.key().into(),
        set: |s, _, v| s.connection = Connection::from_key(v).unwrap_or(Connection::Automatic),
    },
}];

type VirtualDisplay = (&'static str, &'static str, Option<(u32, u32)>);

const VIRTUAL_DISPLAYS: [VirtualDisplay; 3] = [
    ("main", "The main display", None),
    ("1920x1080", "1920 x 1080 at 2x", Some((1920, 1080))),
    ("2560x1440", "2560 x 1440 at 2x", Some((2560, 1440))),
];

fn default_virtual_display() -> Option<(u32, u32)> {
    VIRTUAL_DISPLAYS.iter().find_map(|(_, _, size)| *size)
}

const DESKTOP_SETTINGS: &[Setting] = &[
    Setting {
        id: "desktop",
        label: "Desktop view",
        restarts: true,
        hint: |_, platform| match platform {
            HostPlatform::Mac => "A screen in front of you shows the Mac while no game runs.".into(),
            _ => format!("A screen in front of you shows {} while no game runs.", platform.noun()),
        },
        kind: Kind::Toggle {
            get: |s| s.desktop,
            set: |s, on| s.desktop = on,
        },
    },
    Setting {
        id: "virtual_display",
        label: "Screen in VR",
        restarts: true,
        hint: |_, _| "The headset shows your main display as it is. An added display draws macOS at 2x scale, so small text is twice as large in pixels and sharper in VR. Drag windows onto it, or use the switch below so the menu bar, the Dock and new windows open there while the headset is on.".into(),
        kind: Kind::Choice {
            options: |_, _| {
                VIRTUAL_DISPLAYS
                    .iter()
                    .map(|(value, label, _)| Opt::new(*value, *label))
                    .collect()
            },
            get: |s| {
                if !s.desktop {
                    return String::new();
                }
                VIRTUAL_DISPLAYS
                    .iter()
                    .find(|(_, _, size)| *size == s.virtual_display)
                    .map_or("main", |(value, _, _)| value)
                    .into()
            },
            set: |s, _, v| {
                s.desktop = true;
                s.virtual_display = VIRTUAL_DISPLAYS
                    .iter()
                    .find(|(value, _, _)| *value == v)
                    .and_then(|(_, _, size)| *size);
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
        hint: |_, _| "As the main display, the added 2x display gets the menu bar, the Dock and new windows, Steam's too. Your other displays go back when the headset leaves.".into(),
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
        kind: Kind::Toggle {
            get: |s| s.window_in_vr,
            set: |s, on| s.window_in_vr = on,
        },
    },
    Setting {
        id: "desktop_fps",
        label: "Screen updates",
        restarts: true,
        hint: |_, _| "60 updates per second move the cursor smoother, but cost frames: each capture of a large display takes GPU time.".into(),
        kind: Kind::Choice {
            options: |_, _| numbers(&[30, 60], " a second"),
            get: |s| s.desktop_fps.to_string(),
            set: |s, _, v| s.desktop_fps = v.parse().unwrap_or(s.desktop_fps),
        },
    },
];

fn microphone_key(source: &MicrophoneSource) -> String {
    match source {
        MicrophoneSource::Headset => "headset".into(),
        MicrophoneSource::Off => "off".into(),
        MicrophoneSource::Mac { uid, .. } => format!("mac:{uid}"),
    }
}

fn capture_source_hint(settings: &AppSettings, platform: HostPlatform) -> String {
    match settings.capture_source {
        CaptureSource::Auto => match platform {
            HostPlatform::Mac => "Uses Headset (USB debugging) when the headset is on USB with debugging. Otherwise uses Headset (Screen share) over cranvr's encrypted link so captures always record what you see in VR. Display crop recordings always capture on the Mac.".into(),
            _ => format!(
                "Uses Headset (USB debugging) when available over USB, otherwise captures directly on {} with no headset permission dialog. Select Headset (Screen share) explicitly to record the headset compositor. Display crop recordings capture on {}.",
                platform.noun(),
                platform.noun()
            ),
        },
        CaptureSource::HeadsetAdb => "Uses Meta's headset recorder over adb. Captures the full headset view with passthrough and floating panels. Needs the USB cable with USB debugging.".into(),
        CaptureSource::HeadsetScreenShare => "Uses Android screen sharing over cranvr's encrypted link without USB debugging. The headset asks once for permission when a capture starts.".into(),
        CaptureSource::HostDirect => match platform {
            HostPlatform::Mac => "Captures directly on this Mac with hardware HEVC encoding: full-resolution game eye, Mac display, or a drawn display crop. Adds zero load to the headset and needs no USB debugging.".into(),
            _ => format!(
                "Captures directly on {} with hardware HEVC encoding: full-resolution game eye, desktop display, or a drawn display crop. Adds zero load to the headset and needs no USB debugging.",
                platform.noun()
            ),
        },
    }
}

const RECORDING_SETTINGS: &[Setting] = &[
    Setting {
        id: "capture_source",
        label: "Capture source",
        restarts: false,
        hint: capture_source_hint,
        kind: Kind::Choice {
            options: |_, m| {
                CaptureSource::ALL
                    .iter()
                    .map(|source| Opt::new(source.key(), source.label_for(m.platform.noun())))
                    .collect()
            },
            get: |s| s.capture_source.key().to_string(),
            set: |s, _, v| {
                s.capture_source = CaptureSource::from_key(v).unwrap_or(s.capture_source)
            },
        },
    },
    Setting {
        id: "sync_headset_captures",
        label: "Sync Quest captures",
        restarts: false,
        hint: |_, platform| format!(
            "Copies new Meta+Trigger screenshots and recordings from the headset to {} over cranvr's link without USB debugging. The headset asks once for media read permission.",
            platform.this_host()
        ),
        kind: Kind::Toggle {
            get: |s| s.sync_headset_captures,
            set: |s, on| s.sync_headset_captures = on,
        },
    },
    Setting {
        id: "recording_microphone",
        label: "Microphone in recordings",
        restarts: false,
        hint: |_, platform| match platform {
            HostPlatform::Mac => "A recording takes the headset's microphone too. Off by default: a recording then holds the Mac's sound only.".into(),
            _ => format!(
                "A recording takes the headset's microphone too. Off by default: a recording then holds {} sound only.",
                platform.noun()
            ),
        },
        kind: Kind::Toggle {
            get: |s| s.recording_microphone,
            set: |s, on| s.recording_microphone = on,
        },
    },
];

fn audio_output_label(mode: AudioOutput, platform: HostPlatform) -> String {
    if platform.is_mac() {
        return mode.label().to_string();
    }
    match mode {
        AudioOutput::HeadsetOnly => String::from("Headset only"),
        AudioOutput::Both => format!("{} and headset", platform.noun()),
        AudioOutput::MacOnly => format!("{} only", platform.noun()),
        AudioOutput::Muted => String::from("Mute all"),
    }
}

fn audio_output_hint(settings: &AppSettings, platform: HostPlatform) -> String {
    if platform.is_mac() {
        return match settings.audio_output {
            AudioOutput::HeadsetOnly => "Game and Mac sound plays in the headset only. This Mac stays silent while the headset is active and unmutes on disconnect. Requires System Audio Recording.".into(),
            AudioOutput::Both => "Game and Mac sound plays in the headset and on this Mac at the same time. Requires System Audio Recording.".into(),
            AudioOutput::MacOnly => "Sound plays on this Mac only. The host sends no audio to the headset.".into(),
            AudioOutput::Muted => "This Mac stays silent while the headset is active. The host sends no audio to the headset. Requires System Audio Recording.".into(),
        };
    }
    let noun = platform.noun();
    match settings.audio_output {
        AudioOutput::HeadsetOnly => format!("Game and {noun} sound plays in the headset only. Speakers stay silent while the headset is active."),
        AudioOutput::Both => format!("Game and {noun} sound plays in the headset and on {noun} speakers at the same time."),
        AudioOutput::MacOnly => format!("Sound plays on {noun} speakers only. The host sends no audio to the headset."),
        AudioOutput::Muted => format!("{noun} speakers stay silent while the headset is active and no audio is sent to the headset."),
    }
}

const SOUND_SETTINGS: &[Setting] = &[
    Setting {
        id: "audio_output",
        label: "Sound output",
        restarts: false,
        hint: audio_output_hint,
        kind: Kind::Choice {
            options: |_, m| {
                AudioOutput::ALL
                    .iter()
                    .map(|mode| Opt::new(mode.name(), audio_output_label(*mode, m.platform)))
                    .collect()
            },
            get: |s| s.audio_output.name().to_string(),
            set: |s, _, v| s.audio_output = AudioOutput::parse(v).unwrap_or(s.audio_output),
        },
    },
    Setting {
        id: "microphone",
        label: "Microphone in games",
        restarts: false,
        hint: |_, platform| match platform {
            HostPlatform::Mac => "Games under Wine record from the device \"cranvr microphone\". It takes the sound of this choice. The headset records only while a game does. A game hears a change when it opens its microphone again. With a Mac input device, macOS asks once whether cranvr may use the microphone.".into(),
            _ => "Games under Wine record from the device \"cranvr microphone\". It takes the sound of this choice. The headset records only while a game does.".into(),
        },
        kind: Kind::Choice {
            options: |s, m| {
                let mut options = vec![Opt::new("headset", "Headset")];
                options.extend(
                    m.input_devices
                        .iter()
                        .map(|device| Opt::new(format!("mac:{}", device.uid), device.name.clone())),
                );
                if let MicrophoneSource::Mac { uid, name } = &s.microphone {
                    if !m.input_devices.iter().any(|device| device.uid == *uid) {
                        options.push(Opt::new(
                            format!("mac:{uid}"),
                            format!("{name} (not connected)"),
                        ));
                    }
                }
                options.push(Opt::new("off", "Off"));
                options
            },
            get: |s| microphone_key(&s.microphone),
            set: |s, m, v| {
                s.microphone = match v.strip_prefix("mac:") {
                    Some(uid) => {
                        let name = m
                            .input_devices
                            .iter()
                            .find(|device| device.uid == uid)
                            .map(|device| device.name.clone());
                        let kept = match &s.microphone {
                            MicrophoneSource::Mac { uid: own, name } if own == uid => {
                                Some(name.clone())
                            }
                            _ => None,
                        };
                        MicrophoneSource::Mac {
                            uid: uid.into(),
                            name: name.or(kept).unwrap_or_else(|| uid.into()),
                        }
                    }
                    None if v == "off" => MicrophoneSource::Off,
                    None => MicrophoneSource::Headset,
                }
            },
        },
    },
];

const WINE_SETTINGS: &[Setting] = &[
    Setting {
        id: "wine.mac_window",
        label: "Game window on the Mac shows the picture",
        restarts: false,
        hint: |_, platform| match platform {
            HostPlatform::Mac => "Off: a game's own window on the Mac stays empty and costs no GPU time. The headset shows the game either way.".into(),
            _ => format!("Off: a game's mirror window on {} stays minimized to save GPU time. The headset shows the game either way.", platform.noun()),
        },
        kind: Kind::Toggle {
            get: |s| s.wine.mac_window,
            set: |s, on| s.wine.mac_window = on,
        },
    },
    Setting {
        id: "wine.openvr",
        label: "OpenVR games",
        restarts: false,
        hint: |_, _| OPENVR_EVERY_HINT.into(),
        kind: Kind::Choice {
            options: |_, _| {
                OpenVr::ALL
                    .iter()
                    .map(|choice| Opt::new(choice.key(), choice.label()))
                    .collect()
            },
            get: |s| s.wine.openvr.key().to_string(),
            set: |s, _, v| s.wine.openvr = OpenVr::from_key(v).unwrap_or(s.wine.openvr),
        },
    },
    Setting {
        id: "wine.dll_overrides",
        label: "DLL overrides",
        restarts: false,
        hint: no_hint,
        kind: Kind::Field {
            get: |s| s.wine.dll_overrides.clone(),
            set: |s, v| s.wine.dll_overrides = v.to_owned(),
        },
    },
    Setting {
        id: "wine.env",
        label: "Environment",
        restarts: false,
        hint: |_, _| "For every program that cranvr starts, before its own options. Steam does not get them.".into(),
        kind: Kind::Field {
            get: |s| s.wine.env.clone(),
            set: |s, v| s.wine.env = v.to_owned(),
        },
    },
];

const HEADSET_SETTINGS: &[Setting] = &[
    Setting {
        id: "headset_room",
        label: "Room",
        restarts: false,
        hint: |_, _| "What the headset shows behind its panels while no game runs: your room through its cameras, or the host's scene.".into(),
        kind: Kind::Choice {
            options: |_, _| {
                vec![
                    Opt::new("passthrough", "Passthrough"),
                    Opt::new("scene", "Scene"),
                ]
            },
            get: |s| s.headset_room.clone().unwrap_or_default(),
            set: |s, _, v| s.headset_room = Some(v.into()),
        },
    },
    Setting {
        id: "headset_volume",
        label: "Volume",
        restarts: false,
        hint: |_, platform| match platform {
            HostPlatform::Mac => "How loud the headset plays the sound of the Mac and of games, against the level that the host sends. A soft limiter keeps loud parts clean.".into(),
            _ => "How loud the headset plays host and game sound, against the level that the host sends. A soft limiter keeps loud parts clean.".into(),
        },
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
        hint: |_, _| "How the headset draws its menus and panels: in 3D as glowing glass holograms, or as flat panels.".into(),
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
        hint: |_, _| "The colors of the 3D interface and hand gems. Cyan uses cyan glass. Amber uses violet glass with gold for chosen options.".into(),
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
        hint: |_, _| "Upscales and sharpens the stream on the headset in one GPU pass. Takes effect at once.".into(),
        kind: Kind::Choice {
            options: |_, _| {
                vec![
                    Opt::new("off", "Off"),
                    Opt::new("low", "Low"),
                    Opt::new("medium", "Medium"),
                    Opt::new("high", "High"),
                ]
            },
            get: |s| s.headset_super_resolution.clone().unwrap_or_default(),
            set: |s, _, v| s.headset_super_resolution = Some(v.into()),
        },
    },
];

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

/// Returns every setting ID applicable to `platform`, used to assert page coverage in tests.
pub fn setting_ids(platform: HostPlatform) -> Vec<&'static str> {
    settings_table()
        .map(|s| s.id)
        .filter(|id| {
            if !platform.is_mac()
                && matches!(
                    *id,
                    "unscale_displays" | "autostart" | "virtual_display" | "vr_main_display" | "window_in_vr"
                )
            {
                return false;
            }
            if !platform.is_cranos() && matches!(*id, "vr.floor_height" | "vr.predict_poses") {
                return false;
            }
            true
        })
        .collect()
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

/// What the OpenVR choice means, in a game's options and for every program.
pub const OPENVR_HINT: &str = "OpenComposite runs an OpenVR game through cranvr's runtime without SteamVR. SteamVR runs the game in SteamVR itself, for a game that needs SteamVR. Install SteamVR from your Steam library first. SteamVR starts with the game and closes after it. Off leaves the game no OpenVR runtime, so a game with an OpenXR mode takes that. An OpenXR game ignores the choice. It applies when the game starts.";
const OPENVR_EVERY_HINT: &str = "OpenComposite runs an OpenVR game through cranvr's runtime without SteamVR. SteamVR runs the game in SteamVR itself, for a game that needs SteamVR. Install SteamVR from your Steam library first. SteamVR starts with the game and closes after it. Off leaves the game no OpenVR runtime, so a game with an OpenXR mode takes that. An OpenXR game ignores the choice. It applies when the game starts. Each game can choose otherwise in its options.";

struct GameSetting {
    id: &'static str,
    label: &'static str,
    kind: GameKind,
}

enum GameKind {
    Choice {
        options: fn(&AppSettings) -> Vec<Opt>,
        get: fn(&GameOptions) -> String,
        set: fn(&mut GameOptions, &str),
    },
    Toggle {
        get: fn(&GameOptions) -> bool,
        set: fn(&mut GameOptions, bool),
    },
    Field {
        get: fn(&GameOptions) -> String,
        set: fn(&mut GameOptions, &str),
    },
}

const AS_SETTINGS: &str = "default";
const GAME_S_OWN: &str = "own";

const GAME_SETTINGS: &[GameSetting] = &[
    GameSetting {
        id: "game.render_scale",
        label: "Render size",
        kind: GameKind::Choice {
            options: |s| {
                let mut options = vec![Opt::new(
                    AUTO_SCALE,
                    format!("As in Stream ({}%)", scale_value(s.game_scale)),
                )];
                options.extend(
                    GAME_RENDER_SCALE_CHOICES
                        .iter()
                        .map(|pct| Opt::new(pct.to_string(), format!("{pct}%"))),
                );
                options
            },
            get: |o| {
                o.render_scale
                    .map_or_else(|| AUTO_SCALE.to_string(), |pct| pct.to_string())
            },
            set: |o, v| {
                o.render_scale = if v == AUTO_SCALE {
                    None
                } else {
                    v.parse::<u8>()
                        .ok()
                        .filter(|pct| GAME_RENDER_SCALE_CHOICES.contains(pct))
                };
            },
        },
    },
    GameSetting {
        id: "game.refresh_rate",
        label: "Refresh rate",
        kind: GameKind::Choice {
            options: |s| {
                let mut options =
                    vec![Opt::new(AUTO_SCALE, format!("As in Stream ({} Hz)", s.fps))];
                options.extend(
                    launch::REFRESH_RATES
                        .iter()
                        .map(|hz| Opt::new(hz.to_string(), format!("{hz} Hz"))),
                );
                options
            },
            get: |o| {
                launch::refresh_rate_override(o)
                    .map_or_else(|| AUTO_SCALE.to_string(), |hz| hz.to_string())
            },
            set: |o, v| {
                o.refresh_rate = if v == AUTO_SCALE {
                    None
                } else {
                    v.parse::<u32>()
                        .ok()
                        .filter(|hz| launch::REFRESH_RATES.contains(hz))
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
                options.extend(
                    Graphics::ALL
                        .iter()
                        .map(|choice| Opt::new(choice.key(), choice.label())),
                );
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
                let mut options = vec![Opt::new(
                    AS_SETTINGS,
                    format!(
                        "As in Settings ({})",
                        launch::window(&s.wine, &GameOptions::default()).label()
                    ),
                )];
                options.extend(
                    Window::ALL
                        .iter()
                        .map(|choice| Opt::new(choice.key(), choice.label())),
                );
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
                let mut options = vec![Opt::new(
                    AS_SETTINGS,
                    format!("As in Settings ({})", s.wine.openvr.label()),
                )];
                options.extend(
                    OpenVr::ALL
                        .iter()
                        .map(|choice| Opt::new(choice.key(), choice.label())),
                );
                options
            },
            get: |o| o.openvr.map_or(AS_SETTINGS, OpenVr::key).to_string(),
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
const GRAPHICS_HINT_MAC: &str = "For a game that draws with Vulkan or with Direct3D 11 as an argument tells it. Game's own adds no argument. Vulkan runs on the Mac's GPU through MoltenVK, Direct3D 11 through DXMT: try the other one for a game that draws wrong or slowly. cranvr adds the argument of the game's engine when the game's files show the engine. For another game, type the argument under Advanced in the Mac's window. A game that was built without the API does not start with it: its log says so. It applies when the game starts.";
const GRAPHICS_HINT_HOST: &str = "For a game that draws with Vulkan or Direct3D 11 by command-line argument. Game's own adds no argument. Direct3D 11 runs through DXVK on Vulkan; Vulkan runs directly on the host GPU. Applies when the game starts.";
const WINDOW_HINT_MAC: &str = "The game's own window on the Mac. Small: cranvr gives the game a small window by the arguments of its engine. Game's own: the game picks its window, often one that covers the whole screen. As in Settings: a small window while the game's window on the Mac shows no picture, the game's own while it shows the picture. A Unity game keeps the window of its last start in its settings, so after a small start it opens the small window again with Game's own. For the full screen again, give it -screen-fullscreen 1 with -screen-width and -screen-height of the display under Advanced for one start. It applies when the game starts.";
const WINDOW_HINT_HOST: &str = "The game's mirror window on the host desktop. Small uses a compact windowed mirror to minimize desktop overhead; Game's own lets the game pick its window size. Applies when the game starts.";
const EYE_HINT: &str = "\"Both eyes in one pass\" is on by default so games draw both eyes together at full speed. If an eye stays black, cranvr switches to \"Each eye in its own pass\", which draws each eye apart at a lower frame rate.";
const LEGACY_OPENGL_HINT: &str = "For an older OpenGL game that draws a blank picture. Off by default: a game that asks for no OpenGL version gets OpenGL 4.1 core profile. Turn this on to keep OpenGL 2.1 for fixed-function calls (glBegin, the matrix stack, glLight). Direct3D and Vulkan games ignore it. It applies when the game starts.";

fn graphics_line(options: &GameOptions, engine: Option<Engine>, platform: HostPlatform) -> String {
    let added = launch::graphics_arguments(options, engine);
    match (options.graphics, engine) {
        (None, Some(engine)) => format!(
            "cranvr found a game of {} ({} next to the program): Vulkan adds {}, Direct3D 11 adds {}.",
            engine.name, engine.sign, engine.vulkan, engine.direct3d
        ),
        (None, None) => String::new(),
        (Some(graphics), _) if added.is_empty() => format!(
            "cranvr does not know the argument for {} of this game. Type it under Advanced in {}'s window.",
            graphics.label(),
            if platform.is_mac() { "the Mac" } else { platform.noun() }
        ),
        (Some(graphics), Some(engine)) if added == engine.arguments(graphics) => format!(
            "The game gets {added}, the argument of {} games ({} next to the program).",
            engine.name, engine.sign
        ),
        (Some(_), _) => format!("The game gets {added}, as typed under Advanced."),
    }
}

fn window_line(
    wine: &WineOptions,
    options: &GameOptions,
    engine: Option<Engine>,
    platform: HostPlatform,
) -> String {
    let small = engine.and_then(|engine| engine.small_window);
    let host_label = if platform.is_mac() {
        "the Mac"
    } else {
        platform.noun()
    };
    match (launch::window(wine, options), engine, small) {
        (Window::Small, Some(engine), Some(small)) => {
            let why = if wine.mac_window {
                String::new()
            } else {
                format!(
                    " Its window on {host_label} shows no picture, so a full-screen window would only cover {host_label}'s desktop."
                )
            };
            format!(
                "The game gets {small}, the small window of {} games ({} next to the program).{why}",
                engine.name, engine.sign
            )
        }
        (Window::Small, Some(engine), None) => format!(
            "cranvr knows no arguments of a small window for {} games. The game keeps its own window. Type its arguments under Advanced in {host_label}'s window.",
            engine.name
        ),
        (Window::Small, None, _) => format!(
            "cranvr knows no arguments of a small window for this game. The game keeps its own window. Type its arguments under Advanced in {host_label}'s window."
        ),
        (Window::Own, _, _) if options.window.is_none() => format!(
            "The game's window on {host_label} shows its picture (Settings), so the game keeps its own window."
        ),
        (Window::Own, _, _) => String::new(),
    }
}

fn busy(model: &AppModel, request: &PendingRequest) -> bool {
    model
        .pending
        .as_ref()
        .is_some_and(|p| &p.request == request && p.progress == PendingProgress::Running)
}

/// Every canonical page, in the order of the console's list. The first one (`play`) is the main page.
pub fn pages(settings: &AppSettings, model: &AppModel) -> Vec<Page> {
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
        host_page(model),
    ];
    if model.platform.is_mac() || !model.found_programs.is_empty() {
        pages.push(programs_page(model));
    }
    pages.push(log_page(model));
    for game in &model.games {
        if let Some(page) = game_page_of(settings, model, game) {
            pages.push(page);
        }
    }
    pages
}

fn play_page(settings: &AppSettings, model: &AppModel) -> Page {
    let mut items = Vec::new();
    if let Some(words) = steam_trouble(model) {
        let mut buttons = Vec::new();
        if model.game_support_outdated {
            let running = model.setup.as_ref().is_some_and(SetupState::running);
            buttons.push(
                Button::run("Update game support", "setup.start")
                    .styled(Style::Primary)
                    .running("Setting up...", running),
            );
        }
        buttons.push(Button::open("Steam", STEAM));
        items.push(Item::Buttons(Buttons {
            title: words.into(),
            buttons,
            ..Default::default()
        }));
    }
    items.push(Item::Heading {
        text: "Games".into(),
    });
    if let Some(status) = game_startup_status(model) {
        items.push(Item::Text {
            text: status,
            tone: Tone::Normal,
        });
    }
    if model.games.is_empty() {
        items.push(Item::Text {
            text: if model.platform.is_mac() {
                "No games installed in cranvr's Steam".into()
            } else {
                "No VR games found yet. Open Steam or attach your Steam library drive.".into()
            },
            tone: Tone::Muted,
        });
    }
    for game in &model.games {
        let Some(program) = game.program.as_deref() else {
            continue;
        };
        let is_running = runs(model, program);
        let options = settings.launch.get(program).cloned().unwrap_or_default();
        let vr = launch::openvr(&settings.wine, &options);
        let detail = game_row_detail(
            vr.label(),
            settings.game_scale,
            &options,
            learned_share(model, program),
        );
        let mut buttons = Vec::new();
        if game.playable {
            let label = if is_running { "Playing" } else { "Play" };
            buttons.push(
                Button::run(label, "game.play")
                    .of(program.to_string())
                    .styled(Style::Primary)
                    .running(
                        "Starting...",
                        busy(model, &PendingRequest::Play(program.to_string())),
                    ),
            );
        }
        buttons.push(Button::open("Options", game_page(program)));
        if is_running {
            buttons.push(
                Button::run("Stop", "steam.stop")
                    .styled(Style::Danger)
                    .running("Stopping...", busy(model, &PendingRequest::StopSteam)),
            );
        }
        items.push(Item::Buttons(Buttons {
            title: game.name.clone(),
            detail,
            buttons,
            hint: String::new(),
        }));
        items.extend(cloud_note(settings, model, game, program));
    }
    items.push(Item::Buttons(Buttons {
        buttons: vec![Button::run("Stop Steam and games", "steam.stop")
            .styled(Style::Danger)
            .running("Stopping...", busy(model, &PendingRequest::StopSteam))],
        ..Default::default()
    }));
    Page {
        id: PLAY.into(),
        title: "Play".into(),
        short: "Play".into(),
        listed: true,
        items,
    }
}

fn steam_trouble(model: &AppModel) -> Option<&'static str> {
    if model.setup.as_ref().is_some_and(SetupState::running) {
        return Some("The setup of games runs");
    }
    if (model.platform.is_mac() && !model.rosetta) || model.steam == SteamState::NoWine {
        return Some(if model.platform.is_mac() {
            "This Mac needs a setup for games"
        } else {
            "Game support is not ready yet"
        });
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

fn steam_page(model: &AppModel) -> Page {
    let mut items = vec![Item::Heading {
        text: "Game support".into(),
    }];
    let newest = model.game_support_expected.as_str();
    items.push(match (&model.game_support, model.game_support_outdated, model.steam) {
        (_, _, SteamState::NoWine) => Item::Text {
            text: if model.platform.is_mac() {
                "No game support yet: Wine, DXMT and cranvr's runtime are missing".into()
            } else {
                "No game support yet: Wine, DXVK and cranvr's OpenXR runtime are missing".into()
            },
            tone: Tone::Warn,
        },
        (Some(version), false, _) => Item::Text {
            text: format!("Game support version {version}"),
            tone: Tone::Good,
        },
        (Some(version), true, _) => Item::Text {
            text: format!("Game support version {version}. Version {newest} is available."),
            tone: Tone::Warn,
        },
        (None, true, _) => Item::Text {
            text: format!("The game support is older than version {newest}."),
            tone: Tone::Warn,
        },
        (None, false, _) => Item::Text {
            text: "Game support without a version stamp".into(),
            tone: Tone::Muted,
        },
    });
    if model.platform.is_mac() && !model.rosetta {
        items.push(Item::Text {
            text: "Rosetta 2 is missing. Wine needs it. Its install asks for the Mac's password on the Mac.".into(),
            tone: Tone::Warn,
        });
    }
    items.push(Item::Heading {
        text: "Steam".into(),
    });
    let (state, tone) = match model.steam {
        SteamState::NoWine => ("Steam waits for the game support", Tone::Muted),
        SteamState::NotInstalled => ("Steam for Windows is not installed", Tone::Warn),
        SteamState::NeedsSetup => (
            "Steam needs its 64-bit update or web helper repair",
            Tone::Warn,
        ),
        SteamState::Ready if model.steam_running => ("Steam is running", Tone::Good),
        SteamState::Ready => ("Steam is installed and ready", Tone::Good),
    };
    items.push(Item::Text {
        text: state.into(),
        tone,
    });
    if model.steam == SteamState::Ready && !model.steam_signed_in {
        items.push(Item::Text {
            text: if model.platform.is_mac() {
                "Sign in to Steam once, in the Steam window on the Mac. Steam remembers you after that.".into()
            } else {
                "Sign in to Steam once in the Steam window. Steam remembers you after that.".into()
            },
            tone: Tone::Warn,
        });
    }

    let setup = model
        .setup
        .clone()
        .filter(|setup| setup.running() || setup.failed());
    let plan = if model.platform.is_mac() {
        setup_plan(model.rosetta, model.steam, model.game_support_outdated)
    } else {
        Vec::new()
    };
    if setup.is_some() || !plan.is_empty() {
        items.push(Item::Heading {
            text: "Setup".into(),
        });
    }
    match &setup {
        Some(setup) => {
            for (step, progress) in &setup.steps {
                let (words, tone) = match progress {
                    SetupProgress::Waiting => ("Waiting".to_string(), Tone::Muted),
                    SetupProgress::Working(text) => (text.clone(), Tone::Normal),
                    SetupProgress::Done => ("Done".to_string(), Tone::Good),
                    SetupProgress::Failed(message) => (format!("Failed: {message}"), Tone::Warn),
                };
                items.push(Item::Text {
                    text: format!("{}: {words}", step.title()),
                    tone,
                });
            }
        }
        None => {
            for step in &plan {
                items.push(Item::Text {
                    text: format!("{}: {}", step.title(), step.describe(model.steam)),
                    tone: Tone::Muted,
                });
            }
        }
    }
    let running = setup.as_ref().is_some_and(SetupState::running);
    let failed = setup.as_ref().is_some_and(SetupState::failed);
    if running || !plan.is_empty() {
        let label = if failed {
            "Retry"
        } else if model.steam == SteamState::NoWine || (model.platform.is_mac() && !model.rosetta) {
            "Set up games"
        } else if model.game_support_outdated {
            "Update game support"
        } else if model.steam == SteamState::NeedsSetup {
            "Repair Steam"
        } else {
            "Install Steam"
        };
        let hint = if plan.contains(&SetupStep::Steam) {
            "Keep cranvr open. This takes a few minutes. Steam opens at the end: sign in there once."
        } else if model.steam_running {
            "Keep cranvr open. Steam stops during the update and starts again at the end. Your games and your Steam login stay."
        } else {
            "Keep cranvr open. Steam and running games stop while this runs. Your games and your Steam login stay."
        };
        items.push(Item::Buttons(Buttons {
            buttons: vec![Button::run(label, "setup.start")
                .styled(Style::Primary)
                .running("Setting up...", running)],
            hint: hint.into(),
            ..Default::default()
        }));
    }
    if model.steam == SteamState::Ready && !running {
        let mut buttons = Vec::new();
        if !model.steam_running {
            buttons.push(
                Button::run("Open Steam", "steam.open")
                    .styled(Style::Primary)
                    .running(
                        "Opening Steam...",
                        busy(model, &PendingRequest::OpenSteam),
                    ),
            );
        }
        buttons.push(
            Button::run("Stop Steam and games", "steam.stop")
                .styled(Style::Danger)
                .running("Stopping...", busy(model, &PendingRequest::StopSteam)),
        );
        let hint = if model.platform.is_mac() {
            "Games on another disk: in the Steam window, open Settings, then Storage, and add a folder on that disk (it sits under Z:\\Volumes). The games installed there show up in the list."
        } else {
            "Games installed on mounted NTFS or ext4 Steam libraries are detected automatically and appear in Play."
        };
        items.push(Item::Buttons(Buttons {
            buttons,
            hint: hint.into(),
            ..Default::default()
        }));
    }
    Page {
        id: STEAM.into(),
        title: "Steam and game support".into(),
        short: "Steam".into(),
        listed: true,
        items,
    }
}

/// Human-readable startup and shader-compilation progress while a game launches or waits for its
/// first rendered frame. Returns `None` when idle or after the first game frame arrives.
pub fn game_startup_status(model: &AppModel) -> Option<String> {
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
            return Some(format!(
                "{name} connected to VR. Connect the headset to show frames."
            ));
        }
        let suffix = model
            .game_connected_elapsed_secs
            .and_then(elapsed_bucket)
            .map(|text| format!(" ({text})"))
            .unwrap_or_default();
        return Some(format!(
            "{name} connected{suffix}. Waiting for the first frame. First launch can take a few minutes to compile shaders."
        ));
    }
    let pending = model.pending.as_ref()?;
    let PendingRequest::Play(program) = &pending.request else {
        return None;
    };
    if pending.progress == PendingProgress::Done {
        return None;
    }
    let name = program_display_name(model, program);
    let suffix = elapsed_bucket(pending.elapsed_secs)
        .map(|text| format!(" ({text})"))
        .unwrap_or_default();
    if pending.progress == PendingProgress::NoAnswer {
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

fn program_display_name(model: &AppModel, program: &str) -> String {
    model
        .games
        .iter()
        .find(|game| {
            game.program
                .as_deref()
                .is_some_and(|path| same_program(path, program))
        })
        .map(|game| game.name.clone())
        .unwrap_or_else(|| {
            program
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(program)
                .to_string()
        })
}

fn elapsed_bucket(secs: u64) -> Option<String> {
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

fn runs(model: &AppModel, program: &str) -> bool {
    model
        .game_program
        .as_deref()
        .is_some_and(|running| same_program(running, program))
}

fn learned_share(model: &AppModel, program: &str) -> Option<f32> {
    model
        .learned_sizes
        .iter()
        .find(|entry| entry.program.eq_ignore_ascii_case(program))
        .map(|entry| entry.share)
}

fn game_row_detail(
    vr_label: &str,
    global_scale: f32,
    options: &GameOptions,
    learned: Option<f32>,
) -> String {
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

fn refresh_rate_line(global_fps: u32, override_fps: Option<u32>) -> String {
    let Some(hz) = override_fps else {
        return String::new();
    };
    if hz == global_fps {
        return format!("Locked to {hz} Hz. This matches the current Stream setting.");
    }
    format!("Switches the stream to {hz} Hz when this game starts. Restores {global_fps} Hz after exit.")
}

fn render_scale_line(global_scale: f32, manual: Option<u8>, learned: Option<f32>) -> String {
    let global_pct = (global_scale * 100.0).round() as u32;
    if let Some(pct) = manual {
        if u32::from(pct) == global_pct {
            return format!(
                "Locked to {pct}% of the headset eye. Matches Stream; auto-scaling skips this game."
            );
        }
        return format!(
            "Overrides Stream ({global_pct}%) for this game: renders at {pct}% of the headset eye. Auto-scaling skips this game."
        );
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

fn eac_active(settings: &AppSettings, model: &AppModel) -> bool {
    match model.headset.as_ref().and_then(|headset| headset.codec) {
        Some(codec) => codec == StreamCodec::Eac,
        None => settings.stream_codec == StreamCodec::Eac,
    }
}

fn recommend_items(settings: &AppSettings, model: &AppModel) -> Vec<Item> {
    let subject = model.platform.this_host();
    match &model.recommend {
        RecommendState::Idle => vec![Item::Buttons(Buttons {
            title: "Recommended settings".into(),
            detail: format!(
                "Measure {subject} and the active link to get Extra reaction and Extra clarity presets."
            ),
            buttons: vec![Button::run(
                "Test for recommended settings",
                "stream.recommend.test",
            )
            .styled(Style::Primary)],
            hint: "Runs a 2-second GPU and encoder check and inspects the connected USB or Wi-Fi link.".into(),
        })],
        RecommendState::Running => vec![Item::Buttons(Buttons {
            title: "Recommended settings".into(),
            detail: format!("Measuring {subject} and the active link. This takes about 2 seconds."),
            buttons: vec![Button::run(
                "Test for recommended settings",
                "stream.recommend.test",
            )
            .styled(Style::Primary)
            .running("Testing...", true)],
            hint: String::new(),
        })],
        RecommendState::Ready(rec) => {
            let mut items = Vec::new();
            for preset in [&rec.reaction, &rec.clarity] {
                let active = preset.settings.matches(settings);
                let buttons = if active {
                    Vec::new()
                } else {
                    vec![Button::run(
                        format!("Apply {}", preset.title.to_lowercase()),
                        "stream.recommend.apply",
                    )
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
        RecommendState::Failed(err) => vec![
            Item::Text {
                text: format!("Settings test failed: {err}"),
                tone: Tone::Warn,
            },
            Item::Buttons(Buttons {
                title: "Recommended settings".into(),
                detail: String::new(),
                buttons: vec![Button::run("Try again", "stream.recommend.test")
                    .styled(Style::Primary)],
                hint: String::new(),
            }),
        ],
    }
}

fn stream_page(settings: &AppSettings, model: &AppModel) -> Page {
    let mut items = vec![Item::Heading {
        text: "Stream".into(),
    }];
    items.extend(recommend_items(settings, model));
    let using_eac = eac_active(settings, model);
    for setting in STREAM_SETTINGS {
        if using_eac && matches!(setting.id, "mbps" | "ten_bit") {
            continue;
        }
        if !model.platform.is_mac() && matches!(setting.id, "unscale_displays" | "autostart") {
            continue;
        }
        if !model.platform.is_cranos() && matches!(setting.id, "vr.floor_height" | "vr.predict_poses") {
            continue;
        }
        if setting.id == "game_scale" {
            items.push(Item::Heading {
                text: "Default game settings".into(),
            });
            items.push(Item::Text {
                text: "Defaults for every game. Override render size or refresh rate per game in Play -> Options.".into(),
                tone: Tone::Muted,
            });
        }
        if setting.id == "vr.floor_height" {
            items.push(Item::Heading {
                text: "Playspace".into(),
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
    let sizes = model
        .learned_sizes
        .iter()
        .map(|entry| format!("{} {:.0}%", entry.name(), entry.share * settings.game_scale * 100.0))
        .collect::<Vec<_>>();
    items.push(Item::Buttons(Buttons {
        title: if sizes.is_empty() {
            "No learned game sizes".into()
        } else {
            format!("Learned: {}", sizes.join(", "))
        },
        detail: String::new(),
        buttons: if sizes.is_empty() {
            Vec::new()
        } else {
            vec![Button::run("Forget learned sizes", "sizes.forget")]
        },
        hint: "Auto-learned render sizes (% of headset eye). Each game can lock its own Render size or reset its learned size in Play -> Options. Locked sizes stay when forgetting learned sizes.".into(),
    }));
    Page {
        id: STREAM.into(),
        title: "Stream".into(),
        short: "Stream".into(),
        listed: true,
        items,
    }
}

fn connection_page(settings: &AppSettings, model: &AppModel) -> Page {
    let mut items = vec![Item::Heading {
        text: "Connection".into(),
    }];
    items.extend(
        CONNECTION_SETTINGS
            .iter()
            .map(|setting| setting.item(settings, model)),
    );
    if let Some(headset) = &model.headset {
        if let Some(path) = headset.path {
            let words = match path {
                StreamPath::Usb => match headset.link_kbps {
                    Some(kbps) if kbps >= 1_000_000 => format!(
                        "The headset is connected by USB cable ({:.1} Gbps)",
                        f64::from(kbps) / 1_000_000.0
                    ),
                    Some(kbps) => format!(
                        "The headset is connected by USB cable ({:.0} Mbps)",
                        f64::from(kbps) / 1_000.0
                    ),
                    None => "The headset is connected by USB cable".into(),
                },
                StreamPath::WiFi => "The headset is connected over Wi-Fi".into(),
            };
            items.push(Item::Text {
                text: words,
                tone: Tone::Good,
            });
            if settings.connection == Connection::Usb && path == StreamPath::WiFi {
                items.push(Item::Text {
                    text: format!(
                        "The USB cable is chosen, but this headset is not on it. Plug it into {}.",
                        model.platform.this_host()
                    ),
                    tone: Tone::Warn,
                });
            }
        }
    }
    let usb = &model.usb;
    if settings.connection.allows_usb() {
        if let Some(blocked) = &usb.blocked {
            items.push(Item::Text {
                text: blocked.clone(),
                tone: Tone::Warn,
            });
        }
        if usb.unauthorized {
            items.push(Item::Text {
                text: "Put on the headset and allow USB debugging.".into(),
                tone: Tone::Warn,
            });
        }
        if model.platform.is_mac() && !usb.adb_found && usb.looked {
            items.push(Item::Text {
                text: "The USB cable needs a tool from Google that this Mac does not have.".into(),
                tone: Tone::Warn,
            });
            let hint = usb.tools_hint.clone().unwrap_or_default();
            match &usb.download {
                UsbDownload::Working(text) => items.push(Item::Text {
                    text: text.clone(),
                    tone: Tone::Normal,
                }),
                UsbDownload::Failed(text) => {
                    items.push(Item::Text {
                        text: text.clone(),
                        tone: Tone::Warn,
                    });
                    items.push(Item::Buttons(Buttons {
                        buttons: vec![Button::run("Try again", "usb.download")
                            .styled(Style::Primary)],
                        hint,
                        ..Default::default()
                    }));
                }
                UsbDownload::Idle => items.push(Item::Buttons(Buttons {
                    buttons: vec![Button::run("Add USB support", "usb.download")
                        .styled(Style::Primary)],
                    hint,
                    ..Default::default()
                })),
            }
        }
    }
    items.push(Item::Text {
        text: "The headset connects over the USB cable without developer mode. Developer mode adds fallback adb support and recording.".into(),
        tone: Tone::Muted,
    });
    for note in &model.network {
        items.push(Item::Text {
            text: note.clone(),
            tone: Tone::Warn,
        });
    }
    Page {
        id: CONNECTION.into(),
        title: "Connection".into(),
        short: "Connection".into(),
        listed: true,
        items,
    }
}

fn desktop_page(settings: &AppSettings, model: &AppModel) -> Page {
    let mut items = vec![Item::Heading {
        text: model.platform.desktop_heading().into(),
    }];
    for setting in DESKTOP_SETTINGS {
        if !model.platform.is_mac()
            && matches!(setting.id, "virtual_display" | "vr_main_display" | "window_in_vr")
        {
            continue;
        }
        if setting.id == "window_in_vr" && (!settings.desktop || settings.virtual_display.is_none())
        {
            continue;
        }
        if setting.id == "desktop_fps" && !settings.desktop {
            continue;
        }
        items.push(setting.item(settings, model));
        if setting.id == "desktop" && !settings.desktop {
            items.push(Item::Text {
                text: if model.platform.is_mac() {
                    "Desktop view is off. Turn it on or pick a screen below to show Mac displays in VR.".into()
                } else {
                    format!(
                        "Desktop view is off. Turn it on to show {} displays in VR.",
                        model.platform.noun()
                    )
                },
                tone: Tone::Warn,
            });
        }
    }
    if !model.desktop_display_label.is_empty() {
        items.push(Item::Text {
            text: model.desktop_display_label.clone(),
            tone: Tone::Muted,
        });
    }
    if let Some((ok, message)) = &model.desktop {
        if !ok && !message.is_empty() {
            items.push(Item::Text {
                text: message.clone(),
                tone: Tone::Warn,
            });
        }
    }
    if model.desktop_layout_controls {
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

    if !model.desktop_windows.is_empty() || model.platform.is_cranos() {
        let lifted: Vec<_> = model.desktop_windows.iter().filter(|w| w.lifted).collect();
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
        if model.desktop_windows.is_empty() {
            items.push(Item::Text {
                text: String::from(
                    "No open windows to lift yet. Open any app and press Grip on the display or click Lift to VR here.",
                ),
                tone: Tone::Muted,
            });
        } else {
            for win in &model.desktop_windows {
                let id_str = win.window_id.to_string();
                let mut buttons = vec![Button::run("Focus", "window.focus")
                    .of(id_str.clone())
                    .styled(Style::Normal)];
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
    }

    if model.platform.is_mac() {
        items.push(Item::Heading {
            text: "Permissions".into(),
        });
        for (permission, granted) in PermissionKind::ALL.into_iter().zip(model.permissions) {
            let state = if granted { "allowed" } else { "not allowed" };
            let mut row = Buttons {
                title: format!("{}: {state}", permission.title()),
                detail: permission.reason().into(),
                ..Default::default()
            };
            if !granted {
                let key = permission.key();
                row.buttons = vec![
                    Button::run("Ask", "permission.ask")
                        .of(key)
                        .styled(Style::Primary),
                    Button::run("Open Settings", "permission.settings").of(key),
                ];
                row.hint = "macOS asks on the Mac's screen. In System Settings, turn on the switch next to cranvr. After that macOS may ask to quit and reopen cranvr.".into();
            }
            items.push(Item::Buttons(row));
        }
    }
    Page {
        id: DESKTOP.into(),
        title: model.platform.desktop_title().into(),
        short: "Desktop".into(),
        listed: true,
        items,
    }
}

fn recording_page(settings: &AppSettings, model: &AppModel) -> Page {
    let mut items = vec![Item::Heading {
        text: "Recording and screenshots".into(),
    }];
    if let Some(ctrl) = &model.recording_controls {
        items.push(Item::Buttons(Buttons {
            title: String::from("Capture now"),
            detail: ctrl.storage_detail.clone(),
            hint: String::new(),
            buttons: vec![
                Button::run(
                    if ctrl.recording_running {
                        "Stop recording"
                    } else {
                        "Record what I see"
                    },
                    "recording.toggle",
                )
                .styled(if ctrl.recording_running {
                    Style::Danger
                } else {
                    Style::Primary
                }),
                Button::run("Take screenshot", "screenshot.take"),
            ],
        }));
    }
    items.extend(
        RECORDING_SETTINGS
            .iter()
            .map(|setting| setting.item(settings, model)),
    );
    if settings.sync_headset_captures && model.media_sync_blocked {
        items.push(Item::Text {
            text: "Media read permission is blocked on the headset. Allow Photos and videos in the headset's app settings to sync native captures.".into(),
            tone: Tone::Warn,
        });
    }
    if let Some(ctrl) = &model.recording_controls {
        if !ctrl.footer_note.is_empty() {
            items.push(Item::Text {
                text: ctrl.footer_note.clone(),
                tone: Tone::Muted,
            });
        }
    }
    Page {
        id: RECORDING.into(),
        title: "Recording".into(),
        short: "Record".into(),
        listed: true,
        items,
    }
}

fn sound_page(settings: &AppSettings, model: &AppModel) -> Page {
    let mut items = vec![Item::Heading {
        text: "Sound".into(),
    }];
    items.extend(
        SOUND_SETTINGS
            .iter()
            .map(|setting| setting.item(settings, model)),
    );
    if settings.audio_output.needs_tap() {
        if let Some((false, why)) = &model.audio {
            items.push(Item::Text {
                text: format!("Sound capture issue: {why}"),
                tone: Tone::Warn,
            });
        }
    }
    if let MicrophoneSource::Mac { uid, name } = &settings.microphone {
        if !model.input_devices.iter().any(|device| device.uid == *uid) {
            items.push(Item::Text {
                text: format!("{name} is not connected. Games hear silence until it is."),
                tone: Tone::Warn,
            });
        }
    }
    Page {
        id: SOUND.into(),
        title: "Sound".into(),
        short: "Sound".into(),
        listed: true,
        items,
    }
}

fn wine_page(settings: &AppSettings, model: &AppModel) -> Page {
    let mut items = vec![Item::Heading {
        text: "Wine".into(),
    }];
    if !model.wine_engine_label.is_empty() {
        items.push(Item::Text {
            text: format!("Wine: {}", model.wine_engine_label),
            tone: Tone::Muted,
        });
    }
    if !model.wine_prefix_label.is_empty() {
        items.push(Item::Text {
            text: format!("Prefix: {}", model.wine_prefix_label),
            tone: Tone::Muted,
        });
    }
    items.extend(
        WINE_SETTINGS
            .iter()
            .map(|setting| setting.item(settings, model)),
    );
    if settings.wine.openvr == OpenVr::SteamVr
        && model.steam == SteamState::Ready
        && !model.steamvr_installed
    {
        items.push(steamvr_install_item(model.platform));
    }
    Page {
        id: WINE.into(),
        title: "Wine".into(),
        short: "Wine".into(),
        listed: true,
        items,
    }
}

fn steamvr_install_item(platform: HostPlatform) -> Item {
    Item::Buttons(Buttons {
        title: "SteamVR is not installed".into(),
        detail: "SteamVR mode needs SteamVR in your Steam library.".into(),
        buttons: vec![Button::run("Install SteamVR", "steam.install_steamvr")
            .styled(Style::Primary)],
        hint: format!(
            "Opens Steam's install dialog for SteamVR on {}.",
            platform.this_host()
        ),
    })
}

fn headset_page(settings: &AppSettings, model: &AppModel) -> Page {
    let mut items = vec![Item::Heading {
        text: "Headset".into(),
    }];
    items.extend(
        HEADSET_SETTINGS
            .iter()
            .map(|setting| setting.item(settings, model)),
    );
    if settings.headset_room.is_none()
        || settings.headset_volume.is_none()
        || settings.headset_interface.is_none()
        || settings.headset_theme.is_none()
        || settings.headset_super_resolution.is_none()
    {
        items.push(Item::Text {
            text: "The headset tells its own choice when it connects.".into(),
            tone: Tone::Muted,
        });
    }
    Page {
        id: HEADSET.into(),
        title: "Headset".into(),
        short: "Headset".into(),
        listed: true,
        items,
    }
}

fn programs_page(model: &AppModel) -> Page {
    let mut items = vec![Item::Heading {
        text: format!("Programs on {}", model.platform.this_host()),
    }];
    if model.found_programs.is_empty() {
        items.push(Item::Text {
            text: "No other Windows program in the Steam libraries or in C:\\Games.".into(),
            tone: Tone::Muted,
        });
    }
    for path in &model.found_programs {
        let folder = path
            .parent()
            .and_then(|folder| folder.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let file = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let subject = path.display().to_string();
        items.push(Item::Buttons(Buttons {
            title: folder,
            detail: file,
            buttons: vec![
                Button::run("Add", "programs.add")
                    .of(subject.clone())
                    .styled(Style::Primary),
                Button::run("Run once", "programs.run").of(subject),
            ],
            hint: String::new(),
        }));
    }
    items.push(Item::Text {
        text: "Add puts the program in the list of games with its own options. Run once starts it as it is.".into(),
        tone: Tone::Muted,
    });
    Page {
        id: PROGRAMS.into(),
        title: "Add a game".into(),
        short: "Add game".into(),
        listed: true,
        items,
    }
}

fn log_page(model: &AppModel) -> Page {
    let mut items = vec![Item::Heading { text: "Log".into() }];
    if model.log_watching {
        let lines: Vec<&String> = model.log.iter().rev().take(LOG_LINES).collect();
        for line in lines.into_iter().rev() {
            items.push(Item::Text {
                text: line.chars().take(140).collect(),
                tone: Tone::Muted,
            });
        }
    } else {
        items.push(Item::Text {
            text: "The newest lines of the log show here for a minute.".into(),
            tone: Tone::Muted,
        });
    }
    items.push(Item::Buttons(Buttons {
        buttons: vec![Button::run("Show the newest lines", "log.watch")],
        ..Default::default()
    }));
    Page {
        id: LOG.into(),
        title: "Log".into(),
        short: "Log".into(),
        listed: true,
        items,
    }
}

fn host_page(model: &AppModel) -> Page {
    let title = model.platform.host_page_title();
    let short = model.platform.host_page_short();
    let page_id = if model.platform.is_mac() { MAC } else { HOST };
    let mut items = vec![Item::Heading { text: title.into() }];
    items.push(Item::Buttons(Buttons {
        title: if model.running {
            "The host runs".into()
        } else {
            "The host is stopped".into()
        },
        buttons: vec![Button::run(
            if model.running {
                "Restart the host"
            } else {
                "Start the host"
            },
            "host.restart",
        )],
        hint: "A new start of the host stops the stream for a moment. The headset reconnects by itself.".into(),
        ..Default::default()
    }));
    if let Some(problem) = &model.settings_problem {
        items.push(Item::Text {
            text: problem.clone(),
            tone: Tone::Warn,
        });
        if model.settings_broken {
            items.push(Item::Buttons(Buttons {
                title: "Reset broken settings".into(),
                detail: String::new(),
                buttons: vec![Button::run("Reset settings", "settings.reset")
                    .styled(Style::Danger)],
                hint: "This moves the unreadable file to app.json.broken and writes the standard settings.".into(),
            }));
        }
    }
    match &model.native {
        None => items.push(Item::Text {
            text: "The host tells which headsets are paired while it runs.".into(),
            tone: Tone::Normal,
        }),
        Some(native) if native.paired.is_empty() => items.push(Item::Text {
            text: "No headset is paired yet.".into(),
            tone: Tone::Normal,
        }),
        Some(native) => {
            items.push(Item::Heading {
                text: "Paired headsets".into(),
            });
            for headset in &native.paired {
                let duplicate = native
                    .paired
                    .iter()
                    .filter(|other| other.name == headset.name)
                    .count()
                    > 1;
                let detail = if duplicate {
                    headset.key.get(..8).unwrap_or(&headset.key).to_string()
                } else {
                    String::new()
                };
                items.push(Item::Buttons(Buttons {
                    title: headset.name.clone(),
                    detail,
                    buttons: vec![Button::run("Forget", "pairing.forget")
                        .of(headset.key.clone())
                        .styled(Style::Danger)],
                    hint: String::new(),
                }));
            }
            items.push(Item::Text {
                text: format!(
                    "A forgotten headset must pair again with Allow on {}.",
                    model.platform.this_host()
                ),
                tone: Tone::Muted,
            });
        }
    }
    let port = model
        .native
        .as_ref()
        .map_or(model.default_native_port, |native| native.port);
    let addresses: Vec<String> = model.lan.iter().map(|ip| format!("{ip}:{port}")).collect();
    items.push(Item::Text {
        text: if addresses.is_empty() {
            format!("{} has no address on a local network.", title)
        } else {
            format!(
                "Addresses of {}: {}",
                model.platform.this_host(),
                addresses.join(", ")
            )
        },
        tone: Tone::Muted,
    });
    Page {
        id: page_id.into(),
        title: title.into(),
        short: short.into(),
        listed: true,
        items,
    }
}

fn game_page_of(settings: &AppSettings, model: &AppModel, game: &GameEntry) -> Option<Page> {
    let program = game.program.as_deref()?;
    let mut page = options_page(settings, model, program);
    page.title = game.name.clone();
    let is_running = runs(model, program);
    let mut buttons = Vec::new();
    if game.playable {
        buttons.push(
            Button::run(if is_running { "Playing" } else { "Play" }, "game.play")
                .of(program.to_string())
                .styled(Style::Primary)
                .running(
                    "Starting...",
                    busy(model, &PendingRequest::Play(program.to_string())),
                ),
        );
    }
    if is_running {
        buttons.push(
            Button::run("Stop", "steam.stop")
                .styled(Style::Danger)
                .running("Stopping...", busy(model, &PendingRequest::StopSteam)),
        );
    }
    if game.app_id.is_empty() {
        buttons.push(
            Button::run("Remove", "game.remove")
                .of(program.to_string())
                .styled(Style::Danger),
        );
    }
    if !buttons.is_empty() {
        page.items.push(Item::Buttons(Buttons {
            buttons,
            ..Default::default()
        }));
    }
    page.items.extend(cloud_note(settings, model, game, program));
    Some(page)
}

fn cloud_note(
    settings: &AppSettings,
    model: &AppModel,
    game: &GameEntry,
    program: &str,
) -> Option<Item> {
    let app_id = settings
        .launch
        .get(program)
        .map(|o| o.steam_app_id.trim())
        .filter(|s| !s.is_empty())
        .or_else(|| (!game.app_id.is_empty()).then_some(game.app_id.as_str()))?;
    let text = model.cloud.get(app_id)?;
    Some(Item::Text {
        text: text.clone(),
        tone: Tone::Warn,
    })
}

/// The launch options of `program` as a page: its VR system, render size, refresh rate,
/// graphics API, eye options, and launch summary.
pub fn options_page(settings: &AppSettings, model: &AppModel, program: &str) -> Page {
    let options = settings.launch.get(program).cloned().unwrap_or_default();
    let engine = match model
        .games
        .iter()
        .find(|game| game.program.as_deref() == Some(program))
    {
        Some(game) => game.engine,
        None => model.last_game_engine,
    };
    let mut items = vec![Item::Heading {
        text: "Overrides for this game".into(),
    }];
    for setting in GAME_SETTINGS {
        if setting.id == "game.graphics" {
            items.push(Item::Heading {
                text: "Compatibility".into(),
            });
        }
        let label = match (setting.id, model.platform) {
            ("game.window", HostPlatform::Mac) => String::from(setting.label),
            ("game.window", platform) => format!("{} window", platform.noun()),
            _ => String::from(setting.label),
        };
        items.push(match &setting.kind {
            GameKind::Choice { options: offered, get, .. } => Item::Choice(Choice {
                id: setting.id.into(),
                subject: Some(program.to_string()),
                label,
                options: offered(settings),
                value: get(&options),
                hint: match setting.id {
                    "game.render_scale" => RENDER_SCALE_HINT.into(),
                    "game.refresh_rate" => {
                        if model.platform.is_mac() {
                            REFRESH_RATE_HINT_MAC.into()
                        } else {
                            REFRESH_RATE_HINT_HOST.into()
                        }
                    }
                    "game.openvr" => OPENVR_HINT.into(),
                    "game.graphics" => {
                        if model.platform.is_mac() {
                            GRAPHICS_HINT_MAC.into()
                        } else {
                            GRAPHICS_HINT_HOST.into()
                        }
                    }
                    "game.window" => {
                        if model.platform.is_mac() {
                            WINDOW_HINT_MAC.into()
                        } else {
                            WINDOW_HINT_HOST.into()
                        }
                    }
                    _ => String::new(),
                },
                restarts: false,
                shape: ChoiceShape::Keys,
            }),
            GameKind::Toggle { get, .. } => Item::Toggle(Toggle {
                id: setting.id.into(),
                subject: Some(program.to_string()),
                label,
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
                label,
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
        let learned = learned_share(model, program);
        let reason = match setting.id {
            "game.render_scale" => render_scale_line(settings.game_scale, options.render_scale, learned),
            "game.refresh_rate" => refresh_rate_line(settings.fps, launch::refresh_rate_override(&options)),
            "game.graphics" => graphics_line(&options, engine, model.platform),
            "game.window" => window_line(&settings.wine, &options, engine, model.platform),
            "game.openvr" if options.openvr.is_some() => options.openvr_reason.clone(),
            "game.eye_per_pass" if options.eye_per_pass => options.eye_per_pass_reason.clone(),
            "game.eye_one_pass" if options.eye_one_pass => options.eye_one_pass_reason.clone(),
            "game.steam_app_id" if !options.steam_app_id.is_empty() => options.steam_app_id_reason.clone(),
            _ => String::new(),
        };
        if !reason.is_empty() {
            items.push(Item::Text {
                text: reason,
                tone: Tone::Muted,
            });
        }
        if setting.id == "game.render_scale" && options.render_scale.is_none() && learned.is_some() {
            items.push(Item::Buttons(Buttons {
                buttons: vec![Button::run("Reset learned size", "game.size.forget")
                    .of(program.to_string())],
                ..Default::default()
            }));
        }
    }
    if launch::openvr(&settings.wine, &options) == OpenVr::SteamVr
        && model.steam == SteamState::Ready
        && !model.steamvr_installed
    {
        items.push(steamvr_install_item(model.platform));
    }
    let summary = launch::summary(&settings.wine, &options, engine);
    items.push(Item::Text {
        text: if summary.is_empty() {
            "The game starts with nothing added.".into()
        } else {
            format!("The game starts with: {summary}")
        },
        tone: Tone::Muted,
    });
    Page {
        id: game_page(program),
        title: program.rsplit('\\').next().unwrap_or(program).to_string(),
        short: "Options".into(),
        listed: false,
        items,
    }
}

fn known_program(model: &AppModel, program: &str) -> bool {
    model
        .games
        .iter()
        .any(|game| game.program.as_deref() == Some(program))
        || model.last_game_program.as_deref() == Some(program)
}

/// Side effect returned by [`apply`] for the host runtime to execute.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Play(GameEntry),
    StopAll,
    ForgetSizes,
    ForgetGameSize(String),
    SyncGameSizes,
    Setup,
    OpenSteam,
    InstallSteamVr,
    ResetBrokenSettings,
    TellConnection(Connection),
    DownloadUsb,
    RestartHost,
    AskPermission(PermissionKind),
    PermissionSettings(PermissionKind),
    ToHeadset(Request),
    AddProgram(PathBuf),
    RunProgram(PathBuf),
    WatchLog,
    ToggleRecording,
    StartCropRecording { stream: u8, bounds_uv: [f32; 4] },
    TakeScreenshot,
    SetCaptureConfig(CaptureSource, bool),
    ForgetPairing(String),
    SetHeadsetCounters(bool),
    TestRecommendedSettings,
    TellGameScale(f32),
    TellAudioOutput(AudioOutput),
    RemoveAddedGame(String),
    LiftWindow(u32),
    DropWindow(u32),
    FocusWindow(u32),
    ToggleDesktopLayout,
    SwitchWorkspace(u8),
    SetFloorHeightCm(Option<i16>),
    SetPredictPoses(bool),
}

/// Result of applying a console or desktop UI request.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Outcome {
    pub changed: bool,
    pub restart: bool,
    pub effects: Vec<Effect>,
    pub pending: Option<PendingRequest>,
    pub refused: Option<String>,
}

impl Outcome {
    fn refused(why: String) -> Self {
        Self {
            refused: Some(why),
            ..Default::default()
        }
    }
}

/// Applies a console or desktop UI request to `settings` and returns side effects.
pub fn apply(settings: &mut AppSettings, model: &AppModel, request: &Request) -> Outcome {
    if let Request::Set { id, subject: None, value } = request {
        if id == "headset.counters" {
            return match value.as_str() {
                ON => Outcome {
                    effects: vec![Effect::SetHeadsetCounters(true)],
                    ..Default::default()
                },
                OFF => Outcome {
                    effects: vec![Effect::SetHeadsetCounters(false)],
                    ..Default::default()
                },
                _ => Outcome::refused(format!("headset.counters has no choice {value}")),
            };
        }
    }
    if request.id().starts_with("headset.") {
        return Outcome {
            effects: vec![Effect::ToHeadset(request.clone())],
            ..Default::default()
        };
    }
    match request {
        Request::Set { id, subject: None, value } if id == "controls" => {
            match cranvr_common::controls::Controls::from_json(value) {
                Some(controls) => {
                    let changed = settings.controls != controls;
                    settings.controls = controls;
                    Outcome {
                        changed,
                        ..Default::default()
                    }
                }
                None => Outcome::refused("The headset sent controls that cranvr cannot read".into()),
            }
        }
        Request::Set { id, subject: None, value } => {
            let Some(setting) = setting(id) else {
                return Outcome::refused(format!("cranvr has no setting {id}"));
            };
            let before = settings.clone();
            if !setting.set(settings, model, value) {
                return Outcome::refused(format!("{} has no choice {value}", setting.label));
            }
            let changed = *settings != before;
            let crosses_panel =
                setting.id == "game_scale" && (before.game_scale > 1.005) != (settings.game_scale > 1.005);
            let audio_headset_changed = setting.id == "audio_output"
                && before.audio_output.sends_to_headset() != settings.audio_output.sends_to_headset();
            let effects = if changed && setting.id == "connection" {
                vec![Effect::TellConnection(settings.connection)]
            } else if changed && matches!(setting.id, "capture_source" | "sync_headset_captures") {
                vec![Effect::SetCaptureConfig(
                    settings.capture_source,
                    settings.sync_headset_captures,
                )]
            } else if changed && setting.id == "audio_output" && !audio_headset_changed {
                vec![Effect::TellAudioOutput(settings.audio_output)]
            } else if changed && setting.id == "game_scale" && crosses_panel {
                vec![Effect::SyncGameSizes]
            } else if changed && setting.id == "game_scale" {
                vec![
                    Effect::TellGameScale(settings.game_scale),
                    Effect::SyncGameSizes,
                ]
            } else if changed && setting.id == "vr.floor_height" {
                vec![Effect::SetFloorHeightCm(settings.floor_height_cm)]
            } else if changed && setting.id == "vr.predict_poses" {
                vec![Effect::SetPredictPoses(settings.predict_poses)]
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
                restart: changed
                    && ((setting.restarts && live_setting) || crosses_panel || audio_headset_changed),
                effects,
                ..Default::default()
            }
        }
        Request::Set { id, subject: Some(program), value } => {
            let Some(setting) = GAME_SETTINGS.iter().find(|setting| setting.id == id) else {
                return Outcome::refused(format!("cranvr has no game setting {id}"));
            };
            if !known_program(model, program) {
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
            Outcome {
                changed,
                effects,
                ..Default::default()
            }
        }
        Request::Run { id, subject } if id.starts_with("programs.") => {
            match model
                .found_programs
                .iter()
                .find(|path| Some(path.display().to_string().as_str()) == subject.as_deref())
            {
                Some(path) if id == "programs.add" => Outcome {
                    effects: vec![Effect::AddProgram(path.clone())],
                    ..Default::default()
                },
                Some(path) if id == "programs.run" => Outcome {
                    effects: vec![Effect::RunProgram(path.clone())],
                    ..Default::default()
                },
                Some(_) => Outcome::refused(format!("cranvr has no action {id}")),
                None => Outcome::refused(format!(
                    "cranvr found no such program on {}",
                    model.platform.this_host()
                )),
            }
        }
        Request::Run { id, subject } if id == "pairing.forget" => match model
            .native
            .as_ref()
            .and_then(|native| {
                native
                    .paired
                    .iter()
                    .find(|headset| Some(headset.key.as_str()) == subject.as_deref())
            }) {
            Some(headset) => Outcome {
                effects: vec![Effect::ForgetPairing(headset.key.clone())],
                ..Default::default()
            },
            None => Outcome::refused(format!(
                "That headset is not paired with {}",
                model.platform.this_host()
            )),
        },
        Request::Run { id, subject } => run(settings, model, id, subject.as_deref()),
    }
}

fn permission_of(key: Option<&str>) -> Option<PermissionKind> {
    PermissionKind::ALL
        .into_iter()
        .find(|permission| Some(permission.key()) == key)
}

fn run(settings: &mut AppSettings, model: &AppModel, id: &str, subject: Option<&str>) -> Outcome {
    let game = || {
        subject.and_then(|program| {
            model
                .games
                .iter()
                .find(|game| game.program.as_deref() == Some(program))
        })
    };
    match id {
        "game.play" => match game() {
            Some(game) if game.playable => {
                if model.game_support_outdated {
                    return Outcome::refused(model.game_support_outdated_message.clone());
                }
                let program = game.program.clone().unwrap_or_default();
                if runs(model, &program) || busy(model, &PendingRequest::Play(program.clone())) {
                    return Outcome::default();
                }
                if model.pending.as_ref().is_some_and(|p| {
                    matches!(p.request, PendingRequest::Play(_))
                        && p.progress == PendingProgress::Running
                }) {
                    return Outcome::refused(
                        "Another game is already starting. Wait for it or press Stop first.".into(),
                    );
                }
                if model.game_program.is_some() {
                    return Outcome::refused("A game is already running. Press Stop first.".into());
                }
                Outcome {
                    effects: vec![Effect::Play(game.clone())],
                    pending: Some(PendingRequest::Play(program)),
                    ..Default::default()
                }
            }
            _ => Outcome::refused(format!(
                "The console asked for {}, which is not installed",
                subject.unwrap_or("a game")
            )),
        },
        "steam.stop" => {
            if busy(model, &PendingRequest::StopSteam) {
                return Outcome::default();
            }
            Outcome {
                effects: vec![Effect::StopAll],
                pending: Some(PendingRequest::StopSteam),
                ..Default::default()
            }
        }
        "sizes.forget" => Outcome {
            effects: vec![Effect::ForgetSizes],
            ..Default::default()
        },
        "game.size.forget" => match subject {
            Some(program) if known_program(model, program) => Outcome {
                effects: vec![Effect::ForgetGameSize(program.to_string())],
                ..Default::default()
            },
            _ => Outcome::refused(format!(
                "cranvr knows no game with the program {}",
                subject.unwrap_or("without a path")
            )),
        },
        "setup.start" => {
            if model.setup.as_ref().is_some_and(SetupState::running) {
                return Outcome::default();
            }
            Outcome {
                effects: vec![Effect::Setup],
                ..Default::default()
            }
        }
        "steam.open" => {
            if model.game_support_outdated {
                return Outcome::refused(model.game_support_outdated_message.clone());
            }
            if model.steam_running || busy(model, &PendingRequest::OpenSteam) {
                return Outcome::default();
            }
            Outcome {
                effects: vec![Effect::OpenSteam],
                pending: Some(PendingRequest::OpenSteam),
                ..Default::default()
            }
        }
        "steam.install_steamvr" => Outcome {
            effects: vec![Effect::InstallSteamVr],
            ..Default::default()
        },
        "settings.reset" => Outcome {
            effects: vec![Effect::ResetBrokenSettings],
            ..Default::default()
        },
        "usb.download" => Outcome {
            effects: vec![Effect::DownloadUsb],
            ..Default::default()
        },
        "host.restart" => Outcome {
            effects: vec![Effect::RestartHost],
            ..Default::default()
        },
        "stream.recommend.test" => {
            if matches!(model.recommend, RecommendState::Running) {
                return Outcome::default();
            }
            if model.game.is_some() || model.game_program.is_some() {
                return Outcome::refused(
                    "Stop the running game before testing for recommended settings.".into(),
                );
            }
            Outcome {
                effects: vec![Effect::TestRecommendedSettings],
                ..Default::default()
            }
        }
        "stream.recommend.apply" => match &model.recommend {
            RecommendState::Ready(rec) => {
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
                Outcome {
                    changed: applied.changed,
                    restart,
                    effects,
                    ..Default::default()
                }
            }
            _ => Outcome::refused("Run the recommended settings test first.".into()),
        },
        "log.watch" => Outcome {
            effects: vec![Effect::WatchLog],
            ..Default::default()
        },
        "recording.toggle" => Outcome {
            effects: vec![Effect::ToggleRecording],
            ..Default::default()
        },
        "recording.crop" => match crate::parse_crop_subject(subject) {
            Some((stream, bounds_uv)) => Outcome {
                effects: vec![Effect::StartCropRecording { stream, bounds_uv }],
                ..Default::default()
            },
            None => Outcome::refused("cranvr could not read the display crop bounds".into()),
        },
        "screenshot.take" => Outcome {
            effects: vec![Effect::TakeScreenshot],
            ..Default::default()
        },
        "permission.ask" | "permission.settings" => match permission_of(subject) {
            Some(permission) if id == "permission.ask" => Outcome {
                effects: vec![Effect::AskPermission(permission)],
                ..Default::default()
            },
            Some(permission) => Outcome {
                effects: vec![Effect::PermissionSettings(permission)],
                ..Default::default()
            },
            None => Outcome::refused(format!(
                "cranvr has no permission {}",
                subject.unwrap_or("without a name")
            )),
        },
        "game.remove" => match game() {
            Some(game) if game.app_id.is_empty() => Outcome {
                changed: true,
                effects: vec![Effect::RemoveAddedGame(
                    game.program.clone().unwrap_or_default(),
                )],
                ..Default::default()
            },
            _ => Outcome::refused("Only a game that you added from a folder can be removed".into()),
        },
        "window.lift" => match subject.and_then(|s| s.parse::<u32>().ok()) {
            Some(win_id) => Outcome {
                effects: vec![Effect::LiftWindow(win_id)],
                ..Default::default()
            },
            None => Outcome::refused("Invalid window id".into()),
        },
        "window.drop" => match subject.and_then(|s| s.parse::<u32>().ok()) {
            Some(win_id) => Outcome {
                effects: vec![Effect::DropWindow(win_id)],
                ..Default::default()
            },
            None => Outcome::refused("Invalid window id".into()),
        },
        "window.focus" => match subject.and_then(|s| s.parse::<u32>().ok()) {
            Some(win_id) => Outcome {
                effects: vec![Effect::FocusWindow(win_id)],
                ..Default::default()
            },
            None => Outcome::refused("Invalid window id".into()),
        },
        "cranos.layout" => Outcome {
            effects: vec![Effect::ToggleDesktopLayout],
            ..Default::default()
        },
        "cranos.workspace" => match subject.and_then(|s| s.parse::<u8>().ok()) {
            Some(ws) => Outcome {
                effects: vec![Effect::SwitchWorkspace(ws)],
                ..Default::default()
            },
            None => Outcome::refused("Invalid workspace index".into()),
        },
        _ => Outcome::refused(format!("cranvr has no action {id}")),
    }
}

/// Builds the canonical `vr-menu.json` payload shared by macOS and CranOS hosts.
pub fn vr_menu_json(
    settings: &AppSettings,
    model: &AppModel,
    notice: Option<&str>,
    status: Option<&str>,
) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "pages": pages(settings, model),
        "controls": settings.controls,
        "headset": {
            "room": settings.headset_room,
            "volume": settings.headset_volume,
            "interface": settings.headset_interface,
            "theme": settings.headset_theme,
            "super_resolution": settings.headset_super_resolution,
        },
    });
    if let Some(text) = notice {
        if !text.is_empty() {
            obj["notice"] = serde_json::Value::String(text.to_string());
        }
    }
    if let Some(text) = status {
        if !text.is_empty() {
            obj["status"] = serde_json::Value::String(text.to_string());
        }
    }
    obj
}
