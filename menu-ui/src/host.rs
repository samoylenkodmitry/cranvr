//! Platform adapter trait, capability flags, and view snapshot types for [`crate::CranvrApp`].

use cranvr_common::{
    codec::StreamCodec,
    controls::{Action as ControlAction, Control, Hand, MenuHand, ModelsInGame},
    foveation::FoveationLevel,
    menu::{self, Page},
};
use cranvr_host_core::{recommend::StreamPath, AppModel, AppSettings, PermissionKind};
use std::rc::Rc;

/// Top-level tab of the shared [`crate::CranvrApp`] window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Play,
    Desktop,
    Settings,
    Log,
}

/// Sub-page of the Settings tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsPage {
    #[default]
    General,
    Controls,
}

/// Platform feature flags controlling which host-specific cards and buttons render.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiCapabilities {
    /// Shows the Start / Stop host button in the header.
    pub host_lifecycle: bool,
    /// Shows "Add a game from a folder" and "Choose a program" file-picker buttons.
    pub file_picker: bool,
    /// Shows "Show in Finder" reveal buttons on saved captures and downloaded disk images.
    pub reveal_file: bool,
    /// Shows OS permission cards and app-bundle permission hints.
    pub permissions: bool,
    /// Shows the release update banner and update controls in the About card.
    pub auto_updater: bool,
    /// Shows external GitHub and Releases buttons in the About card.
    pub external_links: bool,
    /// Shows the Wine / DXMT runtime card on the Play tab.
    pub wine_card: bool,
    /// Shows the Google platform-tools prompt for USB debugging.
    pub usb_tools: bool,
    /// Shows the "Open the menu in the headset" button on the Headset card.
    pub open_headset_menu: bool,
}

impl UiCapabilities {
    /// Capabilities enabled by the macOS desktop app (`cranvr-app`).
    pub const fn macos() -> Self {
        Self {
            host_lifecycle: true,
            file_picker: true,
            reveal_file: true,
            permissions: true,
            auto_updater: true,
            external_links: true,
            wine_card: true,
            usb_tools: true,
            open_headset_menu: true,
        }
    }

    /// Capabilities enabled by bare-metal CranOS.
    pub const fn cranos() -> Self {
        Self {
            host_lifecycle: false,
            file_picker: false,
            reveal_file: false,
            permissions: false,
            auto_updater: false,
            external_links: false,
            wine_card: false,
            usb_tools: false,
            open_headset_menu: true,
        }
    }
}

/// One controller-binding mutation triggered by [`crate::ControlsPage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlsChange {
    Set {
        hand: Hand,
        control: Control,
        action: ControlAction,
    },
    MenuHand(MenuHand),
    ModelsInGame(ModelsInGame),
    Reset,
    RestoreMenuButtons,
}

/// A pending headset pairing request awaiting user confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiPairingRequest {
    pub key: String,
    pub name: String,
    pub ip: String,
    pub code: String,
}

/// Live eye-stream performance numbers shown in [`crate::HeadsetCard`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UiHeadsetStats {
    pub fps: f64,
    pub render_ms: f64,
    pub encode_ms: f64,
    pub mbps: u64,
    pub mbps_set: u64,
    pub sent_mbps: f64,
    pub latency_ms: Option<f64>,
}

/// Connected headset snapshot shown in [`crate::HeadsetCard`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UiHeadset {
    pub eye: (u32, u32),
    pub fps: f64,
    pub codec: Option<StreamCodec>,
    pub foveation: Option<FoveationLevel>,
    pub path: Option<StreamPath>,
    pub stats: Option<UiHeadsetStats>,
    pub page: Option<Page>,
    pub stats_page: Option<Page>,
}

/// Recording and screenshot state rendered on [`crate::HeadsetCard`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiCaptureState {
    pub recording_running: bool,
    pub recording_seconds: u64,
    pub recording_saving: bool,
    pub recording_blocked: Option<String>,
    pub recording_note: Option<String>,
    pub screenshot_capturing: bool,
    pub screenshot_blocked: Option<String>,
    pub screenshot_note: Option<String>,
    pub saved_path: Option<String>,
    pub saved_name: Option<String>,
}

