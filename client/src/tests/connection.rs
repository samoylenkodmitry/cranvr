use super::*;
use cranvr_proto::{
    identity::Identity,
    link::{HostLink, HostListener, MediaMode},
    message::{negotiate, GameScreen, Haptics as Pulse, HostWishes},
};

/// Serializes session tests that share the process-wide `displays()` state.
static SESSION_TEST_LOCK: Mutex<()> = Mutex::new(());

fn loopback_pair() -> (HostLink, Arc<ClientLink>) {
    let listener = HostListener::bind("127.0.0.1:0", Identity::from_seed([11; 32])).unwrap();
    let addr = listener.local_addr().unwrap();
    let host_thread = thread::spawn(move || {
        let pending = listener.accept().unwrap();
        let wishes = HostWishes {
            eye_width: 1248,
            eye_width_unfoveated: 0,
            refresh_hz: 120.0,
            bitrate_bps: 100_000_000,
            codecs: vec![Codec::Hevc],
            foveation: None,
            full_range: true,
            slices: 1,
        };
        let stream = negotiate(&wishes, &pending.caps).unwrap();
        pending.accept(stream, MediaMode::Tcp, 60_000).unwrap()
    });
    let caps = ClientCaps {
        name: "test".into(),
        eye_size: [1680, 1760],
        views: tracking::placeholder_views(),
        refresh_rates: vec![120.0],
        codecs: vec![Codec::Hevc],
        decoders: 1,
        foveation: false,
        tcp_only: true,
        cable: true,
        microphone: false,
        screen_capture: false,
        media_sync: false,
        flip_eye_y: false,
        link_kbps: None,
    };
    let client = ClientLink::connect(addr, &caps, &Identity::from_seed([12; 32]), None, Duration::from_secs(5)).unwrap();
    let host = host_thread.join().unwrap();
    (host, Arc::new(client))
}

#[test]
fn a_pulse_becomes_a_vibration_of_the_same_hand() {
    let (hand, vibration) = pulse_command(&Pulse { hand: 1, duration_ns: 40_000_000, frequency: 160.0, amplitude: 0.5 });
    let vibration = vibration.expect("positive pulse vibrates");
    assert_eq!(hand, Hand::Right);
    assert_eq!((vibration.amplitude(), vibration.frequency(), vibration.duration()), (0.5, Some(160.0), Duration::from_millis(40)));
    let (hand, vibration) = pulse_command(&Pulse { hand: 0, duration_ns: 0, frequency: 0.0, amplitude: 3.0 });
    let vibration = vibration.expect("clamped positive pulse vibrates");
    // A pulse with no length is a click, a frequency of 0 leaves the choice to the controller,
    // and a strength beyond 1 is the strongest
    assert_eq!((vibration.duration(), vibration.frequency(), vibration.amplitude()), (MIN_PULSE, None, 1.0));
    assert_eq!(hand, Hand::Left);
    assert_eq!(pulse_command(&Pulse { hand: 1, duration_ns: 10_000_000, frequency: 0.0, amplitude: 0.0 }), (Hand::Right, None));
    assert_eq!(pulse_command(&Pulse { hand: 0, duration_ns: 10_000_000, frequency: 0.0, amplitude: f32::NAN }), (Hand::Left, None));
}

#[test]
fn a_failure_says_which_side_to_update() {
    let host = SocketAddr::from(([192, 168, 1, 20], 9950)).to_string();
    // A Mac with a lower version
    let old_mac = failure_text(&Error::Version { ours: 8, theirs: 7 }, &host);
    assert!(old_mac.ends_with("Update cranvr on the Mac."), "{old_mac}");
    // A newer Mac
    let new_mac = failure_text(&Error::Version { ours: 8, theirs: 9 }, &host);
    assert!(new_mac.ends_with("Update the cranvr app on the headset."), "{new_mac}");
}

#[test]
fn a_refusal_tells_the_user_what_to_press() {
    let host = SocketAddr::from(([192, 168, 1, 20], 9950)).to_string();
    assert_eq!(failure_text(&Error::Rejected(RejectReason::Denied), &host), "The Mac denied this headset. Press the Mac to ask again.");
    assert_eq!(failure_text(&Error::Rejected(RejectReason::NoAnswer), &host), "Nobody answered on the Mac. Press the Mac to ask again.");
    assert!(failure_text(&Error::Timeout, &host).contains("Is cranvr open on the Mac?"));
    assert!(failure_text(&Error::HostKeyChanged, &host).contains("Forget host key"));
}

