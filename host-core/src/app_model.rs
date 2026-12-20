//! Platform-independent settings, model snapshot, and host capability types shared by
//! macOS `cranvr-app`, bare-metal `cranos`, and Linux `cranvr-nvenc-host`.

use crate::{
    host_menu::DesktopWindowEntry,
    launch::{Engine, GameOptions, WineOptions},
    recommend::{RecommendState, StreamPath},
    CaptureSource,
};
use cranvr_common::{
    audio::AudioOutput,
    codec::StreamCodec,
    controls::Controls,
    foveation::FoveationLevel,
    game_sizes,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(feature = "std-fs")]
use std::fs;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    net::Ipv4Addr,
    path::{Path, PathBuf},
};

/// Operating system / host integration driving the shared CranVR pages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostPlatform {
    /// macOS desktop app (`cranvr-app`).
    #[default]
    Mac,
    /// Bare-metal CranOS kernel + GPU-service host.
    CranOs,
    /// Linux NVENC host (`cranvr-nvenc-host`).
    Linux,
}

impl HostPlatform {
    /// Short proper noun for the host machine (`"Mac"`, `"CranOS"`, `"Linux"`).
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Mac => "Mac",
            Self::CranOs => "CranOS",
            Self::Linux => "Linux",
        }
    }

    /// Phrase identifying the current machine (`"this Mac"`, `"CranOS"`, `"this host"`).
    pub const fn this_host(self) -> &'static str {
        match self {
            Self::Mac => "this Mac",
            Self::CranOs => "CranOS",
            Self::Linux => "this host",
        }
    }

    /// Title of the host status / pairing page.
    pub const fn host_page_title(self) -> &'static str {
        match self {
            Self::Mac => "This Mac",
            Self::CranOs => "CranOS Host",
            Self::Linux => "This Host",
        }
    }

    /// Short tab label of the host status / pairing page.
    pub const fn host_page_short(self) -> &'static str {
        match self {
            Self::Mac => "Mac",
            Self::CranOs => "Host",
            Self::Linux => "Host",
        }
    }

    /// Desktop page heading.
    pub const fn desktop_heading(self) -> &'static str {
        match self {
            Self::Mac => "Mac desktop in VR",
            Self::CranOs => "CranOS desktop in VR",
            Self::Linux => "Desktop in VR",
        }
    }

    /// Desktop page title.
    pub const fn desktop_title(self) -> &'static str {
        match self {
            Self::Mac => "Mac desktop",
            Self::CranOs => "Desktop",
            Self::Linux => "Desktop",
        }
    }

    /// Whether this host runs on macOS (enables Rosetta, TCC permissions, macOS virtual display,
    /// scaled-display unscaling, and Google platform-tools download).
    pub const fn is_mac(self) -> bool {
        matches!(self, Self::Mac)
    }

    /// Whether this host exposes CranOS playspace / pose-prediction / workspace controls.
    pub const fn is_cranos(self) -> bool {
        matches!(self, Self::CranOs)
    }
}

/// How the stream reaches the headset: the Connection setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Connection {
    /// The cable while the headset is plugged in, else Wi-Fi.
    #[default]
    Automatic,
    /// Wi-Fi only: the cable's link is taken away.
    WiFi,
    /// The cable: the window says when the headset is not on it.
    Usb,
}

impl Connection {
    pub fn allows_usb(self) -> bool {
        self != Connection::WiFi
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::WiFi => "wifi",
            Self::Usb => "usb",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "automatic" => Some(Self::Automatic),
            "wifi" => Some(Self::WiFi),
            "usb" => Some(Self::Usb),
            _ => None,
        }
    }

    pub const fn code(self) -> u8 {
        match self {
            Self::Automatic => 0,
            Self::WiFi => 1,
            Self::Usb => 2,
        }
    }

    pub const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::WiFi,
            2 => Self::Usb,
            _ => Self::Automatic,
        }
    }
}

/// What games hear from the device `"cranvr microphone"`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MicrophoneSource {
    /// The headset's microphone.
    #[default]
    Headset,
    /// A host input device: its UID and display name.
    Mac { uid: String, name: String },
    /// Silence.
    Off,
}

