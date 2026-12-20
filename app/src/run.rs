//! The app's work between the window and the host: one refresh of the state, a press of either app
//! with its effects, and a run with no window for a test beside the user's app.
//!
//! The window's refresh (`ui::refresh`) and the run with no window both call [`tick`]. The window's
//! buttons and the headset's requests both call [`act`], which applies the request through
//! `pages::apply` and does what the outcome asks: it saves the settings, restarts the host, starts a
//! game or stops one. Nothing here holds Cranpose state.

use crate::{
    backend::{self, GameLaunchOverride, Model, Settings},
    black_eye,
    launch,
    pages::{self, Effect},
    pending::Pending,
    steam::{self, SteamState},
    system::{self, Permission},
    usb,
};
use cranvr_common::menu::Request;
use std::{
    thread,
    time::{Duration, Instant},
};

pub const PERMISSIONS: [Permission; 3] = [Permission::ScreenRecording, Permission::SystemAudio, Permission::Accessibility];

/// Applies a press of the window or of the headset, as `pages::apply` reads it, and does its effects.
pub fn act(settings: &mut Settings, model: &mut Model, request: &Request) {
    if model.games.is_empty() {
        model.games = steam::games();
    }
    let outcome = pages::apply(settings, model, request);
    if let Some(why) = outcome.refused {
        model.note_message(why);
        return;
    }
    if outcome.changed {
        backend::save_settings(settings);
        if outcome.restart && backend::host_running() {
            model.game_launch_override = None;
            if let Err(e) = backend::start_host(settings) {
                model.message = Some(e);
            }
        }
    }
    if let Some(request) = outcome.pending {
        model.pending = Some(Pending::new(request, model, Instant::now()));
    }
    for effect in outcome.effects {
        match effect {
            Effect::Play(game) => {
                backend::sync_manual_game_sizes(settings);
                let program = steam::program(&game);
                ensure_host_for_program(settings, model, program.as_deref());
                // Steam may need seconds to start: keep the window responsive
                thread::spawn(move || match steam::play(&game) {
                    Ok(steam::PlayStart::Started) => {}
                    Ok(steam::PlayStart::Cancelled) => {
                        if let Some(program) = program {
                            backend::clear_pending_play(program);
                        }
                    }
                    Err(e) => backend::notify(e),
                });
            }
            Effect::StopAll => {
                if model.game_launch_override.is_some_and(|ov| !ov.seen_game) {
                    restore_global_host_overrides(settings, model, backend::RestoreOverride {
                        restore_fps: model.game_launch_override.is_some_and(|ov| ov.fps.is_some()),
                        restore_game_scale: model.game_launch_override.is_some_and(|ov| ov.game_scale.is_some()),
                    });
                }
                thread::spawn(steam::stop_all);
            }
            Effect::ForgetSizes => {
                backend::forget_game_sizes();
                model.learned_sizes = backend::learned_game_sizes();
            }
            Effect::ForgetGameSize(program) => {
                backend::forget_game_size(&program);
                model.learned_sizes = backend::learned_game_sizes();
            }
            Effect::SyncGameSizes => {
                backend::sync_manual_game_sizes(settings);
                model.learned_sizes = backend::learned_game_sizes();
            }
            Effect::Setup => crate::setup::start(),
            Effect::TellConnection(connection) => backend::tell_host_connection(connection),
            Effect::DownloadUsb => usb::download_tools(),
            Effect::RestartHost => {
                model.network.clear();
                model.audio = None;
                model.game_launch_override = None;
                match backend::start_host(settings) {
                    Ok(()) => model.running = true,
                    Err(e) => model.message = Some(e),
                }
            }
            Effect::AskPermission(permission) => permission.request(),
            Effect::ToHeadset(request) => backend::send_headset_request(&request),
            Effect::AddProgram(path) => {
                let result = steam::add_game(settings, &path, &steam::steam_games());
                match result {
                    Ok(()) => {
                        backend::save_settings(settings);
                        model.games = steam::games();
                        model.found_programs = steam::found_programs(&model.games, crate::pages::FOUND_PROGRAMS);
                    }
                    Err(e) => model.note_message(e),
                }
            }
            Effect::RunProgram(path) => backend::choose(backend::Chosen::Run(path)),
            Effect::WatchLog => model.log_until = Some(Instant::now() + crate::pages::LOG_TIME),
            Effect::ToggleRecording => crate::recorder::toggle(settings.recording_microphone),
            Effect::StartCropRecording { stream, bounds_uv } => {
                crate::recorder::start_crop(stream, bounds_uv, settings.recording_microphone);
            }
            Effect::TakeScreenshot => crate::recorder::take_screenshot(),
            Effect::SetCaptureConfig(source, sync) => {
                crate::recorder::configure(source, sync);
                let _ = backend::tell_host_client_capture(&serde_json::json!({"SetAutoSync": sync}));
            }
            Effect::ForgetPairing(key) => backend::forget_pairing(&key),
            Effect::SetHeadsetCounters(on) => {
                backend::set_headset_counters(on);
                if !on {
                    model.headset_stats = None;
                }
            }
            Effect::TestRecommendedSettings => {
                let link = crate::recommend::link_snapshot(model);
                crate::recommend::start(link);
                model.recommend = crate::recommend::view();
            }
            Effect::TellGameScale(scale) => {
                backend::tell_host_game_scale(scale);
            }
            Effect::TellAudioOutput(output) => {
                backend::tell_host_audio_output(output);
            }
            Effect::PermissionSettings(permission) => permission.open_settings(),
            Effect::OpenSteam => {
                // Steam may need seconds to start: keep the window responsive
                thread::spawn(|| {
                    if let Err(e) = steam::start() {
                        backend::notify(e);
                    }
                });
            }
            Effect::InstallSteamVr => {
                thread::spawn(|| {
                    if let Err(e) = steam::install_steamvr() {
                        backend::notify(e);
                    }
                });
            }
            Effect::ResetBrokenSettings => match backend::reset_broken_settings() {
                Ok(fresh) => {
                    *settings = fresh;
                    model.settings_problem = None;
                    model.settings_broken = false;
                    if backend::host_running() {
                        model.game_launch_override = None;
                        if let Err(e) = backend::start_host(settings) {
                            model.message = Some(e);
                        }
                    }
                }
                Err(e) => model.note_message(e),
            },
        }
    }
}

