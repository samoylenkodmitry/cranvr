//! Complete shared `CranvrApp` Cranpose window rendered by macOS `cranvr-app` and CranOS.

use crate::host::{
    bitrate_text, same_block_reason, ControlsChange, SettingsPage, Tab, UiCapabilities,
    UiCaptureState, UiHeadset, UiHost, UiPairingRequest, UiState, UiUpdateInfo, UiUpdateState,
    UiUsbNote,
};
use crate::theme::{
    colored, dim_style, flow, sized, Action, Card, Choice, ColoredHeading, Heading, Hint, Label,
    MenuCallbacks, PageItems, Primary, Styled, DANGER, INDICATION,
};
use cranpose::prelude::*;
use cranpose::widgets::FlowRow;
use cranvr_common::{
    codec::StreamCodec,
    controls::{Action as ControlAction, Control, Controls, Hand, MenuHand, ModelsInGame},
    menu::{self, Item, Page},
};
use cranvr_host_core::{
    pages, recommend::StreamPath, AppModel, Connection, GameEntry, HostPlatform, PermissionKind,
    SetupState, SteamState,
};

const GITHUB_URL: &str = "https://github.com/samoylenkodmitry/cranvr";
const RELEASES_URL: &str = "https://github.com/samoylenkodmitry/cranvr/releases";

fn tab_for_page(page: &str) -> Option<Tab> {
    match page {
        pages::PLAY | pages::STEAM | pages::WINE | pages::PROGRAMS => Some(Tab::Play),
        pages::DESKTOP => Some(Tab::Desktop),
        pages::STREAM
        | pages::CONNECTION
        | pages::RECORDING
        | pages::SOUND
        | pages::HEADSET
        | pages::MAC
        | pages::HOST => Some(Tab::Settings),
        pages::LOG => Some(Tab::Log),
        _ => None,
    }
}

fn menu_callbacks(host: UiHost, tab: MutableState<Tab>) -> MenuCallbacks {
    MenuCallbacks::new(
        {
            let host = host.clone();
            move |request| host.request(request)
        },
        move |page| {
            if let Some(program) = page.strip_prefix(pages::GAME_PAGE) {
                host.toggle_game_options(program.to_string());
                tab.set(Tab::Play);
                return;
            }
            if let Some(target) = tab_for_page(&page) {
                tab.set(target);
            }
        },
    )
}

fn find_page(all_pages: &[Page], id: &str) -> Option<Page> {
    all_pages.iter().find(|page| page.id == id).cloned()
}

/// Complete cross-platform CranVR desktop window with hover/press indication.
#[composable]
pub fn CranvrApp(host: UiHost) {
    let inner = host.clone();
    CompositionLocalProvider([local_indication().provides(INDICATION)], move || {
        Window(inner.clone());
    });
}

#[composable]
fn Window(host: UiHost) {
    let init_tab = host.initial_tab();
    let init_settings_page = host.initial_settings_page();
    let tab = rememberMutableStateOf(move || init_tab);
    let settings_page = rememberMutableStateOf(move || init_settings_page);
    let scroll = rememberScrollState!(0.0);

    Column(
        Modifier::empty()
            .fill_max_size()
            .vertical_scroll(scroll, false)
            .padding(24.0),
        ColumnSpec::default().vertical_arrangement(LinearArrangement::SpacedBy(14.0)),
        move || {
            let state = host.state();
            let caps = host.capabilities();
            let all_pages = pages::pages(&state.settings, &state.model);
            let callbacks = menu_callbacks(host.clone(), tab);

            Header(
                host.clone(),
                caps,
                state.model.running,
                state.start_host_label.clone(),
            );
            if caps.auto_updater {
                if let Some(update) = state.update.clone() {
                    UpdateCard(host.clone(), caps, update);
                }
            }
            if caps.permissions {
                PermissionCard(host.clone(), state.model.permissions);
            }
            PairingCard(host.clone(), state.pairing.clone());
            HeadsetCard(
                host.clone(),
                caps,
                callbacks.clone(),
                state.headset.clone(),
                state.settings.connection,
                state.settings.recording_microphone,
                state.capture.clone(),
                state.model.clone(),
                state.usb_note.clone(),
            );
            if let Some(problem) = state.model.settings_problem.clone() {
                Text(problem, Modifier::empty(), colored(240, 170, 90));
                if state.model.settings_broken {
                    let h = host.clone();
                    Styled("Reset settings".into(), DANGER, move || {
                        h.request(menu::Request::run("settings.reset"));
                    });
                }
            }
            if let Some(message) = state.message.clone() {
                Text(message, Modifier::empty(), colored(240, 170, 90));
            }
            if let Some(notice) = state.notice_window.clone().filter(|n| !n.is_empty()) {
                Text(notice, Modifier::empty(), colored(240, 170, 90));
            }
            let current = tab.get();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                for (t, name) in [
                    (Tab::Play, "Play"),
                    (Tab::Desktop, "Desktop"),
                    (Tab::Settings, "Settings"),
                    (Tab::Log, "Log"),
                ] {
                    Choice(name.into(), current == t, move || tab.set(t));
                }
            });
            match current {
                Tab::Play => PlayTab(host.clone(), caps, callbacks, state, all_pages),
                Tab::Desktop => DesktopTab(
                    caps,
                    callbacks,
                    find_page(&all_pages, pages::DESKTOP)
                        .map(|p| p.items)
                        .unwrap_or_default(),
                    state.in_app_bundle,
                ),
                Tab::Settings => {
                    SettingsTab(host.clone(), caps, callbacks, state, all_pages, settings_page)
                }
                Tab::Log => LogTab(state.model.log.iter().rev().take(60).rev().cloned().collect()),
            }
        },
    );
}

