//! macOS adapter implementing [`cranvr_menu_ui::CranvrUiHost`] over the shared [`cranvr_menu_ui::CranvrApp`].

use crate::{
    backend::{self, Model, Settings},
    pages,
    pending::{self, Pending, Request},
    run::{self, PERMISSIONS},
    steam, system,
    update,
    usb::{self, Connection},
};
use cranpose::prelude::*;
use cranvr_common::menu;
use cranvr_host_core::PermissionKind;
use cranvr_menu_ui::{
    ControlsChange, CranvrUiHost, SettingsPage, Tab, UiCapabilities, UiCaptureState, UiHeadset,
    UiHeadsetStats, UiHost, UiPairingRequest, UiState, UiUpdateInfo, UiUpdateState, UiUsbNote,
};
use std::{
    thread,
    time::{Duration, Instant},
};

#[cfg(test)]
use cranvr_menu_ui::{INDICATION, PRIMARY, Styled};

// A start by hand begins a fresh check of the network: old notices go away.
fn start_host(settings: MutableState<Settings>, model: MutableState<Model>) {
    model.update(|m| {
        m.network.clear();
        m.audio = None;
        m.game_launch_override = None;
    });
    let result = backend::start_host(&settings.with(Clone::clone));
    model.update(|m| {
        m.running = result.is_ok();
        m.message = result.err();
    });
}

fn connection_of(settings: MutableState<Settings>) -> Connection {
    settings.with(|s| s.connection)
}

/// Reads what changes outside the window: host output every 150 ms, the rest every 2 s.
fn refresh(settings: MutableState<Settings>, model: MutableState<Model>, slow: bool) {
    let mut now = settings.with(Clone::clone);
    let mut next = model.with(Clone::clone);
    run::tick(&mut now, &mut next, slow);
    let visible = crate::vr_window::window_visible();
    backend::set_headset_counters(visible);
    if !visible {
        next.headset_stats = None;
    }
    let waiting = |m: &Model| {
        m.native
            .iter()
            .flat_map(|n| n.pending.iter().map(|r| r.key.clone()))
            .collect::<Vec<_>>()
    };
    let known = model.with(|m| waiting(m));
    if waiting(&next).iter().any(|key| !known.contains(key)) {
        crate::vr_window::bring_to_front();
    }
    let switch = now.vr_main_display;
    let in_vr = |m: &Model| {
        if switch {
            m.vr_main
        } else {
            m.headset.is_some() && m.stats.is_some()
        }
    };
    let (was_in_vr, had_display) = model.with(|m| (in_vr(m), m.vr_display));
    if let Some(display) = next.vr_display {
        match (was_in_vr, in_vr(&next)) {
            (false, true) if now.window_in_vr => crate::vr_window::move_into_vr(display),
            (true, false) => crate::vr_window::move_out_of_vr(display),
            (false, false) if had_display != Some(display) => {
                crate::vr_window::move_out_of_vr(display)
            }
            _ => (),
        }
    }
    if settings.with(|s| *s != now) {
        settings.set(now);
    }
    if model.with(|m| *m != next) {
        model.set(next);
    }
}

fn choose_program_dialog(title: &'static str, start: std::path::PathBuf, add: bool) {
    thread::spawn(move || {
        let picked = rfd::FileDialog::new()
            .set_title(title)
            .add_filter("Windows program", &["exe"])
            .set_directory(&start)
            .pick_file();
        if let Some(path) = picked {
            backend::choose(if add {
                backend::Chosen::Add(path)
            } else {
                backend::Chosen::Run(path)
            });
        }
    });
}

fn press(settings: MutableState<Settings>, model: MutableState<Model>, request: menu::Request) {
    let mut now = settings.with(Clone::clone);
    let mut next = model.with(Clone::clone);
    run::act(&mut now, &mut next, &request);
    if settings.with(|s| *s != now) {
        settings.set(now);
    }
    if model.with(|m| *m != next) {
        model.set(next);
    }
}