#[test]
fn usb_network_hosts_pin_by_fingerprint_without_colliding_on_the_shared_cable_slot() {
    use cranvr_proto::identity::{fingerprint, Identity};

    let _prefs_guard = crate::settings::PREFS_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cranpose::set_platform_preferences(Arc::new(cranpose::MemoryPreferences::default()));

    let mac_key = Identity::from_seed([1; 32]).public_key();
    let mac_fp = fingerprint(&mac_key);
    let cranos_key = Identity::from_seed([2; 32]).public_key();
    let cranos_fp = fingerprint(&cranos_key);
    let third_key = Identity::from_seed([3; 32]).public_key();
    let third_fp = fingerprint(&third_key);

    // Simulate a legacy Mac pairing that wrote both the shared usb-network:9950 slot and its fingerprint.
    let shared_usb_name = crate::usb_network::host_name(9950);
    crate::settings::remember_host_key(&shared_usb_name, &mac_key);
    // Simulate a second paired host (CranOS) stored only by fingerprint on USB network.
    crate::settings::remember_host_fingerprint(&cranos_key);

    let usb_addr: SocketAddr = "[fe80::1%17]:9950".parse().unwrap();
    // Both paired USB hosts resolve their own pinned key independently.
    assert_eq!(pinned_host_key(usb_addr, true, &shared_usb_name, Some(mac_fp)), Some(mac_key));
    assert_eq!(pinned_host_key(usb_addr, true, &shared_usb_name, Some(cranos_fp)), Some(cranos_key));
    // An unpaired third USB host must not collide with Mac's legacy usb-network:9950 key.
    assert_eq!(pinned_host_key(usb_addr, true, &shared_usb_name, Some(third_fp)), None);
    // Loopback connections skip pinning.
    let loopback_addr: SocketAddr = "127.0.0.1:9950".parse().unwrap();
    assert_eq!(pinned_host_key(loopback_addr, false, "127.0.0.1:9950", Some(mac_fp)), None);

    // LAN hosts still fall back to the address entry when a different key answers at the same IP.
    let lan_addr: SocketAddr = "192.168.1.20:9950".parse().unwrap();
    let lan_name = host_name("192.168.1.20:9950");
    crate::settings::remember_host_key(&lan_name, &mac_key);
    assert_eq!(pinned_host_key(lan_addr, false, &lan_name, Some(third_fp)), Some(mac_key));

    // Forgetting a LAN address leaves the legacy shared USB slot untouched.
    let hub = Hub::new();
    assert!(hub.forget_host_key("192.168.1.20:9950", false));
    assert_eq!(crate::settings::host_key(&shared_usb_name), Some(mac_key));

    // Re-seed Mac's fingerprint and verify forgetting 127.0.0.1:9950 clears the legacy shared slot
    // without wiping either host's fingerprint entry.
    crate::settings::remember_host_fingerprint(&mac_key);
    assert!(hub.forget_host_key("127.0.0.1:9950", false));
    assert_eq!(crate::settings::host_key(&shared_usb_name), None);
    assert_eq!(crate::settings::host_key_by_fingerprint(&mac_fp), Some(mac_key));
    assert_eq!(crate::settings::host_key_by_fingerprint(&cranos_fp), Some(cranos_key));

    cranpose::clear_platform_preferences();
}