impl MicrophoneSource {
    /// The line of `microphone.txt` that Wine's driver reads.
    pub fn line(&self) -> String {
        match self {
            Self::Headset => String::from("headset"),
            Self::Mac { uid, .. } => format!("mac {uid}"),
            Self::Off => String::from("off"),
        }
    }
}

/// An audio input device on the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputDevice {
    pub uid: String,
    pub name: String,
}

/// A program that the user added from a folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddedGame {
    /// The name that the lists show: the folder's name.
    pub name: String,
    /// The program path on the host.
    pub program: PathBuf,
}

fn default_predict_poses() -> bool {
    true
}

/// Canonical CranVR settings shared across macOS, CranOS, and Linux hosts.
///
/// Field names and defaults match macOS `app.json` verbatim so existing configs load unchanged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub fps: u32,
    pub mbps: u32,
    /// Encode eye frames in 10-bit HEVC (`Main10`) to remove dark gradient banding.
    pub ten_bit: bool,
    /// Eye-stream codec choice (`auto`, `hevc`, or `eac`).
    pub stream_codec: StreamCodec,
    /// How strongly the host foveates each eye.
    pub foveation_level: FoveationLevel,
    pub desktop: bool,
    /// Desktop captures per second.
    pub desktop_fps: u32,
    /// The last game started.
    pub game: String,
    /// Start the host when the window opens.
    pub autostart: bool,
    /// How the stream reaches the headset.
    pub connection: Connection,
    /// Where host and game sound plays while a headset is active.
    pub audio_output: AudioOutput,
    /// Optional added virtual display size in points (macOS).
    pub virtual_display: Option<(u32, u32)>,
    /// Virtual display becomes main display while a headset is connected (macOS).
    pub vr_main_display: bool,
    /// Move the cranvr window into VR while a headset is connected (macOS).
    pub window_in_vr: bool,
    /// A game renders each eye at this share of the stream's eye size.
    pub game_scale: f32,
    /// Automatically lower a game's per-game render size after a slow run of 5 minutes or more.
    pub auto_game_scale: bool,
    /// Games under Wine may use at most this many MSAA samples; 0 leaves it to the game.
    pub game_msaa_limit: u32,
    /// While a game runs, a display in a scaled mode shows its panel's own pixels (macOS).
    pub unscale_displays: bool,
    /// A game without hand tracking gets controllers made of the headset's tracked hands.
    pub hand_controllers: bool,
    /// What each button of each controller does in the headset's panels.
    pub controls: Controls,
    /// The launch options of each Windows program, keyed by its program string.
    pub launch: BTreeMap<String, GameOptions>,
    /// The options of every Windows program that cranvr starts.
    pub wine: WineOptions,
    /// The games that the user added from a folder, in the order of adding.
    pub added_games: Vec<AddedGame>,
    /// What games under Wine hear from `"cranvr microphone"`.
    pub microphone: MicrophoneSource,
    /// What the headset shows behind its panels while no game runs (`"passthrough"` or `"scene"`).
    pub headset_room: Option<String>,
    /// How loud the headset plays host sound, in percent (`100..=300`).
    pub headset_volume: Option<u32>,
    /// How the headset draws its menus (`"3d"` or `"flat"`).
    pub headset_interface: Option<String>,
    /// The colors of the headset's 3D menus (`"cyan"` or `"amber"`).
    pub headset_theme: Option<String>,
    /// On-headset Snapdragon Game Super Resolution level (`"off"`, `"low"`, `"medium"`, `"high"`).
    pub headset_super_resolution: Option<String>,
    /// A recording of what the headset shows takes the headset's microphone too.
    pub recording_microphone: bool,
    /// Where recordings and screenshots capture from.
    pub capture_source: CaptureSource,
    /// Automatically copies native Quest screenshots and recordings (`Meta+Trigger`) over cranvr's link.
    pub sync_headset_captures: bool,
    /// CranOS playspace floor height override in centimetres (`None` = headset stage floor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floor_height_cm: Option<i16>,
    /// CranOS motion pose prediction toggle (`true` by default).
    #[serde(default = "default_predict_poses")]
    pub predict_poses: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            fps: 120,
            mbps: 100,
            ten_bit: false,
            stream_codec: StreamCodec::default(),
            foveation_level: FoveationLevel::default(),
            desktop: true,
            desktop_fps: 30,
            game: String::new(),
            autostart: true,
            connection: Connection::Automatic,
            audio_output: AudioOutput::default(),
            virtual_display: None,
            vr_main_display: false,
            window_in_vr: false,
            game_scale: 0.7,
            auto_game_scale: true,
            game_msaa_limit: 2,
            unscale_displays: true,
            hand_controllers: true,
            controls: Controls::default(),
            launch: BTreeMap::new(),
            wine: WineOptions::default(),
            added_games: Vec::new(),
            microphone: MicrophoneSource::default(),
            headset_room: None,
            headset_volume: None,
            headset_interface: None,
            headset_theme: None,
            headset_super_resolution: None,
            recording_microphone: false,
            capture_source: CaptureSource::Auto,
            sync_headset_captures: false,
            floor_height_cm: None,
            predict_poses: true,
        }
    }
}