/// Current state of the platform software updater shown in [`crate::UpdateCard`] and About.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UiUpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available {
        version: String,
        page_url: String,
        install_label: String,
    },
    Installing {
        version: String,
        detail: String,
    },
    InstalledRestart {
        version: String,
    },
    PackageOpened {
        version: String,
        path: String,
        detail: String,
    },
    CheckFailed(String),
    InstallFailed {
        version: String,
        page_url: String,
        reason: String,
    },
}

/// Snapshot of software update status and installation origin.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiUpdateInfo {
    pub current: String,
    pub origin: String,
    pub state: UiUpdateState,
    pub dismissed: bool,
}

impl UiUpdateInfo {
    /// Whether the top update banner is visible.
    pub fn show_banner(&self) -> bool {
        !self.dismissed
            && matches!(
                self.state,
                UiUpdateState::Available { .. }
                    | UiUpdateState::Installing { .. }
                    | UiUpdateState::InstalledRestart { .. }
                    | UiUpdateState::PackageOpened { .. }
                    | UiUpdateState::InstallFailed { .. }
            )
    }
}

/// USB link status displayed when no headset is streaming.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiUsbNote {
    pub blocked: Option<String>,
    pub unauthorized: bool,
    pub cable_connected: bool,
}

/// Complete platform-independent view state rendered by [`crate::CranvrApp`].
#[derive(Clone, Debug, PartialEq)]
pub struct UiState {
    pub settings: AppSettings,
    pub model: AppModel,
    pub message: Option<String>,
    pub notice_window: Option<String>,
    pub start_host_label: String,
    pub stop_steam_label: String,
    pub game_startup_status: Option<String>,
    pub open_options: Option<String>,
    pub pairing: Vec<UiPairingRequest>,
    pub headset: Option<UiHeadset>,
    pub capture: UiCaptureState,
    pub usb_note: UiUsbNote,
    pub update: Option<UiUpdateInfo>,
    pub in_app_bundle: bool,
    pub wine_advanced_hint: Option<String>,
    pub last_program_key: Option<String>,
    pub last_program_name: Option<String>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            settings: AppSettings::default(),
            model: AppModel::default(),
            message: None,
            notice_window: None,
            start_host_label: String::from("Start"),
            stop_steam_label: String::from("Stop Steam and games"),
            game_startup_status: None,
            open_options: None,
            pairing: Vec::new(),
            headset: None,
            capture: UiCaptureState::default(),
            usb_note: UiUsbNote::default(),
            update: None,
            in_app_bundle: true,
            wine_advanced_hint: None,
            last_program_key: None,
            last_program_name: None,
        }
    }
}

/// Platform adapter supplying reactive state and side effects to [`crate::CranvrApp`].
pub trait CranvrUiHost: 'static {
    /// Returns the active capability flags for this platform.
    fn capabilities(&self) -> UiCapabilities;

    /// Returns the current [`UiState`] snapshot (read any reactive `MutableState` inside).
    fn state(&self) -> UiState;

    /// Returns the tab shown when the window first opens.
    fn initial_tab(&self) -> Tab {
        Tab::Play
    }

    /// Returns the Settings sub-page shown when the Settings tab first opens.
    fn initial_settings_page(&self) -> SettingsPage {
        SettingsPage::General
    }

    /// Starts the host daemon.
    fn on_start_host(&self) {}

    /// Stops the host daemon.
    fn on_stop_host(&self) {}

    /// Handles a canonical `cranvr_common::menu::Request`.
    fn on_request(&self, request: menu::Request);

    /// Toggles the inline Launch Options panel for `program`.
    fn on_toggle_game_options(&self, _program: String) {}

    /// Answers a pending headset pairing request.
    fn on_pairing(&self, _key: String, _allow: bool) {}

    /// Opens the in-headset hand menu.
    fn on_open_headset_menu(&self) {}

    /// Starts or stops recording with `recording_microphone`.
    fn on_toggle_recording(&self, _recording_microphone: bool) {}

    /// Takes a screenshot.
    fn on_take_screenshot(&self) {}

    /// Reveals `path` in the OS file manager.
    fn on_reveal_file(&self, _path: &str) {}

    /// Opens the OS program picker (`add = true` adds a game; `false` runs once).
    fn on_choose_program(&self, _add: bool) {}

    /// Prompts the user to grant an OS permission.
    fn on_request_permission(&self, _permission: PermissionKind) {}

    /// Opens OS privacy settings for `permission`.
    fn on_open_permission_settings(&self, _permission: PermissionKind) {}

    /// Applies one controller binding mutation and persists settings.
    fn on_controls(&self, _change: ControlsChange) {}

    /// Starts a manual update check.
    fn on_check_updates(&self) {}

    /// Starts installing the available update.
    fn on_install_update(&self) {}

    /// Relaunches the application after an update.
    fn on_relaunch_app(&self) {}

    /// Dismisses the top update banner.
    fn on_dismiss_update(&self) {}

    /// Opens an external HTTP(S) URL in the OS browser.
    fn on_open_url(&self, _url: &str) {}
}