#[test]
fn a_silent_host_ends_the_session_and_returns_the_backdrop_to_the_room() {
    let _guard = SESSION_TEST_LOCK.lock().unwrap();
    let (host, client) = loopback_pair();
    let hub: &'static Hub = Box::leak(Box::new(Hub::new()));
    hub.activate_for_test(1);
    let stop = Arc::new(AtomicBool::new(false));
    let session_stop = Arc::clone(&stop);
    let session_link = Arc::clone(&client);
    let handle = thread::spawn(move || {
        session_with_silence(hub, 1, &session_link, Device::Window, tracking::placeholder_views(), &session_stop, Duration::from_millis(250))
    });

    // The host reports a running game and a game loading screen, then stops sending packets while
    // keeping its TCP socket open (as when the headset misses the host's FIN).
    host.duplex.send_control(&HostMsg::Menu(r#"{"pages":[],"controls":{}}"#.into())).unwrap();
    host.duplex.send_control(&HostMsg::MenuStatus(r#"{"game":"Game.exe"}"#.into())).unwrap();
    host.duplex.send_control(&HostMsg::GameRuns(true)).unwrap();
    host.duplex
        .send_control(&HostMsg::GameScreen(Some(GameScreen {
            loading: Some("Loading".into()),
            lines: Vec::new(),
            message: None,
            facing_deg: None,
        })))
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !(hub.backdrop().game_runs && hub.game_screen().is_some()) {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(hub.backdrop().game_runs, "the backdrop enters game mode while the game runs");
    assert!(!hub.backdrop().shows_room(true));
    assert!(hub.game_screen().is_some());

    let started = Instant::now();
    let reason = handle.join().unwrap();
    assert!(matches!(reason, Error::Timeout), "expected timeout on silent host, got {reason:?}");
    assert!(started.elapsed() < Duration::from_secs(2), "session did not time out promptly: {:?}", started.elapsed());
    assert!(!hub.backdrop().game_runs, "a timed-out session leaves game mode");
    assert!(hub.backdrop().shows_room(true), "a timed-out session restores passthrough");
    assert!(hub.console().menu.is_none(), "a timed-out session clears the stale host menu");
    assert!(hub.game_screen().is_none(), "a timed-out session clears the stale game screen");
    drop(host);
}

#[test]
fn a_hidden_session_survives_host_silence_and_gets_a_fresh_window_on_resume() {
    use std::sync::atomic::AtomicU8;
    let _guard = SESSION_TEST_LOCK.lock().unwrap();
    let (host, client) = loopback_pair();
    let hub: &'static Hub = Box::leak(Box::new(Hub::new()));
    hub.activate_for_test(1);
    let stop = Arc::new(AtomicBool::new(false));
    // 0 = Focused, 1 = Visible, 2 = Hidden
    let focus_code = Arc::new(AtomicU8::new(2));
    let session_stop = Arc::clone(&stop);
    let session_link = Arc::clone(&client);
    let session_focus = Arc::clone(&focus_code);
    let handle = thread::spawn(move || {
        let focus_now = move || match session_focus.load(Ordering::Relaxed) {
            1 => cranvr_proto::message::Focus::Visible,
            2 => cranvr_proto::message::Focus::Hidden,
            _ => cranvr_proto::message::Focus::Focused,
        };
        session_with(
            hub,
            1,
            &session_link,
            Device::Window,
            tracking::placeholder_views(),
            &session_stop,
            SessionConfig { silence: Duration::from_millis(200), focus_now: &focus_now },
        )
    });

    // Stay Hidden past the 200 ms focused silence window while the host sends nothing
    thread::sleep(Duration::from_millis(450));
    assert!(!stop.load(Ordering::Relaxed), "a hidden session must not time out while Hidden");

    // Return to Focused: upkeep grants a fresh 200 ms grace window, and a host pong keeps the session alive
    focus_code.store(0, Ordering::Relaxed);
    thread::sleep(Duration::from_millis(60));
    host.duplex.send_datagram(&HostDatagram::Pong(Pong { id: 0, ping_sent: 1, received: 2, sent: 3 })).unwrap();
    thread::sleep(Duration::from_millis(80));
    assert!(!stop.load(Ordering::Relaxed), "session should stay alive when the host answers after resume");

    // If the host then stays silent while Focused, the session times out normally
    let reason = handle.join().unwrap();
    assert!(matches!(reason, Error::Timeout), "expected timeout once Focused host stays silent, got {reason:?}");
    drop(host);
}

#[test]
fn a_closed_link_clears_the_game_state_and_returns_the_backdrop_to_the_room() {
    let _guard = SESSION_TEST_LOCK.lock().unwrap();
    let (host, client) = loopback_pair();
    let hub: &'static Hub = Box::leak(Box::new(Hub::new()));
    hub.activate_for_test(1);
    let stop = Arc::new(AtomicBool::new(false));
    let session_stop = Arc::clone(&stop);
    let session_link = Arc::clone(&client);
    let handle = thread::spawn(move || {
        session_with_silence(hub, 1, &session_link, Device::Window, tracking::placeholder_views(), &session_stop, Duration::from_secs(5))
    });

    // Only the menu status reports the game here (no HostMsg::GameRuns), so the console's menu is
    // what keeps `backdrop().game_runs` true until the link closes.
    host.duplex.send_control(&HostMsg::Menu(r#"{"pages":[],"controls":{}}"#.into())).unwrap();
    host.duplex.send_control(&HostMsg::MenuStatus(r#"{"game":"Game.exe"}"#.into())).unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !hub.backdrop().game_runs {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(hub.backdrop().game_runs);

    host.duplex.close();
    let reason = handle.join().unwrap();
    assert!(matches!(reason, Error::Closed), "expected closed link, got {reason:?}");
    assert!(!hub.backdrop().game_runs, "a closed session leaves game mode");
    assert!(hub.backdrop().shows_room(true), "a closed session restores passthrough");
    assert!(hub.console().menu.is_none(), "a closed session clears the host menu");
}

/// The whole way of a new headset to a Mac, against a real host process on this machine: the
/// search finds the host, a press connects, the headset waits with a code, the host's user
/// allows it and frames arrive. The window is not a headset, so nothing decodes, but the frames
/// reach the client whole. It needs a built host (`CRANVR_HOST_BIN`, else `target/debug`) and an
/// address of this Mac on a network, because the host asks about no client on loopback.
///
/// `cargo test --manifest-path client/Cargo.toml -- --ignored finds_a_host`
#[test]
#[ignore = "starts a host process on port 9962"]
fn a_new_headset_finds_a_host_process_waits_for_the_user_and_gets_frames() {
    use crate::hub::hub;
    use cranvr_proto::discovery::{broadcast_targets, find, DEFAULT_PORT};
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    const PORT: u16 = 9962;
    cranpose::set_platform_preferences(Arc::new(cranpose::MemoryPreferences::default()));
    let host_bin = std::env::var_os("CRANVR_HOST_BIN")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/debug/cranvr-host"));
    let dir = std::env::temp_dir().join(format!("cranvr-find-mac-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut host = Command::new(&host_bin)
        .args(["--native-port", &PORT.to_string(), "--status", "--fps", "60", "--audio-output", "mac_only", "--config-dir"])
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start {}: {e}", host_bin.display()));
    let (lines, status) = mpsc::channel();
    let stdout = host.stdout.take().unwrap();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(json) = line.strip_prefix("@cranvr ").and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok()) {
                lines.send(json).ok();
            }
        }
    });
    let cleanup_dir = dir.clone();
    let finish = |host: &mut std::process::Child| {
        hub().disconnect();
        host.kill().ok();
        host.wait().ok();
        std::fs::remove_dir_all(&cleanup_dir).ok();
    };

    // The search: the Mac answers on its LAN address. A query to this machine would give loopback.
    let found = (0..5)
        .find_map(|_| {
            find(broadcast_targets(DEFAULT_PORT), Duration::from_secs(1))
                .unwrap()
                .into_iter()
                .find(|host| host.answer.port == PORT && !host.from.ip().is_loopback())
        })
        .expect("a host on port 9962 answers the search from a network address of this Mac");
    assert!(!found.answer.name.is_empty());
    assert_eq!(found.answer.version, cranvr_proto::PROTOCOL_VERSION);

    // The press
    hub().connect(found.socket_addr().to_string(), Some(found.answer.fingerprint), MediaChoice::Auto);
    let wait_for = |what: &str, done: &mut dyn FnMut() -> bool| {
        for _ in 0..400 {
            if done() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("{what} did not happen: {:?}", hub().snapshot().state);
    };
    let mut shown = String::new();
    wait_for("the wait for the Mac", &mut || match hub().snapshot().state {
        LinkState::Waiting { code, .. } => {
            shown = code;
            true
        }
        _ => false,
    });
    // The host lists the same code with the headset's key
    let request = loop {
        let line = status.recv_timeout(Duration::from_secs(10)).expect("a status line");
        if let Some(request) = line["pending"].as_array().and_then(|list| list.first()).cloned() {
            break request;
        }
    };
    assert_eq!(request["code"].as_str(), Some(shown.as_str()), "the host and the headset show one code");
    assert_eq!(request["key"].as_str().map(str::len), Some(64));

    // The user presses Allow
    let key = request["key"].as_str().unwrap().to_owned();
    writeln!(host.stdin.as_mut().unwrap(), "allow {key}").unwrap();
    wait_for("the stream", &mut || hub().snapshot().state == LinkState::Streaming);
    let mut best = 0.0f32;
    wait_for("frames", &mut || {
        best = best.max(hub().snapshot().stats.received_fps);
        best > 10.0
    });
    println!("frames received: {best:.1} a second");
    finish(&mut host);
}