#[composable]
pub fn Header(host: UiHost, caps: UiCapabilities, running: bool, start_label: String) {
    FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
        Text("cranvr", Modifier::empty(), sized(26.0, true));
        if running {
            Text(
                "Host running".to_string(),
                Modifier::empty().padding(8.0),
                colored(110, 200, 140),
            );
            if caps.host_lifecycle {
                let h = host.clone();
                Action("Stop".into(), move || h.stop_host());
            }
        } else {
            Text(
                "Host stopped".to_string(),
                Modifier::empty().padding(8.0),
                dim_style(),
            );
            if caps.host_lifecycle {
                let h = host.clone();
                Primary(start_label.clone(), move || h.start_host());
            }
        }
    });
}

/// Shows an available release banner with one-click install / reveal actions.
#[composable]
pub fn UpdateCard(host: UiHost, caps: UiCapabilities, status: UiUpdateInfo) {
    if !status.show_banner() {
        return;
    }
    Card(move || match status.state.clone() {
        UiUpdateState::Available {
            version,
            page_url,
            install_label,
        } => {
            ColoredHeading(format!("cranvr {version} is available"), 110, 200, 140);
            Hint(format!(
                "This host runs cranvr {}. Update the headset app too so both apps match.",
                status.current
            ));
            let h_install = host.clone();
            let h_notes = host.clone();
            let h_dismiss = host.clone();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                let hi = h_install.clone();
                Primary(install_label.clone(), move || hi.install_update());
                let hn = h_notes.clone();
                let url = page_url.clone();
                Action("Release notes".into(), move || hn.open_url(&url));
                let hd = h_dismiss.clone();
                Action("Dismiss".into(), move || hd.dismiss_update());
            });
        }
        UiUpdateState::Installing { version, detail } => {
            Heading(format!("Updating cranvr to {version}"));
            Hint(detail);
        }
        UiUpdateState::InstalledRestart { version } => {
            ColoredHeading(format!("cranvr {version} is installed"), 110, 200, 140);
            Label("Restart cranvr to run the new version.".into());
            let h_restart = host.clone();
            let h_dismiss = host.clone();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                let hr = h_restart.clone();
                Primary("Restart cranvr".into(), move || hr.relaunch_app());
                let hd = h_dismiss.clone();
                Action("Dismiss".into(), move || hd.dismiss_update());
            });
        }
        UiUpdateState::PackageOpened {
            version,
            path,
            detail,
        } => {
            ColoredHeading(format!("Opened cranvr-{version}.dmg"), 110, 200, 140);
            Label(detail);
            let h_reveal = host.clone();
            let h_dismiss = host.clone();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                if caps.reveal_file {
                    let hr = h_reveal.clone();
                    let p = path.clone();
                    Action("Show in Finder".into(), move || hr.reveal_file(&p));
                }
                let hd = h_dismiss.clone();
                Action("Dismiss".into(), move || hd.dismiss_update());
            });
        }
        UiUpdateState::InstallFailed {
            version,
            page_url,
            reason,
        } => {
            ColoredHeading(
                format!("Could not install cranvr {version}"),
                240,
                170,
                90,
            );
            Text(reason, Modifier::empty(), colored(240, 170, 90));
            let h_retry = host.clone();
            let h_open = host.clone();
            let h_dismiss = host.clone();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                let hr = h_retry.clone();
                Primary("Try again".into(), move || hr.install_update());
                let ho = h_open.clone();
                let url = page_url.clone();
                Action("Open release page".into(), move || ho.open_url(&url));
                let hd = h_dismiss.clone();
                Action("Dismiss".into(), move || hd.dismiss_update());
            });
        }
        UiUpdateState::Idle | UiUpdateState::Checking | UiUpdateState::UpToDate | UiUpdateState::CheckFailed(_) => {}
    });
}

