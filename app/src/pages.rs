//! Thin macOS adapter delegating all CranVR menu pages and request application
//! to the single canonical implementation in `cranvr_host_core::pages`.

use crate::{
    backend::{CaptureSource, Model, Settings},
    launch,
    pending,
    setup::{Progress, Setup, Step},
    steam::{self, Game},
    system::Permission,
    usb::Connection,
};
use cranvr_common::{
    audio::AudioOutput,
    menu::{Page, Request},
};
use cranvr_host_core::{
    pages as core_pages, AppModel, GameEntry, HeadsetInfo, HostPlatform, NativeStatus,
    PairedHeadset, PendingProgress, PendingRequest, PendingView, PermissionKind, SetupProgress,
    SetupState, SetupStep, UsbStatus,
};
use std::time::Instant;

#[cfg(test)]
pub use cranvr_host_core::pages::game_page;
pub use cranvr_host_core::pages::{
    CONNECTION, DESKTOP, FOUND_PROGRAMS, GAME_PAGE, HEADSET, LOG, MAC, PLAY, PROGRAMS, RECORDING,
    SOUND, STEAM, STREAM, WINE,
};

/// How long the log page carries the newest lines after the headset asked for them.
pub const LOG_TIME: std::time::Duration = std::time::Duration::from_secs(60);

/// What a request asks of the caller besides the new settings.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Play(Game),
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
    AskPermission(Permission),
    PermissionSettings(Permission),
    ToHeadset(Request),
    AddProgram(std::path::PathBuf),
    RunProgram(std::path::PathBuf),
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
}

/// What a request did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Outcome {
    pub changed: bool,
    pub restart: bool,
    pub effects: Vec<Effect>,
    pub pending: Option<pending::Request>,
    pub refused: Option<String>,
}

fn to_core_setup(setup: &Setup) -> SetupState {
    SetupState {
        steps: setup
            .steps
            .iter()
            .map(|(step, progress)| {
                let s = match step {
                    Step::Rosetta => SetupStep::Rosetta,
                    Step::GameSupport => SetupStep::GameSupport,
                    Step::Steam => SetupStep::Steam,
                };
                let p = match progress {
                    Progress::Waiting => SetupProgress::Waiting,
                    Progress::Working(text) => SetupProgress::Working(text.clone()),
                    Progress::Done => SetupProgress::Done,
                    Progress::Failed(msg) => SetupProgress::Failed(msg.clone()),
                };
                (s, p)
            })
            .collect(),
    }
}

fn to_core_pending(p: &pending::Pending, model: &Model, now: Instant) -> PendingView {
    let request = match &p.request {
        pending::Request::StartHost => PendingRequest::StartHost,
        pending::Request::OpenSteam => PendingRequest::OpenSteam,
        pending::Request::StopSteam => PendingRequest::StopSteam,
        pending::Request::Play(prog) => PendingRequest::Play(prog.clone()),
    };
    let progress = match p.progress(model, now) {
        pending::Progress::Running => PendingProgress::Running,
        pending::Progress::NoAnswer => PendingProgress::NoAnswer,
        pending::Progress::Done => PendingProgress::Done,
    };
    PendingView {
        request,
        progress,
        elapsed_secs: now.saturating_duration_since(p.since()).as_secs(),
    }
}

fn from_core_pending(req: PendingRequest) -> pending::Request {
    match req {
        PendingRequest::StartHost => pending::Request::StartHost,
        PendingRequest::OpenSteam => pending::Request::OpenSteam,
        PendingRequest::StopSteam => pending::Request::StopSteam,
        PendingRequest::Play(prog) => pending::Request::Play(prog),
    }
}

fn from_core_permission(kind: PermissionKind) -> Permission {
    match kind {
        PermissionKind::ScreenRecording => Permission::ScreenRecording,
        PermissionKind::SystemAudio => Permission::SystemAudio,
        PermissionKind::Accessibility => Permission::Accessibility,
    }
}