/// Cloneable, pointer-comparable handle wrapping a [`CranvrUiHost`] for Cranpose composables.
#[derive(Clone)]
pub struct UiHost(Rc<dyn CranvrUiHost>);

impl UiHost {
    /// Wraps `host` in a handle compatible with `#[composable]` parameters.
    pub fn new(host: impl CranvrUiHost) -> Self {
        Self(Rc::new(host))
    }

    pub fn capabilities(&self) -> UiCapabilities {
        self.0.capabilities()
    }

    pub fn state(&self) -> UiState {
        self.0.state()
    }

    pub fn initial_tab(&self) -> Tab {
        self.0.initial_tab()
    }

    pub fn initial_settings_page(&self) -> SettingsPage {
        self.0.initial_settings_page()
    }

    pub fn start_host(&self) {
        self.0.on_start_host();
    }

    pub fn stop_host(&self) {
        self.0.on_stop_host();
    }

    pub fn request(&self, request: menu::Request) {
        self.0.on_request(request);
    }

    pub fn toggle_game_options(&self, program: String) {
        self.0.on_toggle_game_options(program);
    }

    pub fn pairing(&self, key: String, allow: bool) {
        self.0.on_pairing(key, allow);
    }

    pub fn open_headset_menu(&self) {
        self.0.on_open_headset_menu();
    }

    pub fn toggle_recording(&self, recording_microphone: bool) {
        self.0.on_toggle_recording(recording_microphone);
    }

    pub fn take_screenshot(&self) {
        self.0.on_take_screenshot();
    }

    pub fn reveal_file(&self, path: &str) {
        self.0.on_reveal_file(path);
    }

    pub fn choose_program(&self, add: bool) {
        self.0.on_choose_program(add);
    }

    pub fn request_permission(&self, permission: PermissionKind) {
        self.0.on_request_permission(permission);
    }

    pub fn open_permission_settings(&self, permission: PermissionKind) {
        self.0.on_open_permission_settings(permission);
    }

    pub fn controls(&self, change: ControlsChange) {
        self.0.on_controls(change);
    }

    pub fn check_updates(&self) {
        self.0.on_check_updates();
    }

    pub fn install_update(&self) {
        self.0.on_install_update();
    }

    pub fn relaunch_app(&self) {
        self.0.on_relaunch_app();
    }

    pub fn dismiss_update(&self) {
        self.0.on_dismiss_update();
    }

    pub fn open_url(&self, url: &str) {
        self.0.on_open_url(url);
    }
}

impl PartialEq for UiHost {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// Formats sent bitrate against the active link target and the user-configured ceiling.
pub fn bitrate_text(stats: &UiHeadsetStats) -> String {
    if stats.mbps == 0 && stats.mbps_set == 0 {
        format!("{:.0} Mbps sent", stats.sent_mbps)
    } else if stats.mbps_set > stats.mbps {
        format!(
            "{:.0} Mbps sent of {} now, {} set",
            stats.sent_mbps, stats.mbps, stats.mbps_set
        )
    } else {
        format!("{:.0} Mbps sent of {}", stats.sent_mbps, stats.mbps)
    }
}

pub(crate) fn same_block_reason(recording: Option<&str>, screenshot: &str) -> bool {
    let Some(recording) = recording else {
        return false;
    };
    recording == screenshot
        || (recording.contains("USB cable with USB debugging")
            && screenshot.contains("USB cable with USB debugging"))
}