/// Shows missing OS permissions with buttons to request them or open System Settings.
#[composable]
pub fn PermissionCard(host: UiHost, permissions: [bool; 3]) {
    if permissions.iter().all(|g| *g) {
        return;
    }
    Card(move || {
        ColoredHeading("cranvr needs your permission".to_string(), 240, 170, 90);
        for (permission, granted) in PermissionKind::ALL.into_iter().zip(permissions) {
            if granted {
                continue;
            }
            let reason = permission.reason().trim_end_matches('.');
            Label(format!("{}: {reason}.", permission.title()));
            let h_req = host.clone();
            let h_open = host.clone();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                let hr = h_req.clone();
                Primary(format!("Allow {}", permission.title()), move || {
                    hr.request_permission(permission);
                });
                let ho = h_open.clone();
                Action("Open System Settings".into(), move || {
                    ho.open_permission_settings(permission);
                });
            });
        }
        Hint("In System Settings, turn on the switch next to cranvr. This card goes away by itself.".into());
    });
}

/// Displays pending headset pairing confirmations with matching verification codes.
#[composable]
pub fn PairingCard(host: UiHost, waiting: Vec<UiPairingRequest>) {
    for request in waiting {
        let h = host.clone();
        Card(move || {
            ColoredHeading(format!("{} wants to connect.", request.name), 240, 170, 90);
            Text(
                format!("It shows the code {}.", request.code),
                Modifier::empty(),
                sized(28.0, true),
            );
            Hint(format!(
                "Press Allow only when the headset shows the same code. Its address is {}.",
                request.ip
            ));
            let key = request.key.clone();
            let h = h.clone();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                let (h_allow, h_deny) = (h.clone(), h.clone());
                let (allow_key, deny_key) = (key.clone(), key.clone());
                Primary("Allow".into(), move || h_allow.pairing(allow_key.clone(), true));
                Action("Deny".into(), move || h_deny.pairing(deny_key.clone(), false));
            });
        });
    }
}

#[allow(clippy::too_many_arguments)]
#[composable]
pub fn HeadsetCard(
    host: UiHost,
    caps: UiCapabilities,
    callbacks: MenuCallbacks,
    headset: Option<UiHeadset>,
    connection: Connection,
    recording_microphone: bool,
    capture: UiCaptureState,
    model: AppModel,
    usb_note: UiUsbNote,
) {
    let platform = model.platform;
    let this_host = platform.this_host();
    let host_cap = if platform.is_mac() {
        "This Mac"
    } else {
        platform.noun()
    };
    let audio = model.audio.clone();
    let network = model.network.clone();
    Card(move || {
        match headset.clone() {
            Some(h) => {
                let codec = match h.codec {
                    Some(StreamCodec::Eac) => ", Direct GPU EAC",
                    Some(StreamCodec::Hevc) => ", HEVC",
                    _ => "",
                };
                Text(
                    format!(
                        "Headset connected: {}x{} per eye at {:.0} Hz{codec}{}",
                        h.eye.0,
                        h.eye.1,
                        h.fps,
                        h.foveation
                            .map(|level| format!(", foveation {}", level.name()))
                            .unwrap_or_default()
                    ),
                    Modifier::empty(),
                    colored(110, 200, 140),
                );
                if let Some(path) = h.path {
                    let text = match path {
                        StreamPath::Usb => "Connected by USB cable",
                        StreamPath::WiFi => "Connected over Wi-Fi",
                    };
                    Text(text.to_string(), Modifier::empty(), colored(110, 200, 140));
                    if connection == Connection::Usb && path == StreamPath::WiFi {
                        Hint(format!(
                            "The USB cable is chosen, but this headset is not on it. Plug it into {this_host}."
                        ));
                    }
                }
                if let Some(st) = h.stats {
                    let latency = st
                        .latency_ms
                        .map(|ms| format!(", {ms:.0} ms from motion to display"))
                        .unwrap_or_default();
                    Hint(format!(
                        "{:.0} fps, render {:.1} ms, encode {:.1} ms, {}{latency}",
                        st.fps,
                        st.render_ms,
                        st.encode_ms,
                        bitrate_text(&st)
                    ));
                }
                let h_actions = host.clone();
                let cap_actions = capture.clone();
                FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                    if caps.open_headset_menu {
                        let hm = h_actions.clone();
                        Action("Open the menu in the headset".into(), move || {
                            hm.open_headset_menu();
                        });
                    }
                    RecordButton(h_actions.clone(), recording_microphone, cap_actions.clone());
                    ScreenshotButton(h_actions.clone(), cap_actions.clone());
                });
                RecordingNotes(host.clone(), caps, capture.clone());
                if let Some(page) = h.page {
                    PageItems(page.items, callbacks.clone());
                }
                if let Some(stats_page) = h.stats_page {
                    PageItems(stats_page.items, callbacks.clone());
                }
            }
            None => {
                Label("No headset connected".into());
                NativeConnect(
                    caps,
                    connection,
                    &model,
                    usb_note.clone(),
                    host_cap,
                    this_host,
                );
            }
        }
        if let Some((false, why)) = audio.clone() {
            Text(
                format!("No game sound in the headset: {why}"),
                Modifier::empty(),
                colored(230, 180, 90),
            );
        }
        for note in network.clone() {
            Text(note, Modifier::empty(), colored(230, 180, 90));
        }
    });
}