fn to_core_model(settings: &Settings, model: &Model, now: Instant) -> AppModel {
    let last_game_program = settings
        .game
        .starts_with('/')
        .then(|| steam::mac_to_windows(std::path::Path::new(&settings.game)));
    let last_game_engine = settings
        .game
        .starts_with('/')
        .then(|| launch::engine(std::path::Path::new(&settings.game)))
        .flatten();
    AppModel {
        platform: HostPlatform::Mac,
        running: model.running,
        headset: model.headset.as_ref().map(|h| HeadsetInfo {
            path: h.path,
            link_kbps: h.link_kbps,
            codec: h.codec,
        }),
        game: model.game.clone(),
        game_program: model.game_program.clone(),
        game_connected_elapsed_secs: model
            .game_connected_at
            .map(|at| now.saturating_duration_since(at).as_secs()),
        game_drew_frame: model.game_drew_frame,
        desktop: model.desktop.clone(),
        desktop_display_label: String::new(),
        desktop_windows: Vec::new(),
        desktop_layout_controls: false,
        audio: model.audio.clone(),
        native: model.native.as_ref().map(|n| NativeStatus {
            port: n.port,
            paired: n
                .paired
                .iter()
                .map(|p| PairedHeadset {
                    key: p.key.clone(),
                    name: p.name.clone(),
                })
                .collect(),
        }),
        default_native_port: crate::backend::native_port(),
        lan: model.lan.clone(),
        usb: UsbStatus {
            adb_found: model.usb.adb.is_some(),
            looked: model.usb.looked,
            blocked: model.usb.blocked.clone(),
            unauthorized: model.usb.unauthorized,
            download: model.usb.download.clone(),
            tools_hint: Some(format!(
                "The button downloads Google's Android platform-tools for macOS ({}) from dl.google.com into {}.",
                crate::usb::TOOLS_SIZE,
                crate::backend::config_dir().display()
            )),
        },
        log: model.log.clone(),
        log_watching: model.log_until.is_some(),
        settings_problem: model.settings_problem.clone(),
        settings_broken: model.settings_broken,
        permissions: model.permissions,
        input_devices: model.input_devices.clone(),
        steam: model.steam,
        steamvr_installed: model.steamvr_installed,
        rosetta: model.rosetta,
        steam_running: model.steam_running,
        steam_signed_in: model.steam_signed_in,
        games: model
            .games
            .iter()
            .map(|game| GameEntry {
                app_id: game.app_id.clone(),
                name: game.name.clone(),
                program: steam::program(game),
                playable: game.exe.is_some(),
                engine: game.engine,
            })
            .collect(),
        cloud: model.cloud.clone(),
        setup: model.setup.as_ref().map(to_core_setup),
        game_support: model.game_support.clone(),
        game_support_expected: steam::game_support_expected().to_string(),
        game_support_outdated: model.game_support_outdated,
        game_support_outdated_message: steam::GAME_SUPPORT_OUTDATED_MESSAGE.to_string(),
        wine_engine_label: steam::engine().display().to_string(),
        wine_prefix_label: steam::prefix().display().to_string(),
        network: model.network.clone(),
        pending: model
            .pending
            .as_ref()
            .map(|p| to_core_pending(p, model, now)),
        learned_sizes: model.learned_sizes.clone(),
        found_programs: model.found_programs.clone(),
        media_sync_blocked: model.media_sync_blocked,
        recording_controls: None,
        recommend: model.recommend.clone(),
        last_game_program,
        last_game_engine,
    }
}

/// Every page, in the order of the console's list. The first one is the console's main page.
pub fn pages(settings: &Settings, model: &Model) -> Vec<Page> {
    let core = to_core_model(settings, model, Instant::now());
    core_pages::pages(settings, &core)
}

/// Human-readable startup and shader-compilation progress while a game launches.
pub fn game_startup_status(model: &Model, now: Instant) -> Option<String> {
    let core = to_core_model(&Settings::default(), model, now);
    core_pages::game_startup_status(&core)
}

/// The launch options of `program` as a page.
pub fn options_page(settings: &Settings, model: &Model, program: &str) -> Page {
    let core = to_core_model(settings, model, Instant::now());
    core_pages::options_page(settings, &core, program)
}