/// Steam / Wine installation state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SteamState {
    #[default]
    NoWine,
    NotInstalled,
    NeedsSetup,
    Ready,
}

/// One game entry shown on the Play page and given a `game:<program>` Options page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GameEntry {
    /// Steam App ID, or empty for a user-added program.
    pub app_id: String,
    /// Display name shown on the Play page.
    pub name: String,
    /// Canonical program key used in `settings.launch` and `game:<program>` requests.
    /// When `None`, the game has no playable executable.
    pub program: Option<String>,
    /// Whether the game has a runnable executable (`Play` button enabled).
    pub playable: bool,
    /// Detected game engine, if known.
    pub engine: Option<Engine>,
}

/// macOS setup step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupStep {
    Rosetta,
    GameSupport,
    Steam,
}

impl SetupStep {
    pub fn title(self) -> &'static str {
        match self {
            Self::Rosetta => "Rosetta 2",
            Self::GameSupport => "Game support",
            Self::Steam => "Steam for Windows",
        }
    }

    pub fn describe(self, state: SteamState) -> &'static str {
        match (self, state) {
            (Self::Rosetta, _) => "Lets this Mac run Wine's Intel code. macOS asks for your Mac password once.",
            (Self::GameSupport, SteamState::NoWine) => "Wine runs Windows games on a Mac. This adds its graphics layer (DXMT) and the VR runtime (OpenXR). A download of about 320 MB.",
            (Self::GameSupport, _) => "Updates the OpenXR runtime and DXMT in Wine.",
            (Self::Steam, SteamState::NeedsSetup) => "Steam needs its 64-bit update or web helper repair. This takes a minute.",
            (Self::Steam, _) => "Installs Steam and prepares it for this Mac. A download of about 1.6 GB.",
        }
    }
}

/// Progress of one setup step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupProgress {
    Waiting,
    Working(String),
    Done,
    Failed(String),
}

/// Active or last setup run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupState {
    pub steps: Vec<(SetupStep, SetupProgress)>,
}

impl SetupState {
    pub fn running(&self) -> bool {
        !self.failed()
            && self
                .steps
                .iter()
                .any(|(_, p)| matches!(p, SetupProgress::Waiting | SetupProgress::Working(_)))
    }

    pub fn failed(&self) -> bool {
        self.steps
            .iter()
            .any(|(_, p)| matches!(p, SetupProgress::Failed(_)))
    }
}

/// Plans setup steps required on macOS.
pub fn setup_plan(rosetta: bool, state: SteamState, game_support_outdated: bool) -> Vec<SetupStep> {
    let mut steps = Vec::new();
    if !rosetta {
        steps.push(SetupStep::Rosetta);
    }
    if state == SteamState::NoWine || game_support_outdated {
        steps.push(SetupStep::GameSupport);
    }
    if state != SteamState::Ready {
        steps.push(SetupStep::Steam);
    }
    steps
}

/// Google platform-tools download state on macOS.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum UsbDownload {
    #[default]
    Idle,
    Working(String),
    Failed(String),
}

/// USB cable / adb status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsbStatus {
    pub adb_found: bool,
    pub looked: bool,
    pub blocked: Option<String>,
    pub unauthorized: bool,
    pub download: UsbDownload,
    pub tools_hint: Option<String>,
}

/// One paired headset entry shown on the Host / This Mac page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairedHeadset {
    pub key: String,
    pub name: String,
}