/// Starts or stops recording what the headset shows.
#[composable]
pub fn RecordButton(host: UiHost, recording_microphone: bool, capture: UiCaptureState) {
    let toggle = move || host.toggle_recording(recording_microphone);
    if capture.recording_running {
        Styled(
            format!(
                "Stop recording ({}:{:02})",
                capture.recording_seconds / 60,
                capture.recording_seconds % 60
            ),
            DANGER,
            toggle,
        );
    } else if capture.recording_saving {
        Hint("Saving the recording...".into());
    } else if capture.recording_blocked.is_none() {
        Action("Record what I see".into(), toggle);
    }
}

/// Triggers a screenshot capture.
#[composable]
pub fn ScreenshotButton(host: UiHost, capture: UiCaptureState) {
    if capture.screenshot_capturing {
        Hint("Taking screenshot...".into());
    } else if capture.screenshot_blocked.is_none() {
        Action("Screenshot".into(), move || host.take_screenshot());
    }
}

/// Displays block reasons, recorder status notes, and the most recently saved capture.
#[composable]
pub fn RecordingNotes(host: UiHost, caps: UiCapabilities, capture: UiCaptureState) {
    let idle = !capture.recording_running && !capture.recording_saving;
    let rec_blocked = capture.recording_blocked.clone().filter(|_| idle);
    if let Some(why) = &rec_blocked {
        Hint(why.clone());
    }
    if let Some(why) = capture
        .screenshot_blocked
        .filter(|why| !capture.screenshot_capturing && !same_block_reason(rec_blocked.as_deref(), why))
    {
        Hint(why);
    }
    if let Some(note) = capture.recording_note.filter(|note| !note.starts_with("Saved")) {
        Hint(note);
    }
    if let Some(note) = capture.screenshot_note.filter(|note| !note.starts_with("Saved")) {
        Hint(note);
    }
    if let Some(path) = capture.saved_path {
        let name = capture
            .saved_name
            .unwrap_or_else(|| path.rsplit(['/', '\\']).next().unwrap_or(&path).to_string());
        FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
            Text(
                format!("Saved: {name}"),
                Modifier::empty().padding(8.0),
                colored(110, 200, 140),
            );
            if caps.reveal_file {
                let h = host.clone();
                let p = path.clone();
                Action("Show in Finder".into(), move || h.reveal_file(&p));
            }
        });
    }
}

#[composable]
pub fn NativeConnect(
    caps: UiCapabilities,
    connection: Connection,
    model: &AppModel,
    usb_note: UiUsbNote,
    host_cap: &str,
    this_host: &str,
) {
    let port = model
        .native
        .as_ref()
        .map_or(model.default_native_port, |n| n.port);
    UsbNote(caps, connection, model, usb_note, this_host);
    Label(format!("Open cranvr on the headset. It finds {this_host}."));
    Hint(format!(
        "Put the headset on the same Wi-Fi as {this_host}, on 5 GHz. The first time, this window asks you to allow the headset."
    ));
    match &model.native {
        None => Hint("The host tells which headsets are paired while it runs.".into()),
        Some(n) if n.paired.is_empty() => Hint("No headset is paired yet.".into()),
        Some(n) => {
            let names: Vec<&str> = n.paired.iter().map(|h| h.name.as_str()).collect();
            Hint(format!("Paired headsets: {}", names.join(", ")));
        }
    }
    if model.lan.is_empty() {
        Hint(format!(
            "{host_cap} has no address on a local network. Connect it to Wi-Fi or Ethernet."
        ));
    } else {
        let addresses: Vec<String> = model.lan.iter().map(|ip| format!("{ip}:{port}")).collect();
        Hint(format!(
            "If the headset does not find {this_host}, enter its address in the headset: {}",
            addresses.join(" or ")
        ));
    }
}