/// One refresh: the host's output, the headset's requests, the game runs' verdicts and the programs
/// that the user chose. A slow refresh, every 2 s, also reads the state of the Mac: Steam, the
/// permissions, the devices. Each refresh writes the pages for the headset (`vr-menu.json`) when
/// they changed.
pub fn tick(settings: &mut Settings, model: &mut Model, slow: bool) {
    backend::pump(model);
    if let Some(line) = backend::watch_host(settings, model) {
        eprintln!("{line}");
        model.log(line);
        model.running = backend::host_running();
    }
    model.settings_problem = backend::settings_problem();
    model.settings_broken = backend::settings_broken();
    crate::recorder::start_thread();
    crate::recorder::configure(settings.capture_source, settings.sync_headset_captures);
    model.recording = crate::recorder::view();
    model.recording_seconds = model.recording.since.map_or(0, |since| since.elapsed().as_secs());
    model.screenshot = crate::recorder::screenshot_view();
    model.update = crate::update::view();
    model.recommend = crate::recommend::view();
    if model.network.iter().any(|note| note.contains("Update cranvr on the Mac.")) {
        crate::update::check_if_idle();
    }
    usb::set_choice(settings.connection);
    model.usb = usb::status();
    for request in std::mem::take(&mut model.vr_requests) {
        match Request::from_json(&request) {
            Some(request) => act(settings, model, &request),
            None => model.note_message(format!("The headset asked for {request}, which this app does not know")),
        }
    }
    let reports = std::mem::take(&mut model.black_eyes);
    black_eye_reports(settings, model, reports);
    vr_system_verdicts(settings, model, crate::game_run::take_verdicts());
    let restore = backend::advance_game_launch_override(model, settings, Instant::now());
    if restore.restore_fps || restore.restore_game_scale {
        restore_global_host_overrides(settings, model, restore);
    }
    clear_finished_pending(model, Instant::now());
    for chosen in backend::take_chosen() {
        chosen_program(settings, model, chosen);
    }
    // A finished setup changed what the Play tab shows: read the state now, not in 2 s
    let setup_ended = model.setup_was_running && !model.setup.as_ref().is_some_and(crate::setup::Setup::running);
    model.setup_was_running = model.setup.as_ref().is_some_and(crate::setup::Setup::running);
    if slow || setup_ended {
        model.lan = system::lan_addresses();
        model.permissions = PERMISSIONS.map(Permission::granted);
        model.input_devices = crate::microphone::input_devices();
        model.steam = steam::state();
        model.steamvr_installed = steam::steamvr().is_some();
        model.rosetta = steam::rosetta_ready();
        model.game_support = steam::game_support_installed();
        model.game_support_outdated = steam::game_support_outdated();
        model.steam_running = model.steam == SteamState::Ready && steam::running();
        model.steam_signed_in = steam::signed_in();
        model.games = steam::games();
        let app_ids: Vec<String> = model.games.iter().filter_map(|game| steam::app_id(steam::program(game).and_then(|program| settings.launch.get(&program)), Some(&game.app_id))).collect();
        model.cloud = crate::steam_cloud::notes(&steam::steam_dir(), app_ids.iter().map(String::as_str));
        model.learned_sizes = backend::learned_game_sizes();
        model.found_programs = steam::found_programs(&model.games, crate::pages::FOUND_PROGRAMS);
    }
    if model.log_until.is_some_and(|until| until <= Instant::now()) {
        model.log_until = None;
    }
    if model.notice.as_ref().is_some_and(|(_, until)| *until <= Instant::now()) {
        model.notice = None;
    }
    backend::write_vr_menu(settings, model);
}