/// Applies a press of either app to `settings` via `cranvr_host_core::pages::apply`.
pub fn apply(settings: &mut Settings, model: &Model, request: &Request) -> Outcome {
    let core = to_core_model(settings, model, Instant::now());
    let out = core_pages::apply(settings, &core, request);
    let mut effects = Vec::new();
    for eff in out.effects {
        match eff {
            core_pages::Effect::Play(entry) => {
                if let Some(game) = model
                    .games
                    .iter()
                    .find(|g| steam::program(g) == entry.program)
                {
                    effects.push(Effect::Play(game.clone()));
                }
            }
            core_pages::Effect::StopAll => effects.push(Effect::StopAll),
            core_pages::Effect::ForgetSizes => effects.push(Effect::ForgetSizes),
            core_pages::Effect::ForgetGameSize(p) => effects.push(Effect::ForgetGameSize(p)),
            core_pages::Effect::SyncGameSizes => effects.push(Effect::SyncGameSizes),
            core_pages::Effect::Setup => effects.push(Effect::Setup),
            core_pages::Effect::OpenSteam => effects.push(Effect::OpenSteam),
            core_pages::Effect::InstallSteamVr => effects.push(Effect::InstallSteamVr),
            core_pages::Effect::ResetBrokenSettings => effects.push(Effect::ResetBrokenSettings),
            core_pages::Effect::TellConnection(c) => effects.push(Effect::TellConnection(c)),
            core_pages::Effect::DownloadUsb => effects.push(Effect::DownloadUsb),
            core_pages::Effect::RestartHost => effects.push(Effect::RestartHost),
            core_pages::Effect::AskPermission(p) => {
                effects.push(Effect::AskPermission(from_core_permission(p)))
            }
            core_pages::Effect::PermissionSettings(p) => {
                effects.push(Effect::PermissionSettings(from_core_permission(p)))
            }
            core_pages::Effect::ToHeadset(r) => effects.push(Effect::ToHeadset(r)),
            core_pages::Effect::AddProgram(p) => effects.push(Effect::AddProgram(p)),
            core_pages::Effect::RunProgram(p) => effects.push(Effect::RunProgram(p)),
            core_pages::Effect::WatchLog => effects.push(Effect::WatchLog),
            core_pages::Effect::ToggleRecording => effects.push(Effect::ToggleRecording),
            core_pages::Effect::StartCropRecording { stream, bounds_uv } => {
                effects.push(Effect::StartCropRecording { stream, bounds_uv })
            }
            core_pages::Effect::TakeScreenshot => effects.push(Effect::TakeScreenshot),
            core_pages::Effect::SetCaptureConfig(src, sync) => {
                effects.push(Effect::SetCaptureConfig(src, sync))
            }
            core_pages::Effect::ForgetPairing(k) => effects.push(Effect::ForgetPairing(k)),
            core_pages::Effect::SetHeadsetCounters(on) => {
                effects.push(Effect::SetHeadsetCounters(on))
            }
            core_pages::Effect::TestRecommendedSettings => {
                effects.push(Effect::TestRecommendedSettings)
            }
            core_pages::Effect::TellGameScale(s) => effects.push(Effect::TellGameScale(s)),
            core_pages::Effect::TellAudioOutput(o) => effects.push(Effect::TellAudioOutput(o)),
            core_pages::Effect::RemoveAddedGame(program) => {
                if let Some(game) = model
                    .games
                    .iter()
                    .find(|g| steam::program(g).as_deref() == Some(program.as_str()))
                {
                    let exe = game.exe.clone().unwrap_or_default();
                    steam::remove_game(settings, &exe);
                }
            }
            core_pages::Effect::LiftWindow(_)
            | core_pages::Effect::DropWindow(_)
            | core_pages::Effect::FocusWindow(_)
            | core_pages::Effect::ToggleDesktopLayout
            | core_pages::Effect::SwitchWorkspace(_)
            | core_pages::Effect::SetFloorHeightCm(_)
            | core_pages::Effect::SetPredictPoses(_) => {}
        }
    }
    Outcome {
        changed: out.changed,
        restart: out.restart,
        effects,
        pending: out.pending.map(from_core_pending),
        refused: out.refused,
    }
}

#[cfg(test)]
#[path = "pages_tests.rs"]
mod tests;