#[composable]
pub fn UsbNote(
    caps: UiCapabilities,
    choice: Connection,
    model: &AppModel,
    status: UiUsbNote,
    this_host: &str,
) {
    if !choice.allows_usb() {
        return;
    }
    if let Some(blocked) = &status.blocked {
        Text(blocked.clone(), Modifier::empty(), colored(240, 170, 90));
        return;
    }
    if status.unauthorized {
        Text(
            "Put on the headset and allow USB debugging.".to_string(),
            Modifier::empty(),
            colored(240, 170, 90),
        );
    }
    if status.cable_connected {
        Text(
            "The headset is on the USB cable. It connects over the cable.".to_string(),
            Modifier::empty(),
            colored(110, 200, 140),
        );
    } else if choice == Connection::Usb && !status.unauthorized {
        let text = if caps.usb_tools && !model.usb.adb_found && model.usb.looked {
            "The USB cable needs a tool from Google. Press Add USB support in the Settings tab."
                .to_string()
        } else {
            format!("Plug the headset into {this_host} with a USB cable.")
        };
        Text(text, Modifier::empty(), colored(230, 180, 90));
    }
}

#[composable]
pub fn PlayTab(
    host: UiHost,
    caps: UiCapabilities,
    callbacks: MenuCallbacks,
    state: UiState,
    all_pages: Vec<Page>,
) {
    let steam_state = state.model.steam;
    let running = state.model.setup.as_ref().is_some_and(SetupState::running);
    let open_program = rememberMutableStateOf(|| false);
    let steam_page = find_page(&all_pages, pages::STEAM)
        .map(|page| page.items)
        .unwrap_or_default();
    let library = state.model.rosetta
        && steam_state == SteamState::Ready
        && !state.model.game_support_outdated
        && !running;
    let steam_games: Vec<GameEntry> = state
        .model
        .games
        .iter()
        .filter(|g| !g.app_id.is_empty())
        .cloned()
        .collect();
    let added_games: Vec<GameEntry> = state
        .model
        .games
        .iter()
        .filter(|g| g.app_id.is_empty())
        .cloned()
        .collect();
    let play_items = find_page(&all_pages, pages::PLAY)
        .map(|page| page.items)
        .unwrap_or_default();
    let found_items = find_page(&all_pages, pages::PROGRAMS)
        .map(|page| page.items)
        .unwrap_or_default();
    let wine_items = find_page(&all_pages, pages::WINE)
        .map(|page| page.items)
        .unwrap_or_default();

    let cb_steam = callbacks.clone();
    let startup_top = state.game_startup_status.clone();
    let signed_in = state.model.steam_signed_in;
    let play_items_steam = play_items.clone();
    let state_steam = state.clone();
    Card(move || {
        PageItems(steam_page.clone(), cb_steam.clone());
        if let Some(status) = startup_top.clone() {
            Text(status, Modifier::empty(), colored(230, 195, 110));
        }
        if library {
            SteamGames(
                cb_steam.clone(),
                signed_in,
                steam_games.clone(),
                play_items_steam.clone(),
                state_steam.clone(),
            );
        }
    });

    if running || steam_state == SteamState::NoWine {
        return;
    }

    let h_other = host.clone();
    let cb_other = callbacks.clone();
    let state_other = state.clone();
    Card(move || {
        Heading("Other Windows programs".into());
        Hint("Any Windows VR program that uses OpenXR with Direct3D 11.".into());
        for game in added_games.clone() {
            GameRow(
                cb_other.clone(),
                game,
                play_items.clone(),
                state_other.clone(),
            );
        }
        let h_btns = h_other.clone();
        let stop_label = state_other.stop_steam_label.clone();
        FlowRow(Modifier::empty(), flow(), move || {
            if caps.file_picker {
                let h_add = h_btns.clone();
                Primary("Add a game from a folder".into(), move || {
                    h_add.choose_program(true);
                });
                let h_pick = h_btns.clone();
                Action("Choose a program".into(), move || {
                    h_pick.choose_program(false);
                });
            }
            let h_stop = h_btns.clone();
            Action(stop_label.clone(), move || {
                h_stop.request(menu::Request::run("steam.stop"));
            });
        });
        if caps.file_picker {
            Hint("Add a game: choose the program of a game that Steam does not list, such as a copy of a game with mods. cranvr reads the game's folder and fills in what the game needs. Options shows each value with its reason. Choose a program starts a program once.".into());
        }
        PageItems(found_items.clone(), cb_other.clone());
        if let (Some(program), Some(name)) = (
            state_other.last_program_key.clone(),
            state_other.last_program_name.clone(),
        ) {
            let own = state_other.settings.launch.contains_key(&program);
            let shown = open_program.get();
            FlowRow(Modifier::empty(), flow(), move || {
                Choice(
                    format!("Options of {name}{}", if own { " (own)" } else { "" }),
                    shown,
                    move || open_program.set(!shown),
                );
            });
            if shown {
                LaunchOptions(cb_other.clone(), state_other.clone(), program);
            }
        }
        match (
            state_other.model.game.clone(),
            state_other.game_startup_status.clone(),
        ) {
            (Some(name), None) => {
                Text(
                    format!("A game is connected ({name})."),
                    Modifier::empty(),
                    colored(110, 200, 140),
                );
            }
            (_, Some(status)) => {
                Text(status, Modifier::empty(), colored(230, 195, 110));
            }
            (None, None) => {
                Text(
                    "No game connected.".to_string(),
                    Modifier::empty(),
                    dim_style(),
                );
            }
        }
    });

    if caps.wine_card {
        WineCard(callbacks, state, wine_items);
    }
}