/// Native host listener state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeStatus {
    pub port: u16,
    pub paired: Vec<PairedHeadset>,
}

/// Connected headset snapshot used by the shared pages.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeadsetInfo {
    pub path: Option<StreamPath>,
    pub link_kbps: Option<u32>,
    pub codec: Option<StreamCodec>,
}

/// macOS TCC permission kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionKind {
    ScreenRecording,
    SystemAudio,
    Accessibility,
}

impl PermissionKind {
    pub const ALL: [Self; 3] = [Self::ScreenRecording, Self::SystemAudio, Self::Accessibility];

    pub const fn key(self) -> &'static str {
        match self {
            Self::ScreenRecording => "screen_recording",
            Self::SystemAudio => "system_audio",
            Self::Accessibility => "accessibility",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::ScreenRecording => "Screen Recording",
            Self::SystemAudio => "System Audio Recording",
            Self::Accessibility => "Accessibility",
        }
    }

    pub const fn reason(self) -> &'static str {
        match self {
            Self::ScreenRecording => "Needed for the Mac's desktop in VR.",
            Self::SystemAudio => "Needed to hear the Mac's sound and games in the headset.",
            Self::Accessibility => "Needed to move the mouse with the controller.",
        }
    }
}

/// Request currently in progress (for "Starting...", "Opening Steam...", "Stopping..." button states).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingRequest {
    StartHost,
    OpenSteam,
    StopSteam,
    Play(String),
}

/// Progress of a pending action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingProgress {
    Running,
    NoAnswer,
    Done,
}

/// Snapshot of the active pending button action without requiring `std::time::Instant`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingView {
    pub request: PendingRequest,
    pub progress: PendingProgress,
    pub elapsed_secs: u64,
}

/// Live recording / capture action strip on the Recording page (used on CranOS / Linux and optional on Mac).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordingControls {
    pub recording_running: bool,
    pub storage_detail: String,
    pub footer_note: String,
}

/// Complete platform-independent view model read by [`crate::pages::pages`] and [`crate::pages::apply`].
#[derive(Clone, Debug, PartialEq)]
pub struct AppModel {
    pub platform: HostPlatform,
    pub running: bool,
    pub headset: Option<HeadsetInfo>,
    pub game: Option<String>,
    pub game_program: Option<String>,
    pub game_connected_elapsed_secs: Option<u64>,
    pub game_drew_frame: bool,
    pub desktop: Option<(bool, String)>,
    pub desktop_display_label: String,
    pub desktop_windows: Vec<DesktopWindowEntry>,
    pub desktop_layout_controls: bool,
    pub audio: Option<(bool, String)>,
    pub native: Option<NativeStatus>,
    pub default_native_port: u16,
    pub lan: Vec<Ipv4Addr>,
    pub usb: UsbStatus,
    pub log: VecDeque<String>,
    pub log_watching: bool,
    pub settings_problem: Option<String>,
    pub settings_broken: bool,
    pub permissions: [bool; 3],
    pub input_devices: Vec<InputDevice>,
    pub steam: SteamState,
    pub steamvr_installed: bool,
    pub rosetta: bool,
    pub steam_running: bool,
    pub steam_signed_in: bool,
    pub games: Vec<GameEntry>,
    pub cloud: HashMap<String, String>,
    pub setup: Option<SetupState>,
    pub game_support: Option<String>,
    pub game_support_expected: String,
    pub game_support_outdated: bool,
    pub game_support_outdated_message: String,
    pub wine_engine_label: String,
    pub wine_prefix_label: String,
    pub network: Vec<String>,
    pub pending: Option<PendingView>,
    pub learned_sizes: Vec<game_sizes::Entry>,
    pub found_programs: Vec<PathBuf>,
    pub media_sync_blocked: bool,
    pub recording_controls: Option<RecordingControls>,
    pub recommend: RecommendState,
    /// Optional resolved program key for `settings.game` when `settings.game` is a host path.
    pub last_game_program: Option<String>,
    /// Optional engine detected for `settings.game` when not in `games`.
    pub last_game_engine: Option<Engine>,
}