fn note(model: MutableState<Model>, request: Request) {
    model.update(|m| m.pending = Some(Pending::new(request, m, Instant::now())));
}

fn start_tab() -> Tab {
    match std::env::var("CRANVR_TAB").as_deref() {
        Ok("desktop") => Tab::Desktop,
        Ok("settings" | "controls") => Tab::Settings,
        Ok("log") => Tab::Log,
        _ => Tab::Play,
    }
}

fn start_settings_page() -> SettingsPage {
    if std::env::var("CRANVR_TAB").is_ok_and(|tab| tab == "controls") {
        SettingsPage::Controls
    } else {
        SettingsPage::General
    }
}

fn mac_permission(kind: PermissionKind) -> crate::system::Permission {
    match kind {
        PermissionKind::ScreenRecording => crate::system::Permission::ScreenRecording,
        PermissionKind::SystemAudio => crate::system::Permission::SystemAudio,
        PermissionKind::Accessibility => crate::system::Permission::Accessibility,
    }
}

fn update_action_label(install: &update::InstallKind, release: &update::Release) -> String {
    match install {
        update::InstallKind::Homebrew { .. } => "Update with Homebrew".into(),
        update::InstallKind::DiskImage if release.dmg_url.is_some() => {
            format!("Download {}", release.version)
        }
        update::InstallKind::DiskImage => "Open release page".into(),
    }
}

fn to_ui_update(status: &update::Status) -> UiUpdateInfo {
    let origin = if !status.bundled {
        "development build"
    } else {
        match status.install {
            update::InstallKind::Homebrew { .. } => "Homebrew",
            update::InstallKind::DiskImage => "Applications",
        }
    };
    let state = match &status.state {
        update::State::Idle => UiUpdateState::Idle,
        update::State::Checking => UiUpdateState::Checking,
        update::State::UpToDate => UiUpdateState::UpToDate,
        update::State::Available(release) => UiUpdateState::Available {
            version: release.version.to_string(),
            page_url: release.page_url.clone(),
            install_label: update_action_label(&status.install, release),
        },
        update::State::Installing(release) => UiUpdateState::Installing {
            version: release.version.to_string(),
            detail: match status.install {
                update::InstallKind::Homebrew { .. } => {
                    "Running brew upgrade --cask samoylenkodmitry/cranvr/cranvr...".into()
                }
                update::InstallKind::DiskImage => {
                    format!("Downloading cranvr-{}.dmg...", release.version)
                }
            },
        },
        update::State::HomebrewInstalled(release) => UiUpdateState::InstalledRestart {
            version: release.version.to_string(),
        },
        update::State::DiskImageOpened { release, path } => UiUpdateState::PackageOpened {
            version: release.version.to_string(),
            path: path.to_string_lossy().into_owned(),
            detail: "Drag cranvr to Applications in Finder, then reopen cranvr.".into(),
        },
        update::State::CheckFailed(reason) => UiUpdateState::CheckFailed(reason.clone()),
        update::State::InstallFailed { release, reason } => UiUpdateState::InstallFailed {
            version: release.version.to_string(),
            page_url: release.page_url.clone(),
            reason: reason.clone(),
        },
    };
    UiUpdateInfo {
        current: status.current.to_string(),
        origin: origin.to_string(),
        state,
        dismissed: status.dismissed,
    }
}