#[composable]
pub fn SteamGames(
    callbacks: MenuCallbacks,
    signed_in: bool,
    games: Vec<GameEntry>,
    play_items: Vec<Item>,
    state: UiState,
) {
    if games.is_empty() {
        Hint(if signed_in {
            "No games installed yet. Install them in the Steam window; they show up here.".into()
        } else {
            "Your installed games show up here.".into()
        });
        return;
    }
    Heading("Games".into());
    Hint("Play starts Steam if needed, then the game. Put on the headset first. Options sets what the game starts with.".into());
    for game in games {
        GameRow(
            callbacks.clone(),
            game,
            play_items.clone(),
            state.clone(),
        );
    }
}

#[composable]
pub fn GameRow(
    callbacks: MenuCallbacks,
    game: GameEntry,
    play_items: Vec<Item>,
    state: UiState,
) {
    let Some(program) = game.program.clone() else {
        FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
            Text(
                game.name.clone(),
                Modifier::empty().padding(8.0),
                TextStyle::default(),
            );
            Hint("no program found in its folder".into());
        });
        return;
    };
    let shown = state.open_options.as_ref() == Some(&program);
    let row = play_items.into_iter().find(|item| {
        item.names("game.play", Some(&program))
            || matches!(item, Item::Buttons(row) if row.title == game.name)
    });
    if let Some(row) = row {
        crate::theme::ItemView(row, callbacks.clone());
    }
    if shown {
        LaunchOptions(callbacks, state, program);
    }
}

/// Expandable launch options panel for a single game.
#[composable]
pub fn LaunchOptions(callbacks: MenuCallbacks, state: UiState, program: String) {
    let options = state
        .settings
        .launch
        .get(&program)
        .cloned()
        .unwrap_or_default();
    let raw_fields_set = !(options.dll_overrides.is_empty()
        && options.env.is_empty()
        && options.args.is_empty()
        && options.steam_app_id.is_empty()
        && options.vulkan_args.is_empty()
        && options.direct3d_args.is_empty());
    let advanced = rememberMutableStateOf(move || raw_fields_set);
    let items: Vec<Item> = pages::options_page(&state.settings, &state.model, &program)
        .items
        .into_iter()
        .filter_map(|item| match item {
            Item::Buttons(mut row) => {
                row.buttons.retain(|button| {
                    !button.runs("game.play", Some(&program)) && !button.runs("steam.stop", None)
                });
                (!row.buttons.is_empty()).then_some(Item::Buttons(row))
            }
            other => Some(other),
        })
        .collect();
    let mut basic = Vec::new();
    let mut advanced_items = Vec::new();
    let mut after_field = false;
    for item in items {
        match &item {
            Item::Field(_) => {
                after_field = true;
                advanced_items.push(item);
            }
            Item::Text { text, .. } if after_field && !text.starts_with("The game starts with") => {
                advanced_items.push(item);
                after_field = false;
            }
            _ => {
                after_field = false;
                basic.push(item);
            }
        }
    }
    Column(
        Modifier::empty()
            .fill_max_width()
            .padding_symmetric(16.0, 0.0),
        ColumnSpec::default().vertical_arrangement(LinearArrangement::SpacedBy(6.0)),
        move || {
            PageItems(basic.clone(), callbacks.clone());
            let shown = advanced.get();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                Choice("Advanced".into(), shown, move || advanced.set(!shown));
            });
            if shown {
                PageItems(advanced_items.clone(), callbacks.clone());
            }
        },
    );
}

/// Wine runtime card and global Windows program options.
#[composable]
pub fn WineCard(callbacks: MenuCallbacks, state: UiState, wine_items: Vec<Item>) {
    let raw_fields_set =
        !(state.settings.wine.dll_overrides.is_empty() && state.settings.wine.env.is_empty());
    let advanced = rememberMutableStateOf(move || raw_fields_set);
    let (fields, basic): (Vec<Item>, Vec<Item>) = wine_items
        .into_iter()
        .partition(|item| matches!(item, Item::Field(_)));
    let advanced_hint = state.wine_advanced_hint.clone();
    Card(move || {
        PageItems(basic.clone(), callbacks.clone());
        Hint("The game support step installs this Wine with DXMT and cranvr's OpenXR runtime into this prefix. Another Wine or prefix lacks them, so cranvr uses these.".into());
        let shown = advanced.get();
        FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
            Choice("Advanced".into(), shown, move || advanced.set(!shown));
        });
        if shown {
            PageItems(fields.clone(), callbacks.clone());
            if let Some(hint) = advanced_hint.clone() {
                Hint(hint);
            }
        }
    });
}

