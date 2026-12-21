//! Shared Cranpose UI for `cranvr_common::menu` pages and the complete `CranvrApp` window.
//!
//! Both the macOS `cranvr-app` desktop window and bare-metal CranOS render the same composables
//! with zero OS-specific dependencies by supplying a [`CranvrUiHost`] adapter and
//! [`UiCapabilities`] flags.

mod app;
mod host;
mod theme;

pub use app::{
    CranvrApp, DesktopTab, GameRow, GeneralSettings, Header, HeadsetCard, LaunchOptions, LogTab,
    NativeConnect, PairingCard, PermissionCard, PlayTab, RecordButton, RecordingNotes,
    ScreenshotButton, SettingsTab, SteamGames, UpdateCard, UsbNote, WineCard, ControlsPage,
};
pub use host::{
    bitrate_text, ControlsChange, CranvrUiHost, SettingsPage, Tab, UiCapabilities, UiCaptureState,
    UiHeadset, UiHeadsetStats, UiHost, UiPairingRequest, UiState, UiUpdateInfo, UiUpdateState,
    UiUsbNote,
};
pub use theme::{
    colored, dim_style, flow, sized, tone_style, Action, Card, Choice, ColoredHeading, Heading,
    Hint, ItemView, Label, MenuCallbacks, MenuPageCard, PageItems, Primary, Styled, BUTTON,
    DANGER, INDICATION, PRIMARY, SELECTED,
};