fn build_ui_state(settings: &Settings, model: &Model) -> UiState {
    let now = Instant::now();
    let core_model = pages::to_core_model(settings, model, now);
    let last_program = settings.game.starts_with('/').then(|| {
        let key = steam::mac_to_windows(std::path::Path::new(&settings.game));
        let name = std::path::Path::new(&settings.game)
            .file_name()
            .map_or_else(|| settings.game.clone(), |n| n.to_string_lossy().into_owned());
        (key, name)
    });
    let saved_path = model
        .saved
        .as_ref()
        .map(|(path, _)| path.to_string_lossy().into_owned());
    let saved_name = model
        .saved
        .as_ref()
        .and_then(|(path, _)| path.file_name().map(|n| n.to_string_lossy().into_owned()));

    UiState {
        settings: settings.clone(),
        model: core_model,
        message: model.message.clone(),
        notice_window: model
            .notice
            .as_ref()
            .map(|(notice, _)| notice.window.clone())
            .filter(|w| !w.is_empty()),
        start_host_label: pending::label(model.pending.as_ref(), model, &Request::StartHost, "Start"),
        stop_steam_label: pending::label(
            model.pending.as_ref(),
            model,
            &Request::StopSteam,
            "Stop Steam and games",
        ),
        game_startup_status: pages::game_startup_status(model, now),
        open_options: model.open_options.clone(),
        pairing: model
            .native
            .as_ref()
            .map(|n| {
                n.pending
                    .iter()
                    .map(|r| UiPairingRequest {
                        key: r.key.clone(),
                        name: r.name.clone(),
                        ip: r.ip.clone(),
                        code: r.code.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        headset: model.headset.as_ref().map(|h| UiHeadset {
            eye: h.eye,
            fps: h.fps,
            codec: h.codec,
            foveation: h.foveation,
            path: h.path,
            stats: model.stats.as_ref().map(|st| UiHeadsetStats {
                fps: st.fps,
                render_ms: st.render_ms,
                encode_ms: st.encode_ms,
                mbps: st.mbps,
                mbps_set: st.mbps_set,
                sent_mbps: st.sent_mbps,
                latency_ms: st.latency_ms,
            }),
            page: model.headset_page.clone(),
            stats_page: model.headset_stats.clone(),
        }),
        capture: UiCaptureState {
            recording_running: model.recording.running(),
            recording_seconds: model.recording_seconds,
            recording_saving: model.recording.saving,
            recording_blocked: model.recording.blocked.clone(),
            recording_note: model.recording.note.clone(),
            screenshot_capturing: model.screenshot.capturing,
            screenshot_blocked: model.screenshot.blocked.clone(),
            screenshot_note: model.screenshot.note.clone(),
            saved_path,
            saved_name,
        },
        usb_note: UiUsbNote {
            blocked: model.usb.blocked.clone(),
            unauthorized: model.usb.unauthorized,
            cable_connected: model.usb.headsets.iter().any(|h| h.reversed),
        },
        update: Some(to_ui_update(&model.update)),
        in_app_bundle: system::in_app_bundle(),
        wine_advanced_hint: Some(format!(
            "cranvr also always sets WINEPREFIX, WINEARCH=win64, WINEDEBUG=-all, DXMT_BASALT_IOSURFACE=1 and BASALT_CONTROL, which its runtime needs, and DXMT_MAX_SAMPLE_COUNT from the anti-aliasing setting. Steam starts with {}.",
            steam::STEAM_FLAGS.join(" ")
        )),
        last_program_key: last_program.as_ref().map(|(k, _)| k.clone()),
        last_program_name: last_program.map(|(_, n)| n),
    }
}

struct MacUiHost {
    settings: MutableState<Settings>,
    model: MutableState<Model>,
}

impl CranvrUiHost for MacUiHost {
    fn capabilities(&self) -> UiCapabilities {
        UiCapabilities::macos()
    }

    fn state(&self) -> UiState {
        let settings = self.settings.with(Clone::clone);
        let model = self.model.with(Clone::clone);
        build_ui_state(&settings, &model)
    }

    fn initial_tab(&self) -> Tab {
        start_tab()
    }

    fn initial_settings_page(&self) -> SettingsPage {
        start_settings_page()
    }

    fn on_start_host(&self) {
        note(self.model, Request::StartHost);
        start_host(self.settings, self.model);
    }

    fn on_stop_host(&self) {
        backend::stop_host();
        self.model.update(|m| m.running = false);
    }

    fn on_request(&self, request: menu::Request) {
        press(self.settings, self.model, request);
    }

    fn on_toggle_game_options(&self, program: String) {
        self.model.update(move |m| {
            m.open_options = if m.open_options.as_ref() == Some(&program) {
                None
            } else {
                Some(program)
            };
        });
    }

    fn on_pairing(&self, key: String, allow: bool) {
        backend::answer_pairing(&key, allow);
    }

    fn on_open_headset_menu(&self) {
        backend::open_headset_menu();
    }

    fn on_toggle_recording(&self, recording_microphone: bool) {
        crate::recorder::toggle(recording_microphone);
    }

    fn on_take_screenshot(&self) {
        crate::recorder::take_screenshot();
    }

    fn on_reveal_file(&self, path: &str) {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    }

    fn on_choose_program(&self, add: bool) {
        if add {
            let steam_games = steam::steam_dir().join("steamapps/common");
            let start = if steam_games.exists() {
                steam_games
            } else {
                steam::prefix().join("drive_c")
            };
            choose_program_dialog("Choose the program of the game", start, true);
        } else {
            choose_program_dialog(
                "Choose a Windows program",
                steam::prefix().join("drive_c"),
                false,
            );
        }
    }

    fn on_request_permission(&self, permission: PermissionKind) {
        mac_permission(permission).request();
    }

    fn on_open_permission_settings(&self, permission: PermissionKind) {
        mac_permission(permission).open_settings();
    }

    fn on_controls(&self, change: ControlsChange) {
        self.settings.update(|s| match change {
            ControlsChange::Set {
                hand,
                control,
                action,
            } => {
                s.controls.set(hand, control, action);
            }
            ControlsChange::MenuHand(choice) => s.controls.menu_hand = choice,
            ControlsChange::ModelsInGame(choice) => s.controls.models_in_game = choice,
            ControlsChange::Reset => s.controls = cranvr_common::controls::Controls::default(),
            ControlsChange::RestoreMenuButtons => s.controls.restore_menu_buttons(),
        });
        self.settings.with(backend::save_settings);
    }

    fn on_check_updates(&self) {
        update::check_now();
    }

    fn on_install_update(&self) {
        update::start_install();
    }

    fn on_relaunch_app(&self) {
        update::relaunch_app();
    }

    fn on_dismiss_update(&self) {
        update::dismiss();
    }

    fn on_open_url(&self, url: &str) {
        update::open_url(url);
    }
}

/// The macOS window, rendered through the shared [`cranvr_menu_ui::CranvrApp`].
#[composable]
pub fn CranvrApp() {
    let settings = rememberMutableStateOf(backend::load_settings);
    let model = rememberMutableStateOf(Model::default);
    let host = cranpose_core::remember(|| {
        UiHost::new(MacUiHost { settings, model })
    })
    .with(Clone::clone);

    LaunchedEffect((), async move |_| {
        usb::set_choice(connection_of(settings));
        usb::start(backend::native_port());
        update::start_auto_check();
        refresh(settings, model, true);
        if system::in_app_bundle() {
            for (permission, granted) in PERMISSIONS.into_iter().zip(model.with(|m| m.permissions))
            {
                if !granted {
                    permission.prompt();
                }
            }
        }
        if settings.with(|s| s.autostart) && !backend::host_running() {
            start_host(settings, model);
        }
        let mut last_slow = Instant::now();
        loop {
            delay(Duration::from_millis(150)).await;
            let slow = last_slow.elapsed() >= Duration::from_secs(2);
            if slow {
                last_slow = Instant::now();
            }
            refresh(settings, model, slow);
        }
    });

    cranvr_menu_ui::CranvrApp(host);
}

#[cfg(test)]
#[composable]
fn PageItems(
    items: Vec<cranvr_common::menu::Item>,
    settings: MutableState<Settings>,
    model: MutableState<Model>,
    _tab: MutableState<Tab>,
) {
    let callbacks = cranvr_menu_ui::MenuCallbacks::new(
        move |request| press(settings, model, request),
        |_| {},
    );
    cranvr_menu_ui::PageItems(items, callbacks);
}

#[cfg(test)]
#[composable]
fn GeneralSettings(
    settings: MutableState<Settings>,
    model: MutableState<Model>,
    _tab: MutableState<Tab>,
) {
    let host = cranpose_core::remember(|| UiHost::new(MacUiHost { settings, model }))
        .with(Clone::clone);
    let state = host.state();
    let all_pages = cranvr_host_core::pages::pages(&state.settings, &state.model);
    let callbacks = cranvr_menu_ui::MenuCallbacks::new(
        {
            let h = host.clone();
            move |request| h.request(request)
        },
        |_| {},
    );
    cranvr_menu_ui::GeneralSettings(host, UiCapabilities::macos(), callbacks, state, all_pages);
}

#[cfg(test)]
#[composable]
fn HeadsetCard(
    settings: MutableState<Settings>,
    model: MutableState<Model>,
    _tab: MutableState<Tab>,
) {
    let host = cranpose_core::remember(|| UiHost::new(MacUiHost { settings, model }))
        .with(Clone::clone);
    let state = host.state();
    let callbacks = cranvr_menu_ui::MenuCallbacks::new(
        {
            let h = host.clone();
            move |request| h.request(request)
        },
        |_| {},
    );
    cranvr_menu_ui::HeadsetCard(
        host,
        UiCapabilities::macos(),
        callbacks,
        state.headset,
        state.settings.connection,
        state.settings.recording_microphone,
        state.capture,
        state.model,
        state.usb_note,
    );
}

#[cfg(test)]
#[composable]
fn RecordButton(settings: MutableState<Settings>, model: MutableState<Model>) {
    let host = cranpose_core::remember(|| UiHost::new(MacUiHost { settings, model }))
        .with(Clone::clone);
    let state = host.state();
    cranvr_menu_ui::RecordButton(host, state.settings.recording_microphone, state.capture);
}

#[cfg(test)]
#[composable]
fn RecordingNotes(model: MutableState<Model>) {
    let settings = rememberMutableStateOf(Settings::default);
    let host = cranpose_core::remember(|| UiHost::new(MacUiHost { settings, model }))
        .with(Clone::clone);
    let state = host.state();
    cranvr_menu_ui::RecordingNotes(host, UiCapabilities::macos(), state.capture);
}

#[cfg(test)]
#[composable]
fn UpdateCard(model: MutableState<Model>) {
    let settings = rememberMutableStateOf(Settings::default);
    let host = cranpose_core::remember(|| UiHost::new(MacUiHost { settings, model }))
        .with(Clone::clone);
    let state = host.state();
    if let Some(update) = state.update {
        cranvr_menu_ui::UpdateCard(host, UiCapabilities::macos(), update);
    }
}

#[cfg(test)]
mod bitrate_tests {
    use cranvr_menu_ui::{bitrate_text, UiHeadsetStats};

    #[test]
    fn the_hint_names_what_the_eye_stream_sends_and_the_target_for_the_link() {
        let stats = |mbps, mbps_set| UiHeadsetStats {
            mbps,
            mbps_set,
            sent_mbps: 27.6,
            ..Default::default()
        };
        assert_eq!(bitrate_text(&stats(40, 100)), "28 Mbps sent of 40 now, 100 set");
        assert_eq!(bitrate_text(&stats(50, 50)), "28 Mbps sent of 50");
        assert_eq!(bitrate_text(&stats(0, 0)), "28 Mbps sent");
    }
}

#[cfg(test)]
#[path = "hover_tests.rs"]
mod hover_tests;

#[cfg(test)]
#[path = "pages_render_tests.rs"]
mod pages_render_tests;

#[cfg(test)]
#[path = "record_button_tests.rs"]
mod record_button_tests;

#[cfg(test)]
#[path = "tests/update_ui.rs"]
mod update_ui_tests;