#[composable]
pub fn DesktopTab(
    caps: UiCapabilities,
    callbacks: MenuCallbacks,
    items: Vec<Item>,
    in_app_bundle: bool,
) {
    Card(move || {
        PageItems(items.clone(), callbacks.clone());
        if caps.permissions && !in_app_bundle {
            Hint("Start cranvr from /Applications/cranvr.app: macOS then gives these permissions to cranvr. From a terminal they go to the terminal app.".into());
        }
    });
}

#[composable]
pub fn SettingsTab(
    host: UiHost,
    caps: UiCapabilities,
    callbacks: MenuCallbacks,
    state: UiState,
    all_pages: Vec<Page>,
    page: MutableState<SettingsPage>,
) {
    let current = page.get();
    FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
        for (choice, name) in [
            (SettingsPage::General, "General"),
            (SettingsPage::Controls, "Controls"),
        ] {
            Choice(name.into(), current == choice, move || page.set(choice));
        }
    });
    match current {
        SettingsPage::General => GeneralSettings(host, caps, callbacks, state, all_pages),
        SettingsPage::Controls => ControlsPage(host, state.settings.controls, state.model.platform),
    }
}

/// Controller button mappings, hand menu hand selection, and controller model visibility.
#[composable]
pub fn ControlsPage(host: UiHost, controls: Controls, platform: HostPlatform) {
    let h_main = host.clone();
    Card(move || {
        Heading("Controls".into());
        Hint("Each button of each controller does one thing in the headset's own panels. A game that runs still gets every button. The Meta button belongs to the headset's system and is not listed.".into());
        if !controls.has_menu_button() {
            Text(
                "No button opens the hand menu.",
                Modifier::empty(),
                colored(240, 170, 90),
            );
            let h_restore = h_main.clone();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                let hr = h_restore.clone();
                Primary("Put Open the menu on Left Menu and B".into(), move || {
                    hr.controls(ControlsChange::RestoreMenuButtons);
                });
            });
        }
        for hand in Hand::BOTH {
            Heading(hand.label().to_string());
            for control in Control::ALL.into_iter().filter(|c| c.exists(hand)) {
                let current = controls.action(hand, control);
                let h_row = h_main.clone();
                FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                    Text(
                        control.label(hand).to_string(),
                        Modifier::empty().width(230.0).padding(8.0),
                        TextStyle::default(),
                    );
                    for action in control.offers() {
                        let action = *action;
                        let h_btn = h_row.clone();
                        Choice(action.label().into(), current == action, move || {
                            h_btn.controls(ControlsChange::Set {
                                hand,
                                control,
                                action,
                            });
                        });
                    }
                });
            }
        }
        let h_reset = h_main.clone();
        FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
            let hr = h_reset.clone();
            Action("Use the standard controls".into(), move || {
                hr.controls(ControlsChange::Reset);
            });
        });
    });

    let menu_hand = controls.menu_hand;
    let h_hand = host.clone();
    Card(move || {
        Heading("Hand menu".into());
        Hint("The hand menu shows and hides every panel and opens the console. A button opens it, as the controls above say, or a press on the ball, or the button \"Open the menu in the headset\" at the top of this window while a headset is connected. With both controllers the ball and the menu ride on one hand, and the other hand points at them. Auto puts them on the hand that did not last press a panel. With one controller, or none, they stand in front of you, and that controller points at them. A controller that stops tracking for 2 seconds gives them up.".into());
        let h_hand = h_hand.clone();
        FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
            for choice in MenuHand::ALL {
                let hb = h_hand.clone();
                Choice(choice.label().into(), menu_hand == choice, move || {
                    hb.controls(ControlsChange::MenuHand(choice));
                });
            }
        });
    });

    let models = controls.models_in_game;
    let h_models = host;
    Card(move || {
        Heading("Controller models during a game".into());
        Hint("The headset draws a model of each controller. A game draws its own controllers, so a second model can stand at the same place. This choice decides when the headset draws its models while a game runs. The console in the headset has the same choice.".into());
        let h_models = h_models.clone();
        FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
            for choice in ModelsInGame::ALL {
                let hb = h_models.clone();
                Choice(choice.label().into(), models == choice, move || {
                    hb.controls(ControlsChange::ModelsInGame(choice));
                });
            }
        });
    });

    let mouse_owner = if platform.is_mac() {
        "Mac's"
    } else {
        platform.noun()
    };
    let host_mouse = if platform.is_mac() {
        "The Mac"
    } else {
        platform.noun()
    };
    Card(move || {
        Heading("What the actions do".into());
        for action in ControlAction::ALL {
            Hint(format!("{}: {}", action.label(), action.describe()));
        }
        Hint(format!(
            "A mouse action works on the {mouse_owner} desktop panel, where the controller points. The headset's own panels take the trigger as their click, whatever it is set to here. Open the menu, Show or hide panels, Open the console, Recenter and Keyboard work wherever the controller points. While the headset streams they need a hold of 0.8 seconds, so a short press still belongs to the game."
        ));
        Hint(format!(
            "{host_mouse} has one mouse. The controller that holds a button keeps it, and the controller that presses next takes it. A change reaches the headset within a second."
        ));
    });
}