/// Answers the host's reports of a black picture (see black_eye.rs): an eye option of the program
/// turns on, and the game starts again with it. A report with the options tried already only shows a
/// notice.
fn black_eye_reports(settings: &mut Settings, model: &mut Model, reports: Vec<serde_json::Value>) {
    for report in reports {
        let program = report["program"].as_str();
        let opencomposite = program.is_some_and(|program| crate::game_run::through_opencomposite(&steam::prefix(), program));
        let images = black_eye::EyeImages::of(report["name"].as_str(), opencomposite);
        let black_eye::Response { notice, restart } = black_eye::respond(&mut settings.launch, &model.games, program, report["eye"].as_str().unwrap_or("right"), images);
        model.notice = Some((notice, Instant::now() + black_eye::NOTICE_TIME));
        if let Some(program) = restart {
            if let Some(ov) = model.game_launch_override.as_mut() {
                ov.seen_game = false;
                ov.since = Instant::now();
            }
            // The new start reads the saved options
            backend::save_settings(settings);
            thread::spawn(move || {
                if let Err(e) = steam::restart(&program) {
                    backend::notify(e);
                }
            });
        }
    }
}

/// Answers the verdicts of game runs that drew nothing through OpenComposite (see vr_system.rs): a game that
/// follows the setting gets SteamVR and starts again with it.
fn vr_system_verdicts(settings: &mut Settings, model: &mut Model, verdicts: Vec<crate::game_run::Verdict>) {
    if verdicts.is_empty() {
        return;
    }
    let steamvr = steam::steamvr().is_some();
    for verdict in verdicts {
        let games = if model.games.is_empty() { steam::games() } else { model.games.clone() };
        let crate::vr_system::Response { notice, restart } = crate::vr_system::respond(&mut settings.launch, &games, &verdict.program, verdict.why, steamvr);
        model.log(notice.window.clone());
        model.notice = Some((notice, Instant::now() + black_eye::NOTICE_TIME));
        if let Some(program) = restart {
            if let Some(ov) = model.game_launch_override.as_mut() {
                ov.seen_game = false;
                ov.since = Instant::now();
            }
            backend::save_settings(settings);
            thread::spawn(move || {
                if let Err(e) = steam::restart(&program) {
                    backend::notify(e);
                }
            });
        }
    }
}

/// Uses a program that the user chose: adds it to the list of games, or starts it once.
fn chosen_program(settings: &mut Settings, model: &mut Model, chosen: backend::Chosen) {
    match chosen {
        backend::Chosen::Add(path) => {
            let result = steam::add_game(settings, &path, &steam::steam_games());
            if result.is_ok() {
                backend::save_settings(settings);
                // The list shows the game now, with its options open: they hold what cranvr filled in
                model.games = steam::games();
                model.open_options = Some(steam::mac_to_windows(&path));
            }
            model.message = result.err();
        }
        backend::Chosen::Run(path) => {
            let program = steam::mac_to_windows(&path);
            ensure_host_for_program(settings, model, Some(&program));
            let result = steam::run_program(&path);
            if result == Ok(steam::PlayStart::Started) {
                model.pending = Some(Pending::new(crate::pending::Request::Play(program), model, Instant::now()));
            }
            settings.game = path.display().to_string();
            backend::save_settings(settings);
            model.message = result.err();
        }
    }
}