impl Default for AppModel {
    fn default() -> Self {
        Self {
            platform: HostPlatform::Mac,
            running: false,
            headset: None,
            game: None,
            game_program: None,
            game_connected_elapsed_secs: None,
            game_drew_frame: false,
            desktop: None,
            desktop_display_label: String::new(),
            desktop_windows: Vec::new(),
            desktop_layout_controls: false,
            audio: None,
            native: None,
            default_native_port: 9950,
            lan: Vec::new(),
            usb: UsbStatus::default(),
            log: VecDeque::new(),
            log_watching: false,
            settings_problem: None,
            settings_broken: false,
            permissions: [false; 3],
            input_devices: Vec::new(),
            steam: SteamState::NoWine,
            steamvr_installed: false,
            rosetta: true,
            steam_running: false,
            steam_signed_in: false,
            games: Vec::new(),
            cloud: HashMap::new(),
            setup: None,
            game_support: None,
            game_support_expected: String::new(),
            game_support_outdated: false,
            game_support_outdated_message: String::from(
                "The game support is older than this app expects. Press Update game support.",
            ),
            wine_engine_label: String::new(),
            wine_prefix_label: String::new(),
            network: Vec::new(),
            pending: None,
            learned_sizes: Vec::new(),
            found_programs: Vec::new(),
            media_sync_blocked: false,
            recording_controls: None,
            recommend: RecommendState::Idle,
            last_game_program: None,
            last_game_engine: None,
        }
    }
}

/// Whether two names of a program name the same executable (case-insensitive basename match).
pub fn same_program(a: &str, b: &str) -> bool {
    let file = |path: &str| path.rsplit(['\\', '/']).next().unwrap_or(path).to_ascii_lowercase();
    file(a) == file(b)
}

/// What a read of settings JSON gave.
#[derive(Debug, Default)]
pub struct Reading {
    pub settings: AppSettings,
    /// The entries that cranvr could not read. Each setting keeps its standard value.
    pub unreadable: Vec<Unreadable>,
    /// Why cranvr could read nothing of the file, when it could not.
    pub broken: Option<String>,
}

/// An entry of settings JSON that cranvr could not read.
#[derive(Clone, Debug, PartialEq)]
pub struct Unreadable {
    pub entry: String,
    pub reason: String,
    keep: Vec<String>,
}

impl Reading {
    /// Human-readable error for this read of the file at `path`, if there is one.
    pub fn problem(&self, path: &Path) -> Option<String> {
        let file = path.display();
        if let Some(reason) = &self.broken {
            return Some(format!(
                "cranvr cannot read its settings file {file} ({reason}). The app runs with the standard settings and saves no change. Fix the file or remove it, then open cranvr again."
            ));
        }
        let entries: Vec<String> = self
            .unreadable
            .iter()
            .map(|u| format!("{} ({})", u.entry, u.reason))
            .collect();
        match entries.len() {
            0 => None,
            1 => Some(format!(
                "cranvr cannot read one entry of its settings file {file}: {}. The app uses the standard value for it. The file keeps the entry until you change that setting.",
                entries[0]
            )),
            n => Some(format!(
                "cranvr cannot read {n} entries of its settings file {file}: {}. The app uses the standard value for each. The file keeps each entry until you change its setting.",
                entries.join("; ")
            )),
        }
    }
}