/// Connection, Stream, Recording, Sound, Headset, Host/Mac, and optional About/Updater cards.
#[composable]
pub fn GeneralSettings(
    host: UiHost,
    caps: UiCapabilities,
    callbacks: MenuCallbacks,
    state: UiState,
    all_pages: Vec<Page>,
) {
    let host_page = if state.model.platform.is_mac() {
        pages::MAC
    } else {
        pages::HOST
    };
    for id in [
        pages::CONNECTION,
        pages::STREAM,
        pages::RECORDING,
        pages::SOUND,
        pages::HEADSET,
        host_page,
    ] {
        let items = find_page(&all_pages, id)
            .map(|page| page.items)
            .unwrap_or_default();
        let cb = callbacks.clone();
        Card(move || {
            PageItems(items.clone(), cb.clone());
        });
    }
    if !(caps.auto_updater || caps.external_links) {
        return;
    }
    let update = state.update;
    Card(move || {
        Heading("About cranvr".into());
        if caps.auto_updater {
            if let Some(ref update) = update {
                Label(format!("Version {} ({})", update.current, update.origin));
                match &update.state {
                    UiUpdateState::Idle => {}
                    UiUpdateState::Checking => Hint("Checking GitHub releases...".into()),
                    UiUpdateState::UpToDate => {
                        Text(
                            "cranvr is up to date.",
                            Modifier::empty(),
                            colored(110, 200, 140),
                        );
                    }
                    UiUpdateState::Available { version, .. } => {
                        Text(
                            format!("cranvr {version} is available."),
                            Modifier::empty(),
                            colored(110, 200, 140),
                        );
                    }
                    UiUpdateState::Installing { version, .. } => {
                        Hint(format!("Updating to {version}..."));
                    }
                    UiUpdateState::InstalledRestart { version } => {
                        Text(
                            format!("cranvr {version} is installed. Restart cranvr to use it."),
                            Modifier::empty(),
                            colored(110, 200, 140),
                        );
                    }
                    UiUpdateState::PackageOpened { version, .. } => {
                        Text(
                            format!("Opened cranvr-{version}.dmg."),
                            Modifier::empty(),
                            colored(110, 200, 140),
                        );
                    }
                    UiUpdateState::CheckFailed(reason) => {
                        Text(
                            format!("Update check failed: {reason}"),
                            Modifier::empty(),
                            colored(240, 170, 90),
                        );
                    }
                    UiUpdateState::InstallFailed { version, reason, .. } => {
                        Text(
                            format!("Install of {version} failed: {reason}"),
                            Modifier::empty(),
                            colored(240, 170, 90),
                        );
                    }
                }
            }
        }
        Hint("cranvr is free and open source. Releases, docs, issues and sponsorship live on GitHub.".into());
        let h_row = host.clone();
        let state_opt = update.as_ref().map(|u| u.state.clone());
        FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
            if caps.auto_updater {
                if let Some(ref st) = state_opt {
                    match st {
                        UiUpdateState::Available { install_label, .. } => {
                            let h = h_row.clone();
                            Primary(install_label.clone(), move || h.install_update());
                        }
                        UiUpdateState::InstallFailed { .. } => {
                            let h = h_row.clone();
                            Primary("Try again".into(), move || h.install_update());
                        }
                        UiUpdateState::InstalledRestart { .. } => {
                            let h = h_row.clone();
                            Primary("Restart cranvr".into(), move || h.relaunch_app());
                        }
                        _ => {}
                    }
                    if !matches!(
                        st,
                        UiUpdateState::Checking | UiUpdateState::Installing { .. }
                    ) {
                        let h = h_row.clone();
                        Action("Check for updates".into(), move || h.check_updates());
                    }
                }
            }
            if caps.external_links {
                let h_gh = h_row.clone();
                Action("Open GitHub".into(), move || h_gh.open_url(GITHUB_URL));
                let h_rel = h_row.clone();
                Action("Releases".into(), move || h_rel.open_url(RELEASES_URL));
            }
        });
    });
}

#[composable]
pub fn LogTab(lines: Vec<String>) {
    Card(move || {
        if lines.is_empty() {
            Hint("Nothing yet.".into());
        }
        for line in lines.clone() {
            Text(line, Modifier::empty(), dim_style());
        }
    });
}
