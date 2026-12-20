use super::*;
use crate::{
    backend::{vr_menu, Model, Settings},
    launch::{GameOptions, Graphics, OpenVr},
    microphone::MicrophoneSource,
    setup::Setup,
    steam::SteamState,
    usb::Download,
};
use cranvr_common::{
    controls::{Action, Control, Controls, Hand, ModelsInGame},
    foveation::FoveationLevel,
    menu::{Buttons, Item, Page, Request, Style, Tone, OFF, ON},
};
use serde_json::Value;
use std::path::PathBuf;

fn lab() -> Game {
    Game { app_id: "450390".into(), name: "The Lab".into(), exe: Some(PathBuf::from("/Users/x/The Lab/TheLab.exe")), ..Default::default() }
}

fn added() -> Game {
    Game { name: "Plain".into(), exe: Some(PathBuf::from("/Users/x/Plain/plain.exe")), ..Default::default() }
}

fn model_with(games: Vec<Game>) -> Model {
    Model { games, ..Default::default() }
}

fn page<'a>(pages: &'a [Page], id: &str) -> &'a Page {
    pages.iter().find(|page| page.id == id).unwrap_or_else(|| panic!("no page {id}"))
}

#[test]
fn the_console_lists_the_play_page_first_then_steam_and_the_stream_and_a_page_for_each_game() {
    let settings = Settings::default();
    let model = model_with(vec![lab(), added()]);
    let pages = pages(&settings, &model);
    let ids: Vec<&str> = pages.iter().map(|page| page.id.as_str()).collect();
    let lab_program = steam::program(&lab()).unwrap();
    assert_eq!(ids[..3], [PLAY, STEAM, STREAM]);
    assert!(ids.contains(&game_page(&lab_program).as_str()));
    // A game's page is reached from its row, so the menus do not list it
    assert!(pages.iter().filter(|page| page.id.starts_with(GAME_PAGE)).all(|page| !page.listed));
    // The row of a game has Play and Options, and its detail is the game's VR system
    let row = page(&pages, PLAY).find("game.play", Some(&lab_program)).unwrap();
    let Item::Buttons(row) = row else { panic!("a row of buttons") };
    assert_eq!(row.title, "The Lab");
    assert_eq!(row.detail, "OpenComposite");
    assert_eq!(row.buttons.iter().map(|b| b.label.as_str()).collect::<Vec<_>>(), ["Play", "Options"]);
}

#[test]
fn every_stream_setting_shows_its_value_and_a_request_changes_it_in_the_settings() {
    let mut settings = Settings::default();
    let games = [lab()];
    let model = model_with(games.to_vec());
    let stream = page(&pages(&settings, &model), STREAM).clone();
    for (id, value) in [("fps", "120"), ("mbps", "100"), ("ten_bit", "off"), ("stream_codec", "auto"), ("foveation_level", "high"), ("game_scale", "70"), ("auto_game_scale", "on"), ("game_msaa_limit", "2"), ("hand_controllers", "on"), ("autostart", "on")] {
        assert_eq!(stream.find(id, None).and_then(Item::value), Some(value), "{id}");
    }
    // A change that the host reads at its start restarts it
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("ten_bit", "on"));
    assert_eq!((out.changed, out.restart, settings.ten_bit), (true, true, true));
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("stream_codec", "eac"));
    assert_eq!((out.changed, out.restart, settings.stream_codec), (true, true, cranvr_common::codec::StreamCodec::Eac));
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("foveation_level", "medium"));
    assert_eq!((out.changed, out.restart), (true, true));
    assert_eq!(settings.foveation_level, FoveationLevel::Medium);
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("game_scale", "85"));
    assert!(!out.restart && (settings.game_scale - 0.85).abs() < 1e-6);
    assert_eq!(out.effects, vec![Effect::TellGameScale(settings.game_scale), Effect::SyncGameSizes]);
    // Crossing into 125% panel resolution restarts the host to renegotiate stream eye size
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("game_scale", "125"));
    assert!(out.changed && out.restart && (settings.game_scale - 1.25).abs() < 1e-6);
    assert_eq!(out.effects, vec![Effect::SyncGameSizes]);
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("game_scale", "85"));
    assert!(out.changed && out.restart && (settings.game_scale - 0.85).abs() < 1e-6);
    assert_eq!(out.effects, vec![Effect::SyncGameSizes]);
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("auto_game_scale", "off"));
    assert_eq!((out.changed, out.restart, settings.auto_game_scale), (true, true, false));
    // The anti-aliasing limit counts at a game's start, so the stream goes on
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("game_msaa_limit", "0"));
    assert_eq!((out.changed, out.restart, settings.game_msaa_limit), (true, false, 0));
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("hand_controllers", "off"));
    assert!(out.restart && !settings.hand_controllers);
    // The same value again changes nothing and restarts nothing
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("hand_controllers", "off"));
    assert_eq!((out.changed, out.restart), (false, false));
    // A value that the setting does not offer, and a setting that does not exist, change nothing
    let before = settings.clone();
    for request in [Request::set("fps", "100"), Request::set("audio_output", "maybe"), Request::set("volume", "200"), Request::run("format.disk")] {
        let out = apply(&mut settings, &model_with(games.to_vec()), &request);
        assert!(out.refused.is_some() && !out.changed, "{request:?}");
    }
    assert_eq!(settings, before);
}