impl AppSettings {
    /// Reads settings JSON entry by entry so one invalid field never wipes unrelated settings.
    pub fn read(text: &str) -> Reading {
        let entries = match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(entries)) => entries,
            Ok(_) => {
                return Reading {
                    broken: Some("it holds no settings".into()),
                    ..Default::default()
                };
            }
            Err(e) => {
                return Reading {
                    broken: Some(e.to_string()),
                    ..Default::default()
                };
            }
        };
        let mut doc = as_value(&AppSettings::default()).unwrap_or_default();
        let mut unreadable = Vec::new();
        for (key, value) in &entries {
            take(&mut doc, std::slice::from_ref(key), value, &mut unreadable);
        }
        let settings = serde_json::from_value(doc).unwrap_or_default();
        Reading {
            settings,
            unreadable,
            broken: None,
        }
    }

    /// Formats settings JSON to save over `file`, preserving any unreadable entries from `file`
    /// that have not been overwritten.
    pub fn file_text(&self, file: Option<&str>) -> Result<String, String> {
        let reading = file.map(Self::read).unwrap_or_default();
        if let Some(reason) = reading.broken {
            return Err(format!(
                "cranvr cannot read the settings file ({reason}), so it does not save over it"
            ));
        }
        if reading.unreadable.is_empty() {
            return serde_json::to_string_pretty(self).map_err(|e| e.to_string());
        }
        let mut doc = as_value(self)?;
        let read = as_value(&reading.settings)?;
        let original: Value =
            serde_json::from_str(file.unwrap_or_default()).map_err(|e| e.to_string())?;
        for entry in &reading.unreadable {
            let unchanged = lookup(&doc, &entry.keep) == lookup(&read, &entry.keep);
            if let (true, Some(value)) = (unchanged, lookup(&original, &entry.keep)) {
                put(&mut doc, &entry.keep, value.clone());
            }
        }
        serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())
    }

    #[cfg(feature = "std-fs")]
    pub fn load_from(path: &Path) -> Reading {
        match fs::read_to_string(path) {
            Ok(text) => Self::read(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Reading::default(),
            Err(e) => Reading {
                broken: Some(e.to_string()),
                ..Default::default()
            },
        }
    }

    #[cfg(feature = "std-fs")]
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let file = match fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        let text = self.file_text(file.as_deref())?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let new = path.with_extension("json.new");
        fs::write(&new, text).map_err(|e| e.to_string())?;
        fs::rename(&new, path).map_err(|e| e.to_string())
    }
}

fn take(doc: &mut Value, path: &[String], value: &Value, unreadable: &mut Vec<Unreadable>) {
    let before = lookup(doc, path).cloned();
    put(doc, path, value.clone());
    let Err(reason) = reads(doc) else { return };
    match value {
        Value::Object(fields) => {
            let base = before
                .clone()
                .filter(Value::is_object)
                .unwrap_or_else(|| Value::Object(Default::default()));
            put(doc, path, base);
            if reads(doc).is_ok() {
                for (key, field) in fields {
                    take(doc, &[path, std::slice::from_ref(key)].concat(), field, unreadable);
                }
                return;
            }
        }
        Value::Array(items) => {
            put(doc, path, Value::Array(Vec::new()));
            if reads(doc).is_ok() {
                for (index, item) in items.iter().enumerate() {
                    let mut list = lookup(doc, path).cloned().unwrap_or_default();
                    let kept = list.clone();
                    if let Value::Array(list) = &mut list {
                        list.push(item.clone());
                    }
                    put(doc, path, list);
                    if let Err(reason) = reads(doc) {
                        put(doc, path, kept);
                        unreadable.push(Unreadable {
                            entry: format!("{}[{index}]", entry_name(path)),
                            reason,
                            keep: path.to_vec(),
                        });
                    }
                }
                return;
            }
        }
        _ => {}
    }
    match before {
        Some(before) => put(doc, path, before),
        None => remove(doc, path),
    }
    unreadable.push(Unreadable {
        entry: entry_name(path),
        reason,
        keep: path.to_vec(),
    });
}

fn as_value(settings: &AppSettings) -> Result<Value, String> {
    serde_json::to_string(settings)
        .and_then(|text| serde_json::from_str(&text))
        .map_err(|e| e.to_string())
}

fn reads(doc: &Value) -> Result<(), String> {
    serde_json::from_value::<AppSettings>(doc.clone())
        .map(drop)
        .map_err(|e| e.to_string())
}

fn lookup<'a>(doc: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(doc, |value, key| value.get(key))
}

fn put(doc: &mut Value, path: &[String], value: Value) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut parent = doc;
    for key in parents {
        let Value::Object(map) = parent else {
            return;
        };
        parent = map
            .entry(key.clone())
            .or_insert_with(|| Value::Object(Default::default()));
    }
    if let Value::Object(map) = parent {
        map.insert(last.clone(), value);
    }
}

fn remove(doc: &mut Value, path: &[String]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    if let Some(Value::Object(map)) =
        parents.iter().try_fold(doc, |value, key| value.get_mut(key))
    {
        map.remove(last);
    }
}

fn entry_name(path: &[String]) -> String {
    let mut name = String::new();
    for key in path {
        if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            if !name.is_empty() {
                name.push('.');
            }
            name.push_str(key);
        } else {
            name.push_str(&format!("[{key:?}]"));
        }
    }
    name
}