/// Ensures the host runs at the game's pinned refresh rate and render size (when above Stream's
/// default) without restarting when only render size changes.
fn ensure_host_for_program(settings: &Settings, model: &mut Model, program: Option<&str>) {
    let override_fps = program
        .and_then(|p| launch::program_refresh_rate(&settings.launch, p))
        .filter(|&hz| hz != settings.fps);
    let override_scale = program
        .and_then(|p| launch::program_render_scale(&settings.launch, p))
        .map(|pct| f32::from(pct) / 100.0)
        .filter(|&scale| scale > settings.game_scale + 0.005);
    let target_fps = override_fps.unwrap_or(settings.fps);
    let effective_scale = override_scale.unwrap_or(settings.game_scale);
    model.game_launch_override = (override_fps.is_some() || override_scale.is_some()).then(|| GameLaunchOverride {
        fps: override_fps,
        game_scale: override_scale,
        seen_game: false,
        since: Instant::now(),
    });
    let target_panel = effective_scale > 1.005;
    if !backend::host_running()
        || backend::active_host_fps() != Some(target_fps)
        || backend::active_host_panel_scale() != target_panel
    {
        match backend::start_host_with_overrides(settings, override_fps, override_scale) {
            Ok(()) => model.running = true,
            Err(e) => {
                model.game_launch_override = None;
                model.message = Some(e);
            }
        }
    } else if override_scale.is_some() {
        backend::sync_manual_game_sizes_for(settings, effective_scale);
        backend::tell_host_game_scale(effective_scale);
    }
}

/// Clears `model.pending` once it reaches `Progress::Done` so a quick game exit or Steam stop
/// within `ANSWER_TIME` cannot resurrect the completed request back into "Starting...".
fn clear_finished_pending(model: &mut Model, now: Instant) {
    if model.pending.as_ref().is_some_and(|p| p.progress(model, now) == crate::pending::Progress::Done) {
        model.pending = None;
    }
}

/// Restores global `settings.fps` and `settings.game_scale` after a game with per-game overrides ends.
fn restore_global_host_overrides(settings: &Settings, model: &mut Model, restore: backend::RestoreOverride) {
    model.game_launch_override = None;
    let needs_restart = (restore.restore_fps && backend::active_host_fps() != Some(settings.fps))
        || (restore.restore_game_scale && backend::active_host_panel_scale() != (settings.game_scale > 1.005));
    if needs_restart && backend::host_running() {
        match backend::start_host(settings) {
            Ok(()) => model.running = true,
            Err(e) => model.message = Some(e),
        }
    } else if restore.restore_game_scale {
        backend::sync_manual_game_sizes(settings);
        if backend::host_running() {
            backend::tell_host_game_scale(settings.game_scale);
        }
    }
}

/// Runs the app with no window, for a test beside the user's app: `CRANVR_HOME` names its folder,
/// `CRANVR_NATIVE_PORT` its port. It starts the host, answers the headset's requests as the window
/// does and saves the settings in its own `app.json`. Each line of its input is a request as the
/// window's press makes it (`{"action": "run", "id": "headset.recenter"}`), so a test presses the
/// window's buttons too. It watches no USB cable, asks macOS for no permission and moves no window,
/// so the user's app keeps all of that. It ends with SIGTERM, or when a start of the host failed.
/// A host that ends by itself starts again (see `backend::watch_host`).
pub fn headless() {
    let mut settings = backend::load_settings();
    let mut model = Model::default();
    let (presses, pressed) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            match serde_json::from_str(&line).ok().as_ref().and_then(Request::from_json) {
                Some(request) => drop(presses.send(request)),
                None => eprintln!("cranvr: no request: {line}"),
            }
        }
    });
    if let Err(e) = backend::start_host(&settings) {
        eprintln!("cranvr: the host does not start: {e}");
        std::process::exit(1);
    }
    eprintln!("cranvr: running with no window in {} on port {}", backend::config_dir().display(), backend::native_port());
    let mut last_slow = Instant::now() - Duration::from_secs(2);
    loop {
        thread::sleep(Duration::from_millis(150));
        let slow = last_slow.elapsed() >= Duration::from_secs(2);
        if slow {
            last_slow = Instant::now();
        }
        tick(&mut settings, &mut model, slow);
        for request in pressed.try_iter() {
            eprintln!("cranvr: the window's press {}", request.to_json());
            act(&mut settings, &mut model, &request);
        }
        if !backend::host_wanted() {
            eprintln!("cranvr: the host ended");
            return;
        }
    }
}

#[cfg(test)]
#[path = "tests/run.rs"]
mod tests;