#[test]
fn a_game_s_page_shows_and_sets_its_vr_system_and_its_eyes_and_cranvrs_reason() {
    let games = [lab(), added()];
    let program = steam::program(&lab()).unwrap();
    let mut settings = Settings::default();
    settings.launch.insert(program.clone(), GameOptions { openvr: Some(OpenVr::SteamVr), openvr_reason: "It drew nothing through OpenComposite.".into(), ..Default::default() });
    let model = model_with(games.to_vec());
    let pages = pages(&settings, &model);
    let game = page(&pages, &game_page(&program));
    assert_eq!(game.title, "The Lab");
    assert_eq!(game.find("game.openvr", Some(&program)).and_then(Item::value), Some("steamvr"));
    assert!(game.items.iter().any(|item| matches!(item, Item::Text { text, .. } if text == "It drew nothing through OpenComposite.")));
    // The row in the list names the game's own choice, and a game without one follows the setting
    let Some(Item::Buttons(row)) = page(&pages, PLAY).find("game.play", Some(&program)) else { panic!() };
    assert_eq!(row.detail, "SteamVR");
    // The headset sets The Lab back to the setting for every program: the choice is the user's now,
    // so cranvr's reason goes and the options leave no entry
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.openvr", "default").of(program.clone()));
    assert!(out.changed && !out.restart);
    assert!(!settings.launch.contains_key(&program), "{:?}", settings.launch);
    // The two eye options ask for opposite things; one-pass is the default so turning it back on restores default
    apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.eye_per_pass", "on").of(program.clone()));
    let options = &settings.launch[&program];
    assert!(options.eye_per_pass && !options.eye_one_pass && !options.eye_per_pass_declined);
    apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.eye_one_pass", "on").of(program.clone()));
    assert!(!settings.launch.contains_key(&program), "{:?}", settings.launch);
    // Legacy OpenGL (2.1) starts off, adds CRANVR_GL_LEGACY=1 when on, and leaves no entry when turned back off
    let plain = steam::program(&added()).unwrap();
    assert_eq!(page(&super::pages(&settings, &model_with(games.to_vec())), &game_page(&plain)).find("game.legacy_opengl", Some(&plain)).and_then(Item::value), Some("off"));
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.legacy_opengl", "on").of(plain.clone()));
    assert!(out.changed && !out.restart && settings.launch[&plain].legacy_opengl);
    let pages_legacy = super::pages(&settings, &model_with(games.to_vec()));
    assert_eq!(page(&pages_legacy, &game_page(&plain)).find("game.legacy_opengl", Some(&plain)).and_then(Item::value), Some("on"));
    assert!(page(&pages_legacy, &game_page(&plain)).items.iter().any(|item| matches!(item, Item::Text { text, .. } if text.contains("CRANVR_GL_LEGACY=1"))));
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.legacy_opengl", "off").of(plain.clone()));
    assert!(out.changed && !out.restart && !settings.launch.contains_key(&plain));
    // A word that is no VR system, and a game that is not installed, change nothing
    let before = settings.clone();
    assert!(apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.openvr", "oculus").of(program.clone())).refused.is_some());
    assert!(apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.openvr", "off").of("C:\\Gone\\gone.exe")).refused.is_some());
    assert_eq!(settings, before);
}

#[test]
fn per_game_render_size_shows_learned_badge_allows_reset_and_locks_manual_choice() {
    let games = [lab(), added()];
    let program = steam::program(&lab()).unwrap();
    let mut settings = Settings { game_scale: 1.0, ..Default::default() };
    let mut model = model_with(games.to_vec());
    model.learned_sizes = vec![cranvr_common::game_sizes::Entry { program: program.clone(), share: 0.921 }];

    // Play page shows the auto-scaled share; Options shows status + Reset learned size button
    let built = pages(&settings, &model);
    let Some(Item::Buttons(row)) = page(&built, PLAY).find("game.play", Some(&program)) else { panic!() };
    assert_eq!(row.detail, "OpenComposite · 92% auto");
    let game = page(&built, &game_page(&program));
    assert_eq!(game.find("game.render_scale", Some(&program)).and_then(Item::value), Some("auto"));
    assert!(game.items.iter().any(|item| matches!(item, Item::Text { text, .. } if text.contains("Auto-scaled to 92%"))));
    assert!(game.find("game.size.forget", Some(&program)).is_some());

    // Single-game reset emits ForgetGameSize for this game only; unknown programs are refused
    let out = apply(&mut settings, &model, &Request::run("game.size.forget").of(program.clone()));
    assert_eq!(out.effects, vec![Effect::ForgetGameSize(program.clone())]);
    assert!(apply(&mut settings, &model, &Request::run("game.size.forget").of("C:\\Gone\\gone.exe")).refused.is_some());

    // Picking a fixed percentage syncs game-sizes.txt without restarting the host
    let out = apply(&mut settings, &model, &Request::set("game.render_scale", "85").of(program.clone()));
    assert!(out.changed && !out.restart);
    assert_eq!(out.effects, vec![Effect::SyncGameSizes]);
    assert_eq!(settings.launch[&program].render_scale, Some(85));

    let built_locked = pages(&settings, &model);
    let Some(Item::Buttons(row_locked)) = page(&built_locked, PLAY).find("game.play", Some(&program)) else { panic!() };
    assert_eq!(row_locked.detail, "OpenComposite · 85%");
    let game_locked = page(&built_locked, &game_page(&program));
    assert_eq!(game_locked.find("game.render_scale", Some(&program)).and_then(Item::value), Some("85"));
    assert!(game_locked.find("game.size.forget", Some(&program)).is_none());

    // Switching to 100% while Stream is 70% shows the override clearly on Play and Options
    let mut low_stream = Settings { game_scale: 0.7, ..Default::default() };
    let out = apply(&mut low_stream, &model, &Request::set("game.render_scale", "100").of(program.clone()));
    assert!(out.changed && !out.restart && out.effects == vec![Effect::SyncGameSizes]);
    let built_override = pages(&low_stream, &model);
    let Some(Item::Buttons(row_override)) = page(&built_override, PLAY).find("game.play", Some(&program)) else { panic!() };
    assert_eq!(row_override.detail, "OpenComposite · 100%");
    let game_override = page(&built_override, &game_page(&program));
    assert!(game_override.items.iter().any(|item| matches!(item, Item::Text { text, .. } if text.contains("Overrides Stream (70%)") && text.contains("100% of the headset eye"))));
    let Some(Item::Choice(scale_choice)) = game_override.find("game.render_scale", Some(&program)) else { panic!() };
    assert_eq!(scale_choice.options[0].label, "As in Stream (70%)");

    // Switching back to Auto clears the entry and triggers SyncGameSizes to unlock
    let out = apply(&mut settings, &model, &Request::set("game.render_scale", "auto").of(program.clone()));
    assert!(out.changed && !out.restart);
    assert_eq!(out.effects, vec![Effect::SyncGameSizes]);
    assert!(!settings.launch.contains_key(&program));

    // Accepts 125% panel scale and rejects unsupported scale values
    let out = apply(&mut settings, &model, &Request::set("game.render_scale", "125").of(program.clone()));
    assert!(out.changed && !out.restart && settings.launch[&program].render_scale == Some(125));
    assert!(apply(&mut settings, &model, &Request::set("game.render_scale", "150").of(program)).refused.is_some());
}

#[test]
fn per_game_refresh_rate_shows_badge_explains_override_and_rejects_unknown_rates() {
    let games = [lab(), added()];
    let program = steam::program(&lab()).unwrap();
    let mut settings = Settings { fps: 120, ..Default::default() };
    let model = model_with(games.to_vec());

    // Default is Auto with no extra badge or status line
    let built = pages(&settings, &model);
    let game = page(&built, &game_page(&program));
    assert_eq!(game.find("game.refresh_rate", Some(&program)).and_then(Item::value), Some("auto"));
    let Some(Item::Choice(choice)) = game.find("game.refresh_rate", Some(&program)) else { panic!() };
    let keys: Vec<&str> = choice.options.iter().map(|opt| opt.value.as_str()).collect();
    assert_eq!(keys, ["auto", "72", "80", "90", "120"]);

    // Pinning 80 Hz alongside 85% render scale shows both badges and explains the switch
    apply(&mut settings, &model, &Request::set("game.render_scale", "85").of(program.clone()));
    let out = apply(&mut settings, &model, &Request::set("game.refresh_rate", "80").of(program.clone()));
    assert!(out.changed && !out.restart && out.effects.is_empty());
    assert_eq!(settings.launch[&program].refresh_rate, Some(80));
    assert_eq!(launch::program_refresh_rate(&settings.launch, &program.to_ascii_lowercase()), Some(80));
    let built = pages(&settings, &model);
    let Some(Item::Buttons(row)) = page(&built, PLAY).find("game.play", Some(&program)) else { panic!() };
    assert_eq!(row.detail, "OpenComposite · 85% · 80 Hz");
    let game = page(&built, &game_page(&program));
    assert!(game.items.iter().any(|item| matches!(item, Item::Text { text, .. } if text.contains("Switches the stream to 80 Hz") && text.contains("Restores 120 Hz"))));

    // Pinning the same rate as global Stream settings notes the match
    apply(&mut settings, &model, &Request::set("game.refresh_rate", "120").of(program.clone()));
    let built = pages(&settings, &model);
    let game = page(&built, &game_page(&program));
    assert!(game.items.iter().any(|item| matches!(item, Item::Text { text, .. } if text.contains("matches the current Stream setting"))));

    // Returning both options to Auto removes the empty launch entry
    apply(&mut settings, &model, &Request::set("game.render_scale", "auto").of(program.clone()));
    let out = apply(&mut settings, &model, &Request::set("game.refresh_rate", "auto").of(program.clone()));
    assert!(out.changed && !out.restart);
    assert!(!settings.launch.contains_key(&program));

    // Rejects unsupported refresh rates
    assert!(apply(&mut settings, &model, &Request::set("game.refresh_rate", "60").of(program.clone())).refused.is_some());
    assert!(apply(&mut settings, &model, &Request::set("game.refresh_rate", "144").of(program)).refused.is_some());
}

#[test]
fn game_startup_status_tracks_launch_shader_compile_and_clears_on_first_frame() {
    let start = Instant::now();
    let games = [lab()];
    let program = steam::program(&lab()).unwrap();
    let mut model = model_with(games.to_vec());
    assert_eq!(game_startup_status(&model, start), None);

    // Before Steam is up: mentions Steam, Wine, and shader compilation without per-second jitter
    model.steam_running = false;
    model.pending = Some(pending::Pending::new(pending::Request::Play(program.clone()), &model, start));
    let s0 = game_startup_status(&model, start + std::time::Duration::from_secs(5)).unwrap();
    assert!(s0.contains("Starting Steam and Wine for The Lab") && s0.contains("compile shaders"), "{s0}");
    assert!(!s0.contains("5 s"), "{s0}");

    // With Steam running and 35 s elapsed: buckets down to 30 s
    model.steam_running = true;
    let s35 = game_startup_status(&model, start + std::time::Duration::from_secs(35)).unwrap();
    assert!(s35.contains("Starting The Lab in Wine (30 s)"), "{s35}");

    // Past ANSWER_TIME: keeps a calm shader-compile hint and Stop instructions
    let s95 = game_startup_status(&model, start + std::time::Duration::from_secs(95)).unwrap();
    assert!(s95.contains("Still starting The Lab (1 min 30 s)") && s95.contains("Press Stop"), "{s95}");

    // Play page and vr_menu carry the startup status when no explicit notice is active
    let built = pages(&Settings::default(), &model);
    assert!(page(&built, PLAY).items.iter().any(|item| matches!(item, Item::Text { text, .. } if text.contains("The Lab"))));
    let menu: Value = serde_json::from_str(&vr_menu(&Settings::default(), &model)).unwrap();
    assert!(menu["notice"].as_str().is_some_and(|n| n.contains("The Lab")), "{menu}");

    // Connected without headset prompts connecting headset
    model.apply_status_for_test(&serde_json::json!({"type": "game", "connected": true, "name": "The Lab", "program": program}));
    let no_hmd = game_startup_status(&model, Instant::now()).unwrap();
    assert!(no_hmd.contains("Connect the headset"), "{no_hmd}");

    // Connected with headset waits for the first rendered frame
    model.apply_status_for_test(&serde_json::json!({"type": "headset", "connected": true, "eye": [1248, 1306], "fps": 120.0}));
    model.game_connected_at = Some(start);
    let waiting = game_startup_status(&model, start + std::time::Duration::from_secs(60)).unwrap();
    assert!(waiting.contains("The Lab connected (1 min)") && waiting.contains("first frame"), "{waiting}");

    // Zero game frames keeps status; first non-zero game_frames clears it
    model.apply_status_for_test(&serde_json::json!({"type": "stats", "fps": 120.0, "game_frames": 0}));
    assert!(game_startup_status(&model, start + std::time::Duration::from_secs(65)).is_some());
    model.apply_status_for_test(&serde_json::json!({"type": "stats", "fps": 120.0, "game_frames": 12}));
    assert_eq!(game_startup_status(&model, start + std::time::Duration::from_secs(70)), None);

    // Explicit error/black-eye notice wins over startup status in vr_menu
    model.apply_status_for_test(&serde_json::json!({"type": "game", "connected": false}));
    model.pending = Some(pending::Pending::new(pending::Request::Play(program), &model, Instant::now()));
    model.note_message("Wine exited with 1".into());
    let menu: Value = serde_json::from_str(&vr_menu(&Settings::default(), &model)).unwrap();
    assert_eq!(menu["notice"].as_str(), Some("Wine exited with 1"));
}

#[test]
fn a_game_s_graphics_choice_adds_its_engine_s_argument_and_says_where_it_comes_from() {
    let unity = launch::Engine { small_window: None, ..launch::UNITY };
    let games = [Game { engine: Some(unity), ..lab() }, added()];
    let program = steam::program(&lab()).unwrap();
    let plain = steam::program(&added()).unwrap();
    let mut settings = Settings::default();
    let texts = |settings: &Settings, program: &str| -> Vec<String> {
        let pages = pages(settings, &model_with(games.to_vec()));
        page(&pages, &game_page(program)).items.iter().filter_map(|item| match item { Item::Text { text, .. } => Some(text.clone()), _ => None }).collect()
    };
    let pages_now = pages(&settings, &model_with(games.to_vec()));
    assert_eq!(page(&pages_now, &game_page(&program)).find("game.graphics", Some(&program)).and_then(Item::value), Some("own"));
    assert!(texts(&settings, &program).iter().any(|text| text.contains("Vulkan adds -force-vulkan, Direct3D 11 adds -force-d3d11")));
    // A game of no known engine says nothing until the user chooses
    assert!(!texts(&settings, &plain).iter().any(|text| text.contains("adds")));
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.graphics", "vulkan").of(program.clone()));
    assert!(out.changed && !out.restart);
    assert_eq!(settings.launch[&program].graphics, Some(Graphics::Vulkan));
    let lines = texts(&settings, &program);
    assert!(lines.iter().any(|text| text.starts_with("The game gets -force-vulkan, the argument of Unity games")), "{lines:?}");
    assert!(lines.iter().any(|text| text == "The game starts with: DXMT_SKIP_PRESENT=1 DXMT_RT_ARRAY_INDEX_FROM_ANY_SHADER=1 -force-vulkan"), "{lines:?}");
    // Without an engine the line asks for the argument, and a typed one wins
    apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.graphics", "vulkan").of(plain.clone()));
    assert!(texts(&settings, &plain).iter().any(|text| text.starts_with("cranvr does not know the argument for Vulkan")));
    settings.launch.get_mut(&plain).unwrap().vulkan_args = "+gfx_strAPI VLK".into();
    assert!(texts(&settings, &plain).iter().any(|text| text == "The game gets +gfx_strAPI VLK, as typed under Advanced."));
    // The game's own choice again leaves no entry, and a word that is no API changes nothing
    apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.graphics", "own").of(program.clone()));
    assert!(!settings.launch.contains_key(&program));
    assert!(apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.graphics", "opengl").of(program.clone())).refused.is_some());
}

#[test]
fn a_unity_game_gets_a_small_window_with_its_reason_until_the_mac_window_shows_the_picture() {
    let games = [Game { engine: Some(launch::UNITY), ..lab() }, added()];
    let program = steam::program(&lab()).unwrap();
    let plain = steam::program(&added()).unwrap();
    let small = launch::UNITY.small_window.unwrap();
    let mut settings = Settings::default();
    let texts = |settings: &Settings, program: &str| -> Vec<String> {
        let pages = pages(settings, &model_with(games.to_vec()));
        page(&pages, &game_page(program)).items.iter().filter_map(|item| match item { Item::Text { text, .. } => Some(text.clone()), _ => None }).collect()
    };
    let pages_now = pages(&settings, &model_with(games.to_vec()));
    let choice = page(&pages_now, &game_page(&program)).find("game.window", Some(&program)).cloned();
    assert_eq!(choice.as_ref().and_then(Item::value), Some("default"));
    let Some(Item::Choice(choice)) = choice else { panic!("no window choice") };
    assert_eq!(choice.options[0].label, "As in Settings (Small)");
    let lines = texts(&settings, &program);
    assert!(lines.iter().any(|text| text.starts_with(&format!("The game gets {small}, the small window of Unity games"))), "{lines:?}");
    assert!(lines.iter().any(|text| text == &format!("The game starts with: DXMT_SKIP_PRESENT=1 DXMT_RT_ARRAY_INDEX_FROM_ANY_SHADER=1 {small}")), "{lines:?}");
    assert!(settings.launch.is_empty(), "the default leaves no entry");
    // A game of no known engine says that it keeps its own window
    assert!(texts(&settings, &plain).iter().any(|text| text.starts_with("cranvr knows no arguments of a small window for this game")));
    // The game's own window: no argument
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.window", "own").of(program.clone()));
    assert!(out.changed && !out.restart);
    assert_eq!(settings.launch[&program].window, Some(launch::Window::Own));
    assert!(texts(&settings, &program).iter().any(|text| text == "The game starts with: DXMT_SKIP_PRESENT=1 DXMT_RT_ARRAY_INDEX_FROM_ANY_SHADER=1"));
    apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.window", "default").of(program.clone()));
    assert!(settings.launch.is_empty());
    // The picture on the Mac: the game keeps its own window, and the line says why
    settings.wine.mac_window = true;
    let lines = texts(&settings, &program);
    assert!(lines.iter().any(|text| text.starts_with("The game's window on the Mac shows its picture")), "{lines:?}");
    assert!(lines.iter().any(|text| text == "The game starts with: DXMT_RT_ARRAY_INDEX_FROM_ANY_SHADER=1"), "{lines:?}");
    // A word that is no window changes nothing
    assert!(apply(&mut settings, &model_with(games.to_vec()), &Request::set("game.window", "huge").of(program.clone())).refused.is_some());
}

#[test]
fn play_starts_a_game_by_its_program_and_stop_ends_steam_and_games() {
    let games = [lab(), added()];
    let program = steam::program(&lab()).unwrap();
    let mut settings = Settings::default();
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::run("game.play").of(program.clone()));
    assert_eq!(out.effects, [Effect::Play(lab())]);
    assert_eq!(out.pending, Some(pending::Request::Play(program.clone())));
    assert!(!out.changed);
    // Repeated presses while the same game is starting or already playing launch no second copy
    let mut starting = model_with(games.to_vec());
    starting.pending = Some(crate::pending::Pending::new(pending::Request::Play(program.clone()), &starting, Instant::now()));
    let duplicate = apply(&mut settings, &starting, &Request::run("game.play").of(program.clone()));
    assert!(duplicate.effects.is_empty() && duplicate.refused.is_none());
    let plain_program = steam::program(&added()).unwrap();
    let other_while_starting = apply(&mut settings, &starting, &Request::run("game.play").of(plain_program.clone()));
    assert!(other_while_starting.effects.is_empty() && other_while_starting.refused.is_some());
    let mut playing = model_with(games.to_vec());
    playing.game_program = Some("TheLab.exe".into());
    let while_playing = apply(&mut settings, &playing, &Request::run("game.play").of(program.clone()));
    assert!(while_playing.effects.is_empty() && while_playing.refused.is_none());
    let other_while_playing = apply(&mut settings, &playing, &Request::run("game.play").of(plain_program));
    assert!(other_while_playing.effects.is_empty() && other_while_playing.refused.is_some());
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::run("steam.stop"));
    assert_eq!((out.effects, out.pending), (vec![Effect::StopAll], Some(pending::Request::StopSteam)));
    assert!(apply(&mut settings, &model_with(games.to_vec()), &Request::run("game.play").of("C:\\Gone\\gone.exe")).refused.is_some());
}

#[test]
fn a_running_game_shows_stop_and_a_play_that_runs_says_starting() {
    let program = steam::program(&lab()).unwrap();
    let mut model = model_with(vec![lab()]);
    model.pending = Some(crate::pending::Pending::new(pending::Request::Play(program.clone()), &model, Instant::now()));
    let settings = Settings::default();
    let play = |model: &Model| {
        let pages = pages(&settings, model);
        let Some(Item::Buttons(row)) = page(&pages, PLAY).find("game.play", Some(&program)).cloned() else { panic!() };
        row
    };
    assert_eq!(play(&model).buttons[0].words(), "Starting...");
    // The host names the game's program: the start is done and the row offers Stop
    model.game_program = Some("TheLab.exe".into());
    let row = play(&model);
    assert_eq!(row.buttons.iter().map(|b| b.words()).collect::<Vec<_>>(), ["Playing", "Options", "Stop"]);
}

#[test]
fn only_a_game_that_the_user_added_has_remove() {
    let games = [lab(), added()];
    let mut settings = Settings::default();
    settings.added_games.push(crate::backend::AddedGame { name: "Plain".into(), program: PathBuf::from("/Users/x/Plain/plain.exe") });
    let model = model_with(games.to_vec());
    let pages = pages(&settings, &model);
    let lab_program = steam::program(&lab()).unwrap();
    let added_program = steam::program(&added()).unwrap();
    let removes = |id: &str| page(&pages, id).items.iter().any(|item| item.button("game.remove", Some(&added_program)).is_some() || item.button("game.remove", Some(&lab_program)).is_some());
    assert!(!removes(&game_page(&lab_program)));
    assert!(removes(&game_page(&added_program)));
    assert!(apply(&mut settings.clone(), &model_with(games.to_vec()), &Request::run("game.remove").of(lab_program)).refused.is_some());
    let out = apply(&mut settings, &model_with(games.to_vec()), &Request::run("game.remove").of(added_program));
    assert!(out.changed && settings.added_games.is_empty());
}

#[test]
fn the_controls_travel_with_the_menu_and_come_back_with_a_request() {
    let mut settings = Settings::default();
    // A file without `controls` gets the standard mapping
    let partial: Settings = serde_json::from_str(r#"{"fps": 90}"#).unwrap();
    assert_eq!((partial.fps, partial.controls), (90, Controls::default()));
    settings.controls.set(Hand::Right, Control::Secondary, Action::Keyboard);
    let menu: Value = serde_json::from_str(&vr_menu(&settings, &Model::default())).unwrap();
    assert_eq!(menu["controls"]["right"]["secondary"], "keyboard");
    assert_eq!(menu["controls"]["models_in_game"], "while_pointing");
    // The headset sends the whole mapping back as it changed it
    let mut changed = settings.controls;
    assert!(changed.set(Hand::Left, Control::Grip, Action::Recenter));
    let never = Controls { models_in_game: ModelsInGame::Never, ..changed };
    let out = apply(&mut settings, &Model::default(), &Request::set("controls", serde_json::to_string(&never).unwrap()));
    assert!(out.changed && !out.restart);
    assert_eq!(settings.controls, never);
    // A value that is no mapping changes nothing
    assert!(apply(&mut settings, &Model::default(), &Request::set("controls", "5")).refused.is_some());
    assert_eq!(settings.controls, never);
}

#[test]
fn the_menu_carries_the_pages_and_the_notice_only_while_there_is_one() {
    let mut model = Model::default();
    let read = |model: &Model| serde_json::from_str::<Value>(&vr_menu(&Settings::default(), model)).unwrap();
    assert!(read(&model).get("notice").is_none());
    assert_eq!(read(&model)["pages"][0]["id"], PLAY);
    model.note_message("The right eye stayed black. The game restarts.".into());
    assert_eq!(read(&model)["notice"], "The right eye stayed black. The game restarts.");
    // The pages read back as the headset reads them, without the window's hints
    let pages: Vec<Page> = serde_json::from_value(read(&model)["pages"].clone()).unwrap();
    let mut shown = super::pages(&Settings::default(), &model);
    shown.iter_mut().for_each(|page| page.items.iter_mut().for_each(Item::drop_hint));
    assert_eq!(pages, shown);
    assert!(!read(&model).to_string().contains("\"hint\""));
}

fn steam_words(model: &Model) -> (Vec<String>, Vec<String>) {
    let pages = pages(&Settings::default(), model);
    let steam = page(&pages, STEAM);
    let mut texts = Vec::new();
    let mut buttons = Vec::new();
    for item in &steam.items {
        match item {
            Item::Text { text, .. } => texts.push(text.clone()),
            Item::Buttons(row) => buttons.extend(row.buttons.iter().map(|button| button.words().to_string())),
            _ => {}
        }
    }
    (texts, buttons)
}

#[test]
fn the_steam_page_offers_the_setup_that_this_mac_needs() {
    // A new Mac: no Rosetta, no Wine
    let mut model = Model::default();
    let (texts, buttons) = steam_words(&model);
    assert_eq!(buttons, ["Set up games"]);
    assert!(texts.iter().any(|text| text.starts_with("Rosetta 2 is missing")), "{texts:?}");
    assert!(texts.iter().any(|text| text.starts_with("Game support: Wine runs Windows games")), "{texts:?}");
    // The play page says what keeps the games away and links the Steam page
    let pages = pages(&Settings::default(), &model);
    let Item::Buttons(row) = &page(&pages, PLAY).items[0] else { panic!() };
    assert_eq!((row.title.as_str(), row.buttons[0].press.clone()), ("This Mac needs a setup for games", cranvr_common::menu::Press::Open { page: STEAM.into() }));
    // An older game support gets its update, a broken Steam its repair
    model.rosetta = true;
    model.steam = SteamState::Ready;
    model.game_support = Some("2026.11.20.1".into());
    model.game_support_outdated = true;
    assert_eq!(steam_words(&model).1, ["Update game support", "Open Steam", "Stop Steam and games"]);
    let outdated_pages = super::pages(&Settings::default(), &model);
    let Item::Buttons(row) = &page(&outdated_pages, PLAY).items[0] else { panic!() };
    assert_eq!(row.buttons[0].label, "Update game support");
    let mut outdated_play = model_with(vec![lab()]);
    outdated_play.game_support_outdated = true;
    let refused = apply(&mut Settings::default(), &outdated_play, &Request::run("game.play").of(steam::program(&lab()).unwrap()));
    assert!(refused.effects.is_empty() && refused.pending.is_none() && refused.refused.is_some());
    model.game_support_outdated = false;
    model.steam = SteamState::NeedsSetup;
    assert_eq!(steam_words(&model).1, ["Repair Steam"]);
    // A ready Steam opens and stops, and a user who never signed in is told where
    model.steam = SteamState::Ready;
    let (texts, buttons) = steam_words(&model);
    assert_eq!(buttons, ["Open Steam", "Stop Steam and games"]);
    assert!(texts.iter().any(|text| text.starts_with("Sign in to Steam once")));
    model.steam_running = true;
    model.steam_signed_in = true;
    let (texts, buttons) = steam_words(&model);
    assert_eq!(buttons, ["Stop Steam and games"]);
    assert!(texts.contains(&"Steam is running".to_string()) && !texts.iter().any(|text| text.starts_with("Sign in")));
    assert!(page(&super::pages(&Settings::default(), &model), PLAY).items.iter().all(|item| !matches!(item, Item::Buttons(row) if row.buttons.iter().any(|b| b.press == cranvr_common::menu::Press::Open { page: STEAM.into() }))));
}

#[test]
fn a_running_setup_shows_its_steps_and_a_failed_one_offers_retry() {
    use crate::setup::{Progress, Step};
    let mut model = Model { rosetta: true, ..Default::default() };
    model.setup = Some(Setup { steps: vec![(Step::GameSupport, Progress::Working("Downloading 40%".into())), (Step::Steam, Progress::Waiting)] });
    let (texts, buttons) = steam_words(&model);
    assert_eq!(buttons, ["Setting up..."]);
    assert!(texts.contains(&"Game support: Downloading 40%".to_string()) && texts.contains(&"Steam for Windows: Waiting".to_string()), "{texts:?}");
    model.setup = Some(Setup { steps: vec![(Step::GameSupport, Progress::Failed("The download did not reach its server".into())), (Step::Steam, Progress::Waiting)] });
    let (texts, buttons) = steam_words(&model);
    assert_eq!(buttons, ["Retry"]);
    assert!(texts.contains(&"Game support: Failed: The download did not reach its server".to_string()));
}

#[test]
fn setup_and_open_steam_are_actions_of_either_app() {
    let mut settings = Settings::default();
    assert_eq!(apply(&mut settings, &Model::default(), &Request::run("setup.start")).effects, [Effect::Setup]);
    let out = apply(&mut settings, &Model::default(), &Request::run("steam.open"));
    assert_eq!((out.effects, out.pending), (vec![Effect::OpenSteam], Some(pending::Request::OpenSteam)));
    assert!(!out.changed);
}

#[test]
fn every_setting_stands_on_one_page_only() {
    let model = model_with(vec![lab()]);
    let pages = pages(&Settings { virtual_display: Some((1920, 1080)), ..Settings::default() }, &model);
    let mut seen = std::collections::BTreeMap::new();
    for page in &pages {
        for item in &page.items {
            let id = match item {
                Item::Choice(choice) => (choice.id.clone(), choice.subject.clone()),
                Item::Toggle(toggle) => (toggle.id.clone(), toggle.subject.clone()),
                Item::Field(field) => (field.id.clone(), field.subject.clone()),
                _ => continue,
            };
            assert!(seen.insert(id.clone(), page.id.clone()).is_none(), "{id:?} stands twice");
        }
    }
    // Each setting of the table has a page
    for id in cranvr_host_core::pages::setting_ids(cranvr_host_core::HostPlatform::Mac) {
        assert!(seen.contains_key(&(id.to_string(), None)), "{id} has no page");
    }
    let listed: Vec<&str> = pages.iter().filter(|page| page.listed).map(|page| page.short.as_str()).collect();
    assert_eq!(listed, ["Play", "Steam", "Stream", "Connection", "Desktop", "Record", "Sound", "Wine", "Headset", "Mac", "Add game", "Log"]);
}

#[test]
fn the_connection_choice_reaches_the_running_host_and_restarts_nothing() {
    let mut settings = Settings::default();
    let model = Model::default();
    assert_eq!(page(&pages(&settings, &model), CONNECTION).find("connection", None).and_then(Item::value), Some("automatic"));
    let out = apply(&mut settings, &model, &Request::set("connection", "wifi"));
    assert_eq!((out.changed, out.restart, out.effects), (true, false, vec![Effect::TellConnection(Connection::WiFi)]));
    assert_eq!(settings.connection, Connection::WiFi);
    // The same choice again tells nothing
    assert!(apply(&mut settings, &model, &Request::set("connection", "wifi")).effects.is_empty());
    assert!(apply(&mut settings, &model, &Request::set("connection", "bluetooth")).refused.is_some());
}

#[test]
fn the_connection_page_offers_the_cables_tool_when_the_mac_lacks_it() {
    let settings = Settings::default();
    let mut model = Model::default();
    model.usb.looked = true;
    let buttons = |model: &Model| page(&pages(&settings, model), CONNECTION).items.iter().filter_map(|item| item.button("usb.download", None).map(|button| button.label.clone())).collect::<Vec<_>>();
    assert_eq!(buttons(&model), ["Add USB support"]);
    model.usb.download = Download::Failed("The download stopped".into());
    assert_eq!(buttons(&model), ["Try again"]);
    model.usb.adb = Some("/usr/bin/adb".into());
    assert!(buttons(&model).is_empty());
    assert_eq!(apply(&mut settings.clone(), &model, &Request::run("usb.download")).effects, [Effect::DownloadUsb]);
}

#[test]
fn the_desktop_page_shows_the_2x_display_and_main_display_choices_together() {
    let mut settings = Settings::default();
    let model = Model::default();
    let has = |settings: &Settings, id: &str| page(&pages(settings, &model), DESKTOP).find(id, None).is_some();
    // Both settings start off by default; main-display switch shows beside Screen in VR right away.
    assert!(has(&settings, "virtual_display") && has(&settings, "vr_main_display") && !has(&settings, "window_in_vr"));
    assert_eq!(settings.virtual_display, None);
    assert!(!settings.vr_main_display);
    let desktop = page(&pages(&settings, &model), DESKTOP).clone();
    if let Some(Item::Choice(choice)) = desktop.find("virtual_display", None) {
        assert!(choice.hint.contains("2x") && choice.hint.contains("sharper"), "{}", choice.hint);
        assert!(choice.options.iter().any(|opt| opt.label.contains("2x")), "{:?}", choice.options);
    } else {
        panic!("missing virtual_display choice");
    }
    if let Some(Item::Toggle(toggle)) = desktop.find("vr_main_display", None) {
        assert!(!toggle.on && toggle.hint.contains("new windows"), "{toggle:?}");
    } else {
        panic!("missing vr_main_display toggle");
    }
    // Turning on Main display from main picks the default 2x size automatically.
    let out = apply(&mut settings, &model, &Request::set("vr_main_display", "on"));
    assert!(out.changed && out.restart);
    assert_eq!(settings.virtual_display, Some((1920, 1080)));
    assert!(settings.vr_main_display);
    assert!(has(&settings, "window_in_vr"));
    // Choosing another 2x size keeps the main-display switch on.
    let out = apply(&mut settings, &model, &Request::set("virtual_display", "2560x1440"));
    assert!(out.changed && out.restart);
    assert_eq!(settings.virtual_display, Some((2560, 1440)));
    assert!(settings.vr_main_display);
    assert_eq!(page(&pages(&settings, &model), DESKTOP).find("virtual_display", None).and_then(Item::value), Some("2560x1440"));
    // Returning to the main display turns the main-display switch off.
    let out = apply(&mut settings, &model, &Request::set("virtual_display", "main"));
    assert!(out.changed && out.restart);
    assert_eq!(settings.virtual_display, None);
    assert!(!settings.vr_main_display);
    assert!(!has(&settings, "window_in_vr"));
    // Re-pick 2560x1440 without main-display switch; window_in_vr does not restart the host.
    assert!(apply(&mut settings, &model, &Request::set("virtual_display", "2560x1440")).restart);
    assert!(!settings.vr_main_display);
    assert!(!apply(&mut settings, &model, &Request::set("window_in_vr", "on")).restart);
    assert!(apply(&mut settings, &model, &Request::set("desktop_fps", "60")).restart);
}

#[test]
fn picking_a_screen_or_main_display_turns_desktop_view_on_when_it_was_off() {
    let model = Model::default();
    let mut settings = Settings { desktop: false, virtual_display: Some((1920, 1080)), vr_main_display: true, ..Settings::default() };
    let desktop = page(&pages(&settings, &model), DESKTOP).clone();
    // While Desktop view is off, the page explains it, shows no active screen choice and hides window_in_vr.
    assert!(desktop.items.iter().any(|item| matches!(item, Item::Text { text, tone: Tone::Warn } if text.contains("Desktop view is off"))));
    assert_eq!(desktop.find("virtual_display", None).and_then(Item::value), Some(""));
    assert_eq!(desktop.find("vr_main_display", None).and_then(Item::value), Some(OFF));
    assert!(desktop.find("window_in_vr", None).is_none());

    // Picking The main display while Desktop view is off turns Desktop view on and restarts the host.
    let out = apply(&mut settings, &model, &Request::set("virtual_display", "main"));
    assert!(out.changed && out.restart);
    assert!(settings.desktop);
    assert_eq!(settings.virtual_display, None);
    assert!(!settings.vr_main_display);

    // Picking a 2x virtual display while Desktop view is off turns Desktop view on and restarts the host.
    settings.desktop = false;
    let out = apply(&mut settings, &model, &Request::set("virtual_display", "2560x1440"));
    assert!(out.changed && out.restart);
    assert!(settings.desktop);
    assert_eq!(settings.virtual_display, Some((2560, 1440)));

    // Turning on Main display while Desktop view is off turns Desktop view on and chooses a 2x size.
    let mut off_main = Settings { desktop: false, virtual_display: None, vr_main_display: false, ..Settings::default() };
    let out = apply(&mut off_main, &model, &Request::set("vr_main_display", ON));
    assert!(out.changed && out.restart);
    assert!(off_main.desktop);
    assert_eq!(off_main.virtual_display, Some((1920, 1080)));
    assert!(off_main.vr_main_display);
}

#[test]
fn a_missing_permission_has_ask_and_open_settings_on_the_mac() {
    let settings = Settings::default();
    let model = Model { permissions: [true, false, true], ..Default::default() };
    let desktop = page(&pages(&settings, &model), DESKTOP).clone();
    let rows: Vec<&Buttons> = desktop.items.iter().filter_map(|item| if let Item::Buttons(row) = item { Some(row) } else { None }).collect();
    assert_eq!(rows.iter().map(|row| row.title.as_str()).collect::<Vec<_>>(), ["Screen Recording: allowed", "System Audio Recording: not allowed", "Accessibility: allowed"]);
    assert!(rows[0].buttons.is_empty());
    assert!(rows[1].buttons[0].runs("permission.ask", Some("system_audio")));
    let out = apply(&mut settings.clone(), &model, &Request::run("permission.ask").of("system_audio"));
    assert_eq!(out.effects, [Effect::AskPermission(Permission::SystemAudio)]);
    let out = apply(&mut settings.clone(), &model, &Request::run("permission.settings").of("accessibility"));
    assert_eq!(out.effects, [Effect::PermissionSettings(Permission::Accessibility)]);
    assert!(apply(&mut settings.clone(), &model, &Request::run("permission.ask").of("camera")).refused.is_some());
}

#[test]
fn the_microphone_offers_the_macs_inputs_and_keeps_a_device_that_is_gone() {
    use crate::microphone::InputDevice;
    let mut settings = Settings::default();
    let mut model = Model { input_devices: vec![InputDevice { uid: "BuiltIn".into(), name: "MacBook Microphone".into() }], ..Default::default() };
    let options = |settings: &Settings, model: &Model| match page(&pages(settings, model), SOUND).find("microphone", None) {
        Some(Item::Choice(choice)) => choice.options.iter().map(|option| (option.value.clone(), option.label.clone())).collect::<Vec<_>>(),
        _ => panic!("no microphone"),
    };
    assert_eq!(options(&settings, &model)[1], ("mac:BuiltIn".to_string(), "MacBook Microphone".to_string()));
    let out = apply(&mut settings, &model, &Request::set("microphone", "mac:BuiltIn"));
    assert!(out.changed && !out.restart);
    assert_eq!(settings.microphone, MicrophoneSource::Mac { uid: "BuiltIn".into(), name: "MacBook Microphone".into() });
    // The device goes away: it stays a choice with its name, and the page says so
    model.input_devices.clear();
    assert_eq!(options(&settings, &model)[1], ("mac:BuiltIn".to_string(), "MacBook Microphone (not connected)".to_string()));
    assert!(page(&pages(&settings, &model), SOUND).items.iter().any(|item| matches!(item, Item::Text { text, .. } if text.starts_with("MacBook Microphone is not connected"))));
    assert!(apply(&mut settings, &model, &Request::set("microphone", "mac:Unknown")).refused.is_some());
    apply(&mut settings, &model, &Request::set("microphone", "off"));
    assert_eq!(settings.microphone, MicrophoneSource::Off);
}

#[test]
fn the_wine_page_has_the_options_of_every_program_and_the_mac_page_restarts_the_host() {
    let mut settings = Settings::default();
    settings.wine.dll_overrides = "winhttp=n,b".into();
    let model = Model { running: true, ..Default::default() };
    let pages = pages(&settings, &model);
    let wine = page(&pages, WINE);
    assert_eq!(wine.find("wine.openvr", None).and_then(Item::value), Some("opencomposite"));
    assert_eq!(wine.find("wine.dll_overrides", None).and_then(Item::value), Some("winhttp=n,b"));
    assert_eq!(wine.find("wine.env", None).and_then(Item::value), Some(""));
    let out = apply(&mut settings, &model, &Request::set("wine.dll_overrides", "  dinput8=n,b  "));
    assert!(out.changed && !out.restart && settings.wine.dll_overrides == "dinput8=n,b");
    let out = apply(&mut settings, &model, &Request::set("wine.env", "FOO=1 BAR=2"));
    assert!(out.changed && !out.restart && settings.wine.env == "FOO=1 BAR=2");
    let out = apply(&mut settings, &model, &Request::set("wine.mac_window", "on"));
    assert!(out.changed && !out.restart && settings.wine.mac_window);
    let mac = page(&pages, MAC);
    assert_eq!(mac.items.iter().find_map(|item| item.button("host.restart", None)).map(|b| b.label.as_str()), Some("Restart the host"));
    assert_eq!(apply(&mut settings, &model, &Request::run("host.restart")).effects, [Effect::RestartHost]);
}

#[test]
fn the_headsets_room_volume_interface_and_theme_wait_for_the_headsets_own_choice_and_travel_with_the_menu() {
    let mut settings = Settings::default();
    let model = Model::default();
    let read = |settings: &Settings| serde_json::from_str::<Value>(&vr_menu(settings, &Model::default())).unwrap();
    // A Mac that never heard the headset's choice has none: the menu says null, and the page selects nothing
    assert_eq!(read(&settings)["headset"], serde_json::json!({"room": null, "volume": null, "interface": null, "theme": null, "super_resolution": null}));
    assert_eq!(page(&pages(&settings, &model), HEADSET).find("headset_room", None).and_then(Item::value), Some(""));
    assert_eq!(page(&pages(&settings, &model), HEADSET).find("headset_interface", None).and_then(Item::value), Some(""));
    // The headset tells its choice, and later the user changes it in either app
    assert!(apply(&mut settings, &model, &Request::set("headset_room", "scene")).changed);
    assert!(apply(&mut settings, &model, &Request::set("headset_volume", "200")).changed);
    assert!(apply(&mut settings, &model, &Request::set("headset_interface", "3d")).changed);
    assert!(apply(&mut settings, &model, &Request::set("headset_interface", "flat")).changed);
    assert!(apply(&mut settings, &model, &Request::set("headset_theme", "amber")).changed);
    assert!(apply(&mut settings, &model, &Request::set("headset_super_resolution", "high")).changed);
    assert_eq!(read(&settings)["headset"], serde_json::json!({"room": "scene", "volume": 200, "interface": "flat", "theme": "amber", "super_resolution": "high"}));
    assert!(apply(&mut settings, &model, &Request::set("headset_theme", "green")).refused.is_some());
    assert!(apply(&mut settings, &model, &Request::set("headset_super_resolution", "ultra")).refused.is_some());
    assert!(apply(&mut settings, &model, &Request::set("headset_volume", "175")).refused.is_some());
    assert!(apply(&mut settings, &model, &Request::set("headset_interface", "round")).refused.is_some());
    // The values read back from the file
    let text = settings.file_text(None).unwrap();
    let back = Settings::read(&text).settings;
    assert_eq!(
        (
            back.headset_room.as_deref(),
            back.headset_volume,
            back.headset_interface.as_deref(),
            back.headset_theme.as_deref(),
            back.headset_super_resolution.as_deref()
        ),
        (Some("scene"), Some(200), Some("flat"), Some("amber"), Some("high"))
    );
}

#[test]
fn a_press_on_the_headsets_own_page_goes_to_the_headset() {
    let mut settings = Settings::default();
    let request = Request::run("headset.recenter");
    let out = apply(&mut settings, &Model::default(), &request);
    assert_eq!(out.effects, [Effect::ToHeadset(request)]);
    assert!(!out.changed);
    let toggle = Request::run("headset.panel").of("stats");
    assert_eq!(apply(&mut settings, &Model::default(), &toggle).effects, [Effect::ToHeadset(toggle)]);
    // The headset's page reaches the model with its status line, and goes with the headset
    let mut model = Model::default();
    model.apply_status_for_test(&serde_json::json!({"type": "headset_page", "page": {"id": "headset.own", "title": "In the headset", "items": [{"kind": "heading", "text": "Panels"}]}}));
    assert_eq!(model.headset_page.as_ref().map(|page| page.title.as_str()), Some("In the headset"));
    // The headset's counters page travels on the same status line under its own id without replacing headset_page
    model.apply_status_for_test(&serde_json::json!({"type": "headset_page", "page": {"id": crate::backend::HEADSET_STATS_PAGE, "title": "Headset counters", "items": [{"kind": "text", "text": "Frames: 120.0 fps decoded"}]}}));
    assert_eq!(model.headset_page.as_ref().map(|page| page.title.as_str()), Some("In the headset"));
    assert_eq!(model.headset_stats.as_ref().map(|page| page.title.as_str()), Some("Headset counters"));
    assert_eq!(apply(&mut settings, &model, &Request::set("headset.counters", ON)).effects, [Effect::SetHeadsetCounters(true)]);
    assert_eq!(apply(&mut settings, &model, &Request::set("headset.counters", OFF)).effects, [Effect::SetHeadsetCounters(false)]);
    assert!(apply(&mut settings, &model, &Request::set("headset.counters", "maybe")).refused.is_some());
    model.apply_status_for_test(&serde_json::json!({"type": "headset", "connected": false}));
    assert!(model.headset_page.is_none());
    assert!(model.headset_stats.is_none());
}

#[test]
fn the_headset_adds_or_runs_only_a_program_that_the_mac_found() {
    let found = PathBuf::from("/Users/x/Library/Application Support/cranvr/wine/prefix/drive_c/Games/Copy/game.exe");
    let model = Model { found_programs: vec![found.clone()], ..Default::default() };
    let mut settings = Settings::default();
    let programs = page(&pages(&settings, &model), PROGRAMS).clone();
    let Some(Item::Buttons(row)) = programs.items.get(1) else { panic!("{programs:?}") };
    assert_eq!((row.title.as_str(), row.detail.as_str()), ("Copy", "game.exe"));
    let subject = found.display().to_string();
    assert_eq!(apply(&mut settings, &model, &Request::run("programs.add").of(subject.clone())).effects, [Effect::AddProgram(found.clone())]);
    assert_eq!(apply(&mut settings, &model, &Request::run("programs.run").of(subject)).effects, [Effect::RunProgram(found)]);
    // A path that the Mac did not find starts nothing
    let out = apply(&mut settings, &model, &Request::run("programs.run").of("/bin/sh"));
    assert!(out.effects.is_empty() && out.refused.is_some());
}

#[test]
fn the_log_page_carries_the_newest_lines_only_for_a_while_after_the_headset_asked() {
    let mut model = Model::default();
    for n in 0..30 {
        model.log(format!("line {n}"));
    }
    let texts = |model: &Model| page(&pages(&Settings::default(), model), LOG).items.iter().filter_map(|item| if let Item::Text { text, .. } = item { Some(text.clone()) } else { None }).collect::<Vec<_>>();
    assert_eq!(texts(&model), ["The newest lines of the log show here for a minute."]);
    assert_eq!(apply(&mut Settings::default(), &model, &Request::run("log.watch")).effects, [Effect::WatchLog]);
    model.log_until = Some(Instant::now() + LOG_TIME);
    let lines = texts(&model);
    assert_eq!((lines.len(), lines.first().map(String::as_str), lines.last().map(String::as_str)), (14, Some("line 16"), Some("line 29")));
}

#[test]
fn a_game_s_row_and_page_say_why_its_cloud_files_hold_its_start() {
    let program = steam::program(&lab()).unwrap();
    let added_program = steam::program(&added()).unwrap();
    let mut settings = Settings::default();
    // A copy of a Steam game names the game's ID in its options, so its note is the game's note
    settings.launch.insert(added_program.clone(), launch::GameOptions { steam_app_id: "450390".into(), ..Default::default() });
    let mut model = model_with(vec![lab(), added()]);
    let note = "Steam has 2 cloud files of this game that are not on this Mac yet.";
    let notes = |pages: &[Page], id: &str| page(pages, id).items.iter().filter(|item| matches!(item, Item::Text { text, .. } if text == note)).count();
    assert_eq!(notes(&pages(&settings, &model), PLAY), 0);
    model.cloud.insert("450390".into(), note.into());
    let pages = pages(&settings, &model);
    assert_eq!(notes(&pages, PLAY), 2, "each row of the game shows the words");
    assert_eq!(notes(&pages, &game_page(&program)), 1);
    assert_eq!(notes(&pages, &game_page(&added_program)), 1);
}

#[test]
fn the_mac_page_lists_paired_headsets_with_forget_and_forgets_only_paired_keys() {
    use crate::backend::{Native, PairedHeadset};
    let settings = Settings::default();
    let key_a = "a".repeat(64);
    let key_b = "b".repeat(64);
    let unknown = "c".repeat(64);
    // Without a running host, the page offers no Forget button and refuses requests
    let mut model = Model::default();
    let all = pages(&settings, &model);
    let mac = page(&all, MAC);
    assert!(mac.items.iter().any(|item| matches!(item, Item::Text { text, .. } if text == "The host tells which headsets are paired while it runs.")));
    assert!(apply(&mut settings.clone(), &model, &Request::run("pairing.forget").of(key_a.clone())).refused.is_some());

    // With no paired headsets, the page says so
    model.native = Some(Native { port: 9950, paired: Vec::new(), pending: Vec::new() });
    let all = pages(&settings, &model);
    let mac = page(&all, MAC);
    assert!(mac.items.iter().any(|item| matches!(item, Item::Text { text, .. } if text == "No headset is paired yet.")));

    // One paired headset shows its name and a Forget button carrying its key, with no key clutter
    model.native = Some(Native { port: 9950, paired: vec![PairedHeadset { key: key_a.clone(), name: "Meta Quest 3".into() }], pending: Vec::new() });
    let all = pages(&settings, &model);
    let mac = page(&all, MAC);
    let Some(Item::Buttons(row)) = mac.find("pairing.forget", Some(&key_a)) else { panic!("{mac:?}") };
    assert_eq!((row.title.as_str(), row.detail.as_str()), ("Meta Quest 3", ""));
    assert_eq!(row.buttons.len(), 1);
    assert_eq!((row.buttons[0].label.as_str(), row.buttons[0].style), ("Forget", Style::Danger));
    // The menu for the headset carries the same Forget button
    let menu: Value = serde_json::from_str(&vr_menu(&settings, &model)).unwrap();
    let vr_pages: Vec<Page> = serde_json::from_value(menu["pages"].clone()).unwrap();
    assert!(page(&vr_pages, MAC).find("pairing.forget", Some(&key_a)).is_some());

    // Two paired headsets with the same name show the start of each key so the user can tell them apart
    model.native = Some(Native {
        port: 9950,
        paired: vec![
            PairedHeadset { key: key_a.clone(), name: "Meta Quest 3".into() },
            PairedHeadset { key: key_b.clone(), name: "Meta Quest 3".into() },
        ],
        pending: Vec::new(),
    });
    let all = pages(&settings, &model);
    let mac = page(&all, MAC);
    let Some(Item::Buttons(row_a)) = mac.find("pairing.forget", Some(&key_a)) else { panic!() };
    let Some(Item::Buttons(row_b)) = mac.find("pairing.forget", Some(&key_b)) else { panic!() };
    assert_eq!((row_a.detail.as_str(), row_b.detail.as_str()), (&key_a[..8], &key_b[..8]));

    // Pressing Forget for a paired key tells the host without restarting it; unknown or missing keys are refused
    let out = apply(&mut settings.clone(), &model, &Request::run("pairing.forget").of(key_a.clone()));
    assert_eq!((out.changed, out.restart, out.refused, out.effects), (false, false, None, vec![Effect::ForgetPairing(key_a)]));
    assert!(apply(&mut settings.clone(), &model, &Request::run("pairing.forget").of(unknown)).refused.is_some());
    assert!(apply(&mut settings.clone(), &model, &Request::run("pairing.forget")).refused.is_some());
}

#[test]
fn a_games_typed_fields_change_settings_and_drop_hints_for_the_headset() {
    let mut settings = Settings::default();
    let game = Game { app_id: "450390".into(), name: "The Lab".into(), exe: Some(PathBuf::from("/Users/x/The Lab/TheLab.exe")), ..Default::default() };
    let program = steam::program(&game).unwrap();
    let model = Model { games: vec![game], ..Default::default() };

    let fields = [
        ("game.dll_overrides", "  winhttp=n,b  ", "winhttp=n,b"),
        ("game.steam_app_id", " 620 ", "620"),
        ("game.env", "MOD_DIR=C:\\Games\\My Mod", "MOD_DIR=C:\\Games\\My Mod"),
        ("game.args", "--mod C:\\Games\\My Mod", "--mod C:\\Games\\My Mod"),
        ("game.vulkan_args", "+gfx_strAPI VLK", "+gfx_strAPI VLK"),
        ("game.direct3d_args", "-force-d3d11", "-force-d3d11"),
    ];
    for (id, raw, expected) in fields {
        let out = apply(&mut settings, &model, &Request::set(id, raw).of(program.clone()));
        assert!(out.changed && !out.restart && out.refused.is_none(), "{id}: {out:?}");
        let all = pages(&settings, &model);
        let opt = page(&all, &game_page(&program));
        assert_eq!(opt.find(id, Some(&program)).and_then(Item::value), Some(expected));
    }

    // Setting steam_app_id clears cranvr's automatic reason when the value changes
    settings.launch.get_mut(&program).unwrap().steam_app_id_reason = "from steam_appid.txt".into();
    let all = pages(&settings, &model);
    assert!(page(&all, &game_page(&program)).items.iter().any(|item| matches!(item, Item::Text { text, .. } if text == "from steam_appid.txt")));
    let out = apply(&mut settings, &model, &Request::set("game.steam_app_id", "620").of(program.clone()));
    assert!(!out.changed);
    assert_eq!(settings.launch[&program].steam_app_id_reason, "from steam_appid.txt");
    let out = apply(&mut settings, &model, &Request::set("game.steam_app_id", "450390").of(program.clone()));
    assert!(out.changed);
    assert!(settings.launch[&program].steam_app_id_reason.is_empty());

    // vr_menu carries every field value and drops its hints for the headset
    let menu: Value = serde_json::from_str(&vr_menu(&settings, &model)).unwrap();
    let vr_pages: Vec<Page> = serde_json::from_value(menu["pages"].clone()).unwrap();
    let vr_opt = page(&vr_pages, &game_page(&program));
    assert_eq!(vr_opt.find("game.args", Some(&program)).and_then(Item::value), Some("--mod C:\\Games\\My Mod"));
    for item in &vr_opt.items {
        if let Item::Field(field) = item {
            assert!(field.hint.is_empty(), "headset menu kept hint on {}", field.id);
        }
    }

    // Clearing every field removes the default entry from settings.launch
    for (id, _, _) in fields {
        apply(&mut settings, &model, &Request::set(id, "   ").of(program.clone()));
    }
    assert!(!settings.launch.contains_key(&program));
}

#[test]
fn broken_settings_and_missing_steamvr_offer_one_click_actions() {
    let mut settings = Settings::default();
    let games = [lab()];
    let program = steam::program(&lab()).unwrap();
    settings.launch.insert(program.clone(), GameOptions { openvr: Some(OpenVr::SteamVr), ..Default::default() });
    let mut model = Model {
        games: games.to_vec(),
        steam: SteamState::Ready,
        steamvr_installed: false,
        settings_problem: Some("cranvr cannot read its settings file.".into()),
        settings_broken: true,
        ..Default::default()
    };

    let all = pages(&settings, &model);
    assert!(page(&all, MAC).find("settings.reset", None).is_some());
    assert!(page(&all, &game_page(&program)).find("steam.install_steamvr", None).is_some());

    let out = apply(&mut settings, &model, &Request::run("settings.reset"));
    assert_eq!(out.effects, vec![Effect::ResetBrokenSettings]);
    let out = apply(&mut settings, &model, &Request::run("steam.install_steamvr"));
    assert_eq!(out.effects, vec![Effect::InstallSteamVr]);

    // Once SteamVR is installed and settings are healthy, neither action shows.
    model.steamvr_installed = true;
    model.settings_broken = false;
    model.settings_problem = None;
    let clean = pages(&settings, &model);
    assert!(page(&clean, MAC).find("settings.reset", None).is_none());
    assert!(page(&clean, &game_page(&program)).find("steam.install_steamvr", None).is_none());
}

#[test]
fn recording_page_exposes_capture_source_sync_and_crop_request() {
    let mut settings = Settings::default();
    let mut model = Model::default();
    let all = pages(&settings, &model);
    let rec = page(&all, RECORDING);
    assert_eq!(rec.find("capture_source", None).and_then(Item::value), Some("auto"));
    assert_eq!(rec.find("sync_headset_captures", None).and_then(Item::value), Some("off"));
    assert_eq!(rec.find("recording_microphone", None).and_then(Item::value), Some("off"));

    let out = apply(&mut settings, &model, &Request::set("capture_source", "mac"));
    assert_eq!((out.changed, out.restart), (true, false));
    assert_eq!(settings.capture_source, CaptureSource::HostDirect);
    assert_eq!(out.effects, vec![Effect::SetCaptureConfig(CaptureSource::HostDirect, false)]);

    let out = apply(&mut settings, &model, &Request::set("capture_source", "headset_screen_share"));
    assert_eq!(settings.capture_source, CaptureSource::HeadsetScreenShare);
    assert!(out.changed && !out.restart);
    assert!(apply(&mut settings, &model, &Request::set("capture_source", "invalid")).refused.is_some());

    let out = apply(&mut settings, &model, &Request::set("sync_headset_captures", "on"));
    assert!(out.changed && settings.sync_headset_captures);
    assert_eq!(out.effects, vec![Effect::SetCaptureConfig(CaptureSource::HeadsetScreenShare, true)]);

    model.media_sync_blocked = true;
    let warned = pages(&settings, &model);
    assert!(page(&warned, RECORDING).items.iter().any(|item| matches!(item, Item::Text { text, .. } if text.contains("Media read permission is blocked"))));

    let crop = apply(&mut settings, &model, &Request::run("recording.crop").of("1,0.1,0.2,0.8,0.9"));
    assert!(crop.refused.is_none());
    assert_eq!(crop.effects, vec![Effect::StartCropRecording { stream: 1, bounds_uv: [0.1, 0.2, 0.8, 0.9] }]);
    assert!(apply(&mut settings, &model, &Request::run("recording.crop").of("bad")).refused.is_some());
}

#[test]
fn stream_page_hides_hevc_only_controls_and_skips_restart_while_eac_is_active() {
    let mut settings = Settings { stream_codec: cranvr_common::codec::StreamCodec::Eac, ..Settings::default() };
    let disconnected = Model::default();
    let stream = page(&pages(&settings, &disconnected), STREAM).clone();
    assert!(stream.find("stream_codec", None).is_some());
    assert!(stream.find("mbps", None).is_none());
    assert!(stream.find("ten_bit", None).is_none());
    let out = apply(&mut settings, &disconnected, &Request::set("mbps", "250"));
    assert_eq!((out.changed, out.restart), (true, false));
    let out = apply(&mut settings, &disconnected, &Request::set("ten_bit", "on"));
    assert_eq!((out.changed, out.restart), (true, false));

    // Auto linked over USB 3 with negotiated EAC hides HEVC-only controls too.
    let auto = Settings::default();
    let eac_link = Model {
        headset: Some(crate::backend::Headset { codec: Some(cranvr_common::codec::StreamCodec::Eac), ..Default::default() }),
        ..Default::default()
    };
    let stream_auto_eac = page(&pages(&auto, &eac_link), STREAM).clone();
    assert!(stream_auto_eac.find("mbps", None).is_none());
    assert!(stream_auto_eac.find("ten_bit", None).is_none());

    // Wi-Fi fallback to HEVC exposes bitrate and 10-bit controls again even when codec is Eac.
    let hevc_link = Model {
        headset: Some(crate::backend::Headset { codec: Some(cranvr_common::codec::StreamCodec::Hevc), ..Default::default() }),
        ..Default::default()
    };
    let stream_hevc = page(&pages(&settings, &hevc_link), STREAM).clone();
    assert!(stream_hevc.find("mbps", None).is_some());
    assert!(stream_hevc.find("ten_bit", None).is_some());
    assert!(apply(&mut settings, &hevc_link, &Request::set("mbps", "300")).restart);
}

#[test]
fn desktop_page_hides_desktop_fps_and_skips_restart_while_desktop_is_off() {
    let model = Model::default();
    let mut settings = Settings { desktop: false, ..Settings::default() };
    let desktop = page(&pages(&settings, &model), DESKTOP).clone();
    assert!(desktop.find("desktop_fps", None).is_none());
    let out = apply(&mut settings, &model, &Request::set("desktop_fps", "60"));
    assert_eq!((out.changed, out.restart), (true, false));
}

#[test]
fn stream_page_tests_and_applies_extra_reaction_and_extra_clarity_presets() {
    let mut settings = Settings::default();
    let mut model = Model::default();
    let stream = page(&pages(&settings, &model), STREAM).clone();
    assert!(stream.find("stream.recommend.test", None).is_some());
    assert!(stream.find("stream.recommend.apply", Some("reaction")).is_none());
    assert!(stream.find("stream.recommend.apply", Some("clarity")).is_none());

    // Pressing test starts the background benchmark
    let out = apply(&mut settings, &model, &Request::run("stream.recommend.test"));
    assert_eq!(out.effects, vec![Effect::TestRecommendedSettings]);

    // Running a game refuses the benchmark until the game stops
    let busy_game = Model { game: Some("Game".into()), ..Default::default() };
    assert!(apply(&mut settings, &busy_game, &Request::run("stream.recommend.test")).refused.is_some());

    // Ready recommendation exposes both Extra reaction and Extra clarity buttons and measurements
    let rec = crate::recommend::Recommendation {
        reaction: crate::recommend::Preset {
            key: "reaction",
            title: "Extra reaction",
            settings: crate::recommend::RecommendedSettings {
                fps: 120,
                stream_codec: cranvr_common::codec::StreamCodec::Auto,
                foveation_level: FoveationLevel::High,
                mbps: 200,
                ten_bit: true,
                game_scale: 0.85,
                game_msaa_limit: 2,
            },
            summary: "120 Hz · Direct GPU · High foveation · 85% size · 2x MSAA".into(),
        },
        clarity: crate::recommend::Preset {
            key: "clarity",
            title: "Extra clarity",
            settings: crate::recommend::RecommendedSettings {
                fps: 120,
                stream_codec: cranvr_common::codec::StreamCodec::Auto,
                foveation_level: FoveationLevel::High,
                mbps: 300,
                ten_bit: true,
                game_scale: 1.0,
                game_msaa_limit: 0,
            },
            summary: "120 Hz · Direct GPU · High foveation · 100% size · Game MSAA".into(),
        },
        measurements: "Measured on test Mac.".into(),
    };
    model.recommend = crate::recommend::State::Ready(rec);
    let ready_page = page(&pages(&settings, &model), STREAM).clone();
    assert!(ready_page.find("stream.recommend.apply", Some("reaction")).is_some());
    assert!(ready_page.find("stream.recommend.apply", Some("clarity")).is_some());
    assert!(ready_page.items.iter().any(|item| matches!(item, Item::Text { text, .. } if text == "Measured on test Mac.")));

    // Applying Extra clarity updates every setting including game_scale and MSAA
    let out = apply(&mut settings, &model, &Request::run("stream.recommend.apply").of("clarity"));
    assert_eq!((out.changed, out.restart), (true, true));
    assert_eq!((settings.fps, settings.mbps, settings.ten_bit, settings.game_msaa_limit), (120, 300, true, 0));
    assert!((settings.game_scale - 1.0).abs() < 0.01);

    // Once Extra clarity is active, its Apply hides while Extra reaction remains available
    let active_page = page(&pages(&settings, &model), STREAM).clone();
    assert!(active_page.find("stream.recommend.apply", Some("clarity")).is_none());
    assert!(active_page.find("stream.recommend.apply", Some("reaction")).is_some());
    assert!(active_page.items.iter().any(|item| matches!(item, Item::Text { text, .. } if text == "Extra clarity settings are active.")));

    // Switching to Extra reaction while EAC is active updates game_scale live without restarting host
    let mut eac_model = model.clone();
    eac_model.headset = Some(crate::backend::Headset { codec: Some(cranvr_common::codec::StreamCodec::Eac), ..Default::default() });
    let out = apply(&mut settings, &eac_model, &Request::run("stream.recommend.apply").of("reaction"));
    assert_eq!((out.changed, out.restart), (true, false));
    assert_eq!(out.effects, vec![Effect::SyncGameSizes, Effect::TellGameScale(0.85)]);
    assert_eq!(settings.game_msaa_limit, 2);
}

#[test]
fn audio_output_switches_mac_muting_live_and_restarts_only_when_headset_audio_toggles() {
    use cranvr_common::audio::AudioOutput;
    let mut settings = Settings::default();
    let model = Model::default();

    // Sound page exposes all 4 routing choices.
    let sound = page(&pages(&settings, &model), SOUND).clone();
    let Some(Item::Choice(choice)) = sound.find("audio_output", None) else {
        panic!("expected audio_output choice on Sound page");
    };
    let values: Vec<&str> = choice.options.iter().map(|opt| opt.value.as_str()).collect();
    assert_eq!(values, ["headset_only", "both", "mac_only", "muted"]);
    assert_eq!(choice.value, "both");

    // Switching Both -> HeadsetOnly keeps headset audio on, so it applies live without restart.
    let out = apply(&mut settings, &model, &Request::set("audio_output", "headset_only"));
    assert_eq!((out.changed, out.restart), (true, false));
    assert_eq!(out.effects, vec![Effect::TellAudioOutput(AudioOutput::HeadsetOnly)]);
    assert_eq!(settings.audio_output, AudioOutput::HeadsetOnly);

    // Switching HeadsetOnly -> MacOnly turns headset audio off, so the host restarts cleanly.
    let out = apply(&mut settings, &model, &Request::set("audio_output", "mac_only"));
    assert_eq!((out.changed, out.restart), (true, true));
    assert!(out.effects.is_empty());
    assert_eq!(settings.audio_output, AudioOutput::MacOnly);

    // Switching MacOnly -> Muted keeps headset audio off, so Mac muting applies live without restart.
    let out = apply(&mut settings, &model, &Request::set("audio_output", "muted"));
    assert_eq!((out.changed, out.restart), (true, false));
    assert_eq!(out.effects, vec![Effect::TellAudioOutput(AudioOutput::Muted)]);
    assert_eq!(settings.audio_output, AudioOutput::Muted);
}

#[test]
fn edge_foveation_labels_explain_the_speed_vs_edge_detail_tradeoff() {
    let settings = Settings::default();
    let model = Model::default();
    let stream = page(&pages(&settings, &model), STREAM).clone();
    let Some(Item::Choice(choice)) = stream.find("foveation_level", None) else {
        panic!("expected foveation_level choice on Stream page");
    };
    assert_eq!(choice.label, "Edge foveation");
    let labels: Vec<&str> = choice.options.iter().map(|opt| opt.label.as_str()).collect();
    assert_eq!(labels, ["Off (uniform)", "Light (wide)", "Balanced", "Strong (fast)"]);
}
