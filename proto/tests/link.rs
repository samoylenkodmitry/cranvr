//! A session over real sockets on loopback: the handshake, datagrams both ways, media over UDP
//! and over TCP. The tests bind port 0, so they run beside other work. They wait up to ten
//! seconds for each message and assert nothing about speed.

mod common;

use common::{caps, host_identity, identity, meta, Rng};
use cranvr_proto::{
    fec::ParityController,
    link::{probe_host, ClientLink, ConnectObserver, HostLink, HostListener, Incoming, MediaMode, HANDSHAKE_TIMEOUT},
    media::{FrameReceiver, DEFAULT_SHARD_LEN},
    message::*,
    wire::{Codec, Error, Fov, Motion, Pose},
};
use std::{
    io::{Read, Write},
    net::TcpStream,
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(10);

fn wishes() -> HostWishes {
    HostWishes {
        eye_width: 2064,
        eye_width_unfoveated: 1248,
        refresh_hz: 120.0,
        bitrate_bps: 100_000_000,
        codecs: vec![Codec::Av1, Codec::Hevc],
        foveation: Some(cranvr_common::foveation::FoveationConfig::default().into()),
        full_range: true,
        slices: 1,
    }
}

/// Connects a client to a host on loopback and returns both ends.
fn session(mode: MediaMode, client_caps: ClientCaps) -> (HostLink, ClientLink) {
    let listener = HostListener::bind("127.0.0.1:0", host_identity()).unwrap();
    let addr = listener.local_addr().unwrap();
    let host = thread::spawn(move || {
        let pending = listener.accept().unwrap();
        let stream = negotiate(&wishes(), &pending.caps).unwrap();
        let shard = if mode == MediaMode::Udp { DEFAULT_SHARD_LEN } else { 60_000 };
        pending.accept(stream, mode, shard).unwrap()
    });
    let client = ClientLink::connect(addr, &client_caps, &identity(), None, WAIT).unwrap();
    (host.join().unwrap(), client)
}

#[test]
fn the_handshake_agrees_on_a_stream() {
    let (host, client) = session(MediaMode::Udp, caps());
    assert_eq!(client.welcome.session, host.session);
    let stream = &client.welcome.stream;
    assert_eq!(stream, &host.stream);
    // AV1 is first in the host's list, but the client does not decode it
    assert_eq!(stream.codec, Codec::Hevc);
    assert_eq!(stream.refresh_hz, 120.0);
    assert_eq!(stream.eye_size, [2064, 2208]);
    assert!(stream.foveation.is_some());
    assert!(matches!(client.welcome.media, MediaPlan::Udp { port } if port != 0));
    assert!(host.duplex.has_udp() && client.duplex.has_udp());
}

#[test]
fn control_messages_cross_in_both_directions() {
    let (host, client) = session(MediaMode::Udp, caps());
    let host = Arc::new(host);
    let client = Arc::new(client);
    let (to_host, host_inbox) = mpsc::channel();
    let (to_client, client_inbox) = mpsc::channel();
    {
        let host = Arc::clone(&host);
        thread::spawn(move || {
            host.duplex.read_tcp(|m| {
                if let Incoming::Control(m) = m {
                    to_host.send(m).unwrap();
                }
            })
        });
        let client = Arc::clone(&client);
        thread::spawn(move || {
            client.duplex.read_tcp(|m| {
                if let Incoming::Control(m) = m {
                    to_client.send(m).unwrap();
                }
            })
        });
    }
    client.duplex.send_control(&ClientMsg::RequestKeyFrame { stream: 0, frame: 17 }).unwrap();
    assert_eq!(host_inbox.recv_timeout(WAIT).unwrap(), ClientMsg::RequestKeyFrame { stream: 0, frame: 17 });
    let recenter = ClientMsg::Recenter(Recenter { change_time: 5_000_000, origin: Some(Pose { position: [0.5, 0.0, -0.25], ..Pose::IDENTITY }) });
    client.duplex.send_control(&recenter).unwrap();
    assert_eq!(host_inbox.recv_timeout(WAIT).unwrap(), recenter);
    let config = HostMsg::DecoderConfig { stream: 0, codec: Codec::Hevc, config: vec![0, 0, 0, 1, 0x40, 1, 2, 3] };
    host.duplex.send_control(&config).unwrap();
    assert_eq!(client_inbox.recv_timeout(WAIT).unwrap(), config);
    // Closing one side ends the read loop of the other
    host.duplex.close();
    client.duplex.send_control(&ClientMsg::Bye).ok();
    assert_eq!(client_inbox.recv_timeout(WAIT).err(), Some(mpsc::RecvTimeoutError::Disconnected));
}

#[test]
fn datagrams_cross_by_udp_in_both_directions() {
    let (host, client) = session(MediaMode::Udp, caps());
    let host = Arc::new(host);
    let client = Arc::new(client);
    let (to_host, host_inbox) = mpsc::channel();
    let (to_client, client_inbox) = mpsc::channel();
    let h = Arc::clone(&host);
    thread::spawn(move || {
        h.duplex.read_udp(|m| {
            if let Incoming::Datagram(d) = m {
                to_host.send(d).unwrap();
            }
        })
    });
    let c = Arc::clone(&client);
    thread::spawn(move || {
        c.duplex.read_udp(|m| {
            if let Incoming::Datagram(d) = m {
                to_client.send(d).unwrap();
            }
        })
    });
    // Every pose differs, so a swap of two fields on the wire shows
    let motion = |x: f32| Motion {
        pose: Pose { orientation: [0.0, 0.0, 0.0, 1.0], position: [x, 1.0, -0.5] },
        linear_velocity: [x, 0.5, 0.25],
        angular_velocity: [0.0, x, 0.125],
    };
    let tracking = Tracking {
        sample_time: 123_456_789,
        left_grip: Some(motion(-0.2)),
        right_grip: Some(motion(0.2)),
        left_aim: Some(motion(-0.3)),
        right_aim: None,
        ..Default::default()
    };
    // UDP may lose a datagram even on loopback when the machine is busy, so send until one comes
    let mut seen = None;
    for _ in 0..50 {
        client.duplex.send_datagram(&ClientDatagram::Tracking(tracking)).unwrap();
        if let Ok(d) = host_inbox.recv_timeout(Duration::from_millis(200)) {
            seen = Some(d);
            break;
        }
    }
    assert_eq!(seen, Some(ClientDatagram::Tracking(tracking)));
    let haptics = Haptics { hand: 1, duration_ns: 20_000_000, frequency: 160.0, amplitude: 0.5 };
    let mut seen = None;
    for _ in 0..50 {
        host.duplex.send_datagram(&HostDatagram::Haptics(haptics)).unwrap();
        if let Ok(d) = client_inbox.recv_timeout(Duration::from_millis(200)) {
            seen = Some(d);
            break;
        }
    }
    assert_eq!(seen, Some(HostDatagram::Haptics(haptics)));
    host.duplex.close();
    client.duplex.close();
}

#[test]
fn a_unit_crosses_by_udp_with_parity() {
    let (host, client) = session(MediaMode::Udp, caps());
    let client = Arc::new(client);
    let (to_test, inbox) = mpsc::channel();
    let c = Arc::clone(&client);
    thread::spawn(move || {
        let mut receiver = FrameReceiver::new();
        c.duplex.read_udp(|m| {
            if let Incoming::Media(packet) = m {
                if let Some(r) = receiver.push(packet, 1).unwrap() {
                    to_test.send((r.meta.clone(), r.payload().to_vec())).unwrap();
                }
            }
        })
    });
    let mut rng = Rng(4);
    let payload = rng.bytes(150_000);
    let mut m = meta(12);
    m.key = false;
    // Loopback UDP can drop packets under load. Parity covers a few. Send the frame again
    // when it did not arrive.
    let mut got = None;
    for _ in 0..20 {
        let stats = host.send_unit(&m, &payload, &ParityController::new(0.2, 0.5)).unwrap();
        assert!(stats.parity_packets > 0 && stats.data_packets > 100);
        if let Ok(r) = inbox.recv_timeout(Duration::from_millis(500)) {
            got = Some(r);
            break;
        }
    }
    let (meta_back, bytes) = got.expect("the unit arrived");
    assert_eq!(bytes, payload);
    assert_eq!(meta_back.frame, 12);
    assert_eq!(meta_back, m);
    host.duplex.close();
    client.duplex.close();
}

#[test]
fn hybrid_mode_carries_bulk_media_over_tcp_and_datagrams_over_udp() {
    let mut eac_caps = caps();
    eac_caps.cable = true;
    eac_caps.codecs = vec![Codec::Hevc, Codec::Eac];
    eac_caps.link_kbps = Some(5_120_000);
    let (host, client) = session(MediaMode::Hybrid, eac_caps);
    assert!(matches!(client.welcome.media, MediaPlan::Hybrid { port } if port != 0));
    assert!(host.duplex.has_udp() && client.duplex.has_udp());
    let host = Arc::new(host);
    let client = Arc::new(client);
    let (media_tx, media_rx) = mpsc::channel();
    let c_tcp = Arc::clone(&client);
    thread::spawn(move || {
        let mut receiver = FrameReceiver::new();
        c_tcp.duplex.read_tcp(|m| {
            if let Incoming::Media(packet) = m {
                if let Some(r) = receiver.push(packet, 1).unwrap() {
                    media_tx.send((r.meta.frame, r.payload().to_vec())).unwrap();
                }
            }
        })
    });
    let (dgram_tx, dgram_rx) = mpsc::channel();
    let c_udp = Arc::clone(&client);
    thread::spawn(move || {
        c_udp.duplex.read_udp(|m| {
            if let Incoming::Datagram(d) = m {
                dgram_tx.send(d).unwrap();
            }
        })
    });
    let payload = Rng(17).bytes(350_000);
    let stats = host.send_unit(&meta(9), &payload, &ParityController::new(0.5, 0.5)).unwrap();
    assert_eq!(stats.parity_packets, 0, "hybrid TCP bulk media must send zero parity");
    host.duplex.send_datagram(&HostDatagram::Pong(Pong { id: 42, ping_sent: 1, received: 2, sent: 3 })).unwrap();
    let (frame, got) = media_rx.recv_timeout(Duration::from_secs(5)).expect("media over TCP");
    assert_eq!((frame, got), (9, payload));
    let pong = dgram_rx.recv_timeout(Duration::from_secs(5)).expect("datagram over UDP");
    assert_eq!(pong, HostDatagram::Pong(Pong { id: 42, ping_sent: 1, received: 2, sent: 3 }));
    host.duplex.close();
    client.duplex.close();
}

#[test]
fn the_tcp_fallback_carries_everything_over_one_connection() {
    let mut tcp_caps = caps();
    tcp_caps.tcp_only = true;
    let (host, client) = session(MediaMode::Tcp, tcp_caps);
    assert_eq!(client.welcome.media, MediaPlan::Tcp);
    assert!(!host.duplex.has_udp() && !client.duplex.has_udp());
    let host = Arc::new(host);
    let client = Arc::new(client);
    let (to_test, inbox) = mpsc::channel();
    let c = Arc::clone(&client);
    thread::spawn(move || {
        let mut receiver = FrameReceiver::new();
        c.duplex.read_tcp(|m| match m {
            Incoming::Media(packet) => {
                if let Some(r) = receiver.push(packet, 1).unwrap() {
                    to_test.send(Ok((r.meta.frame, r.payload().to_vec()))).unwrap();
                }
            }
            Incoming::Datagram(d) => to_test.send(Err(d)).unwrap(),
            Incoming::Control(_) => {}
        })
    });
    let (to_host, host_inbox) = mpsc::channel();
    let h = Arc::clone(&host);
    thread::spawn(move || {
        h.duplex.read_tcp(|m| {
            if let Incoming::Datagram(d) = m {
                to_host.send(d).unwrap();
            }
        })
    });
    // Parity is useless on TCP, so the host sends none even when asked
    let payload = Rng(8).bytes(500_000);
    let stats = host.send_unit(&meta(3), &payload, &ParityController::new(0.5, 0.5)).unwrap();
    assert_eq!(stats.parity_packets, 0);
    assert!(stats.data_packets < 20, "large packets over TCP: {}", stats.data_packets);
    assert_eq!(inbox.recv_timeout(WAIT).unwrap().unwrap(), (3, payload));
    // Datagram messages travel through the same connection, in order
    let ping = Ping { id: 5, sent: 99 };
    client.duplex.send_datagram(&ClientDatagram::Ping(ping)).unwrap();
    assert_eq!(host_inbox.recv_timeout(WAIT).unwrap(), ClientDatagram::Ping(ping));
    host.duplex.send_datagram(&HostDatagram::Pong(Pong { id: 5, ping_sent: 99, received: 100, sent: 101 })).unwrap();
    assert!(matches!(inbox.recv_timeout(WAIT).unwrap(), Err(HostDatagram::Pong(p)) if p.id == 5));
}

#[test]
fn a_host_that_finds_no_common_codec_rejects() {
    let listener = HostListener::bind("127.0.0.1:0", host_identity()).unwrap();
    let addr = listener.local_addr().unwrap();
    let host = thread::spawn(move || {
        let pending = listener.accept().unwrap();
        let reason = negotiate(&wishes(), &pending.caps).unwrap_err();
        pending.reject(reason);
    });
    let mut only_h264 = caps();
    only_h264.codecs = vec![Codec::H264];
    let result = ClientLink::connect(addr, &only_h264, &identity(), None, WAIT);
    assert!(matches!(result, Err(Error::Rejected(RejectReason::NoCommonCodec))), "{:?}", result.err());
    host.join().unwrap();
}

/// A raw client that says it speaks `version`, against a host listener. Returns what the host
/// answered and what `accept` gave back.
fn raw_client_of_version(version: u16) -> (u16, Option<Error>) {
    let listener = HostListener::bind("127.0.0.1:0", host_identity()).unwrap();
    let addr = listener.local_addr().unwrap();
    let host = thread::spawn(move || listener.accept().err());
    let mut raw = TcpStream::connect(addr).unwrap();
    raw.write_all(&client_preamble(version)).unwrap();
    let mut answer = [0u8; HOST_PREAMBLE_LEN];
    raw.read_exact(&mut answer).unwrap();
    (parse_host_preamble(&answer).unwrap(), host.join().unwrap())
}

#[test]
fn a_client_of_another_version_is_refused_and_told_the_hosts_version() {
    let ours = cranvr_proto::PROTOCOL_VERSION;
    // A client of a higher and of a lower version: the host answers with its own version in both cases, and the
    // error names the side that must update
    for theirs in [ours + 1, ours - 1, 1] {
        let (answered, error) = raw_client_of_version(theirs);
        assert_eq!(answered, ours);
        match error {
            Some(error @ Error::Version { .. }) => {
                assert!(matches!(error, Error::Version { ours: o, theirs: t } if o == ours && t == theirs), "{error:?}");
                assert_eq!(error.peer_must_update(), Some(theirs < ours), "{error:?}");
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn a_host_of_another_version_is_refused_by_the_client_and_names_the_side_to_update() {
    let ours = cranvr_proto::PROTOCOL_VERSION;
    for theirs in [ours + 1, ours - 1] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let host = thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            let mut hello = [0u8; CLIENT_PREAMBLE_LEN];
            tcp.read_exact(&mut hello).unwrap();
            assert_eq!(parse_client_preamble(&hello).unwrap(), cranvr_proto::PROTOCOL_VERSION);
            // A host of another version may send a shorter preamble, as version 10 did, and closes
            tcp.write_all(&host_preamble(theirs, true)[..HOST_VERSION_LEN]).unwrap();
        });
        let error = ClientLink::connect(addr, &caps(), &identity(), None, WAIT).err().expect("a host of another version refuses");
        assert!(matches!(error, Error::Version { ours: o, theirs: t } if o == ours && t == theirs), "{error:?}");
        assert_eq!(error.peer_must_update(), Some(theirs < ours));
        host.join().unwrap();
    }
}

#[test]
fn a_stranger_on_the_port_is_refused() {
    let listener = HostListener::bind("127.0.0.1:0", host_identity()).unwrap();
    let addr = listener.local_addr().unwrap();
    let host = thread::spawn(move || listener.accept().err());
    let mut raw = TcpStream::connect(addr).unwrap();
    raw.write_all(b"GET / HT").unwrap();
    assert!(matches!(host.join().unwrap(), Some(Error::Malformed(_))));
}

#[test]
fn the_host_picks_the_nearest_rate_and_keeps_the_aspect() {
    let mut c = caps();
    c.refresh_rates = vec![72.0, 90.0];
    let stream = negotiate(&wishes(), &c).unwrap();
    assert_eq!(stream.refresh_hz, 90.0);
    c.refresh_rates = vec![144.0];
    assert_eq!(negotiate(&wishes(), &c).unwrap().refresh_hz, 144.0);
    c.refresh_rates = vec![];
    assert_eq!(negotiate(&wishes(), &c).unwrap_err(), RejectReason::NoCommonRefreshRate);
    let mut w = wishes();
    w.eye_width = 1000;
    assert_eq!(negotiate(&w, &caps()).unwrap().eye_size, [1000, 1070]);
    c = caps();
    c.foveation = false;
    let stream = negotiate(&wishes(), &c).unwrap();
    assert!(stream.foveation.is_none());
    // A client that takes no foveation gets the smaller eye of the host's own choice
    assert_eq!(stream.eye_size[0], 1248);
    // Unless the user chose a width, which holds for every client
    let mut w = wishes();
    w.eye_width_unfoveated = 0;
    assert_eq!(negotiate(&w, &c).unwrap().eye_size[0], 2064);
    // A host that wishes no foveation keeps its width for every client
    let mut w = wishes();
    w.foveation = None;
    assert_eq!(negotiate(&w, &c).unwrap().eye_size[0], 2064);
}

#[test]
fn a_foveated_stream_takes_the_clients_eye_size_when_the_host_has_no_width() {
    let mut w = wishes();
    w.eye_width = 0;
    w.eye_width_unfoveated = 1248;
    let mut c = caps();
    c.eye_size = [1680, 1760];
    let stream = negotiate(&w, &c).unwrap();
    assert_eq!(stream.eye_size, [1680, 1760]);
    assert!(stream.foveation.is_some());
    // A client that takes no foveation gets the host's own unfoveated width
    c.foveation = false;
    let stream = negotiate(&w, &c).unwrap();
    assert_eq!((stream.eye_size[0], stream.foveation.is_none()), (1248, true));
}

// The host centers the full-density region horizontally on straight ahead and vertically on the
// angular midpoint of the client's view.
#[test]
fn the_foveated_region_follows_the_clients_view() {
    let mut c = caps();
    let quest_3 = Fov { left: (-54f32).to_radians(), right: 40f32.to_radians(), up: 44f32.to_radians(), down: (-55f32).to_radians() };
    c.views.fov = [quest_3, Fov { left: -quest_3.right, right: -quest_3.left, ..quest_3 }];
    let shift = negotiate(&wishes(), &c).unwrap().foveation.unwrap().center_shift;
    // Straight ahead lies at 62.1 percent of the width from the outer edge; the -5.5 degree
    // vertical angular midpoint lies at 44.4 percent of the height from the top.
    let (c0x, c0y) = ((1.0 - 0.45) / 2.0, (1.0 - 0.4) / 2.0);
    assert!((0.5 + c0x * shift[0] - 0.621).abs() < 0.01 && (0.5 + c0y * shift[1] - 0.444).abs() < 0.01, "{shift:?}");
    // A view that is the same on every side keeps the region in the middle
    let even = Fov { left: -0.8, right: 0.8, up: 0.8, down: -0.8 };
    c.views.fov = [even, even];
    let shift = negotiate(&wishes(), &c).unwrap().foveation.unwrap().center_shift;
    assert!(shift[0].abs() < 1e-5 && shift[1].abs() < 1e-5, "{shift:?}");
}

/// An observer that tells the test what the client shows, and gives up when the test says so.
struct Watch {
    shown: mpsc::Sender<(u32, String)>,
    give_up: Arc<std::sync::atomic::AtomicBool>,
}

impl ConnectObserver for Watch {
    fn waiting(&mut self, code: u32, host_name: &str) {
        self.shown.send((code, host_name.to_owned())).unwrap();
    }

    fn cancelled(&self) -> bool {
        self.give_up.load(std::sync::atomic::Ordering::Relaxed)
    }
}

fn watch() -> (Watch, mpsc::Receiver<(u32, String)>, Arc<std::sync::atomic::AtomicBool>) {
    let (shown, seen) = mpsc::channel();
    let give_up = Arc::new(std::sync::atomic::AtomicBool::new(false));
    (Watch { shown, give_up: Arc::clone(&give_up) }, seen, give_up)
}

#[test]
fn a_host_holds_an_unknown_client_and_both_sides_show_the_same_code_until_the_user_allows_it() {
    let listener = HostListener::bind("127.0.0.1:0", host_identity()).unwrap();
    let addr = listener.local_addr().unwrap();
    let (user_says, user) = mpsc::channel::<bool>();
    let host = thread::spawn(move || {
        let mut pending = listener.accept().unwrap();
        let code = pending.hold_for_approval("Test Mac").unwrap();
        let allowed = user.recv_timeout(WAIT).unwrap();
        assert!(allowed);
        let stream = negotiate(&wishes(), &pending.caps).unwrap();
        (code, pending.client_key, pending.accept(stream, MediaMode::Udp, DEFAULT_SHARD_LEN).unwrap())
    });
    let (mut observer, seen, _) = watch();
    let client = thread::spawn(move || ClientLink::connect_with(addr, &caps(), &identity(), None, WAIT, &mut observer));
    // The client shows a code while the host waits for its user
    let (client_code, host_name) = seen.recv_timeout(WAIT).unwrap();
    assert_eq!(host_name, "Test Mac");
    assert!(client_code < 1_000_000);
    // The user allows the client on the host
    user_says.send(true).unwrap();
    let (host_code, key, link) = host.join().unwrap();
    assert_eq!(host_code, client_code, "the user compares these two");
    assert_eq!(key, identity().public_key());
    let client = client.join().unwrap().unwrap();
    assert_eq!(client.welcome.session, link.session);
    assert!(client.duplex.has_udp() && link.duplex.has_udp());
}

#[test]
fn a_denied_client_hears_that_the_user_said_no() {
    for reason in [RejectReason::Denied, RejectReason::NoAnswer] {
        let listener = HostListener::bind("127.0.0.1:0", host_identity()).unwrap();
        let addr = listener.local_addr().unwrap();
        let sent = reason.clone();
        let host = thread::spawn(move || {
            let mut pending = listener.accept().unwrap();
            pending.hold_for_approval("Test Mac").unwrap();
            pending.reject(sent);
        });
        let (mut observer, _seen, _give_up) = watch();
        let result = ClientLink::connect_with(addr, &caps(), &identity(), None, WAIT, &mut observer);
        assert!(matches!(&result, Err(Error::Rejected(got)) if *got == reason), "{:?}", result.err());
        host.join().unwrap();
    }
}

#[test]
fn a_client_that_gives_up_while_it_waits_is_noticed_by_the_host() {
    let listener = HostListener::bind("127.0.0.1:0", host_identity()).unwrap();
    let addr = listener.local_addr().unwrap();
    let host = thread::spawn(move || {
        let mut pending = listener.accept().unwrap();
        pending.hold_for_approval("Test Mac").unwrap();
        // The host looks as often as the app does while it shows its card
        let started = std::time::Instant::now();
        let before = pending.client_left();
        while !pending.client_left() && started.elapsed() < WAIT {
            thread::sleep(Duration::from_millis(20));
        }
        (before, started.elapsed() < WAIT)
    });
    let (mut observer, seen, give_up) = watch();
    let client = thread::spawn(move || ClientLink::connect_with(addr, &caps(), &identity(), None, WAIT, &mut observer));
    seen.recv_timeout(WAIT).unwrap();
    give_up.store(true, std::sync::atomic::Ordering::Relaxed);
    let result = client.join().unwrap();
    assert!(matches!(result, Err(Error::Closed)), "{:?}", result.err());
    let (before, noticed) = host.join().unwrap();
    assert!(!before, "a client that waits has not left");
    assert!(noticed, "the host saw the client go");
}

// A probe learns the host's key without saying who it is. The host sees a client that leaves before
// its key, and it serves the next client as before.
#[test]
fn a_probe_learns_the_hosts_key_and_the_host_serves_the_next_client() {
    let listener = HostListener::bind("127.0.0.1:0", host_identity()).unwrap();
    let addr = listener.local_addr().unwrap();
    let key = listener.public_key();
    let host = thread::spawn(move || {
        let probe_error = listener.accept().err();
        let pending = listener.accept().unwrap();
        (probe_error, pending.caps.name)
    });
    let probe = probe_host(addr, WAIT).unwrap();
    assert_eq!(probe.key, Some(key));
    assert_eq!(probe.version, cranvr_proto::PROTOCOL_VERSION);
    let _client = thread::spawn(move || ClientLink::connect(addr, &caps(), &identity(), None, Duration::from_secs(1)));
    let (probe_error, name) = host.join().unwrap();
    assert!(matches!(probe_error, Some(Error::Closed)), "the host sees the probe leave: {probe_error:?}");
    assert_eq!(name, caps().name);
}

// The host's user chooses Wi-Fi with a switch that the listener shares. Each later connection
// tells it in the host's preamble, so a probe over the cable sees it with the host's key: the
// headset finds the same Mac on Wi-Fi by that key. A change of the switch counts from the next
// connection, and a client still gets its session from the host that ignores the switch.
#[test]
fn a_probe_sees_the_hosts_choice_of_the_cable_with_its_key() {
    let switch = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let listener = HostListener::bind("127.0.0.1:0", host_identity()).unwrap().share_cable_switch(Arc::clone(&switch));
    let addr = listener.local_addr().unwrap();
    let key = listener.public_key();
    let host = thread::spawn(move || {
        for _ in 0..2 {
            assert!(listener.accept().is_err(), "a probe leaves before its key");
        }
        listener.accept().map(|pending| pending.caps.name)
    });
    let off = probe_host(addr, WAIT).unwrap();
    assert_eq!((off.key, off.cable), (Some(key), false));
    switch.store(true, std::sync::atomic::Ordering::Relaxed);
    let on = probe_host(addr, WAIT).unwrap();
    assert_eq!((on.key, on.cable), (Some(key), true));
    let _client = thread::spawn(move || ClientLink::connect(addr, &caps(), &identity(), None, Duration::from_secs(1)));
    assert_eq!(host.join().unwrap().unwrap(), caps().name);
    // A listener without a shared switch takes the cable
    let plain = HostListener::bind("127.0.0.1:0", host_identity()).unwrap();
    let addr = plain.local_addr().unwrap();
    let host = thread::spawn(move || plain.accept().err());
    assert!(probe_host(addr, WAIT).unwrap().cable);
    host.join().unwrap();
}

// A host of another protocol version ends the exchange after the versions. The probe returns its version.
#[test]
fn a_probe_of_a_host_of_another_version_gets_its_version_and_no_key() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let host = thread::spawn(move || {
        let (mut tcp, _) = listener.accept().unwrap();
        let mut hello = [0u8; CLIENT_PREAMBLE_LEN];
        tcp.read_exact(&mut hello).unwrap();
        tcp.write_all(&host_preamble(cranvr_proto::PROTOCOL_VERSION + 1, true)[..HOST_VERSION_LEN]).unwrap();
    });
    let probe = probe_host(addr, WAIT).unwrap();
    assert_eq!((probe.version, probe.key, probe.cable), (cranvr_proto::PROTOCOL_VERSION + 1, None, true));
    host.join().unwrap();
}

// Behind `adb reverse` the headset's own end of the cable accepts every connection. When no host
// runs on the Mac it closes the connection at once. A probe must tell this from a host.
#[test]
fn a_probe_of_a_port_that_accepts_and_says_nothing_fails() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let closer = thread::spawn(move || drop(listener.accept().unwrap()));
    let closed = probe_host(addr, WAIT);
    assert!(matches!(closed, Err(Error::Closed)), "{closed:?}");
    closer.join().unwrap();
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = silent.local_addr().unwrap();
    let quiet = thread::spawn(move || {
        let held = silent.accept().unwrap();
        thread::sleep(Duration::from_millis(600));
        drop(held);
    });
    let timed_out = probe_host(addr, Duration::from_millis(200));
    assert!(matches!(timed_out, Err(Error::Timeout)), "{timed_out:?}");
    quiet.join().unwrap();
    // Nothing listens at all
    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    assert!(probe_host(unused, Duration::from_millis(200)).is_err());
}

// The headset's USB network has link-local addresses only. The host's IPv6 listener takes the
// connection, and the media's UDP socket of each side keeps the link as its scope. macOS's loopback
// has the link-local address fe80::1 on interface 1.
#[cfg(target_os = "macos")]
#[test]
fn a_session_over_a_link_local_address_carries_udp_media() {
    use std::net::{Ipv6Addr, SocketAddrV6};
    let listener = HostListener::bind_ipv6(0, host_identity()).unwrap();
    let port = listener.local_addr().unwrap().port();
    let host = thread::spawn(move || {
        let pending = listener.accept().unwrap();
        let stream = negotiate(&wishes(), &pending.caps).unwrap();
        (pending.peer, pending.accept(stream, MediaMode::Udp, DEFAULT_SHARD_LEN).unwrap())
    });
    let address = SocketAddrV6::new(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1), port, 0, 1);
    let client = ClientLink::connect(address.into(), &caps(), &identity(), None, WAIT).unwrap();
    let (peer, host) = host.join().unwrap();
    assert!(matches!(peer, std::net::SocketAddr::V6(peer) if peer.scope_id() == 1), "{peer}");
    assert!(host.duplex.has_udp() && client.duplex.has_udp());
    let client = Arc::new(client);
    let (to_test, inbox) = mpsc::channel();
    let c = Arc::clone(&client);
    thread::spawn(move || {
        let mut receiver = FrameReceiver::new();
        c.duplex.read_udp(|m| {
            if let Incoming::Media(packet) = m {
                if let Some(r) = receiver.push(packet, 1).unwrap() {
                    to_test.send((r.meta.frame, r.payload().to_vec())).unwrap();
                }
            }
        })
    });
    let payload = Rng(4).bytes(40_000);
    host.send_unit(&meta(7), &payload, &ParityController::new(0.0, 0.0)).unwrap();
    assert_eq!(inbox.recv_timeout(WAIT).unwrap(), (7, payload));
    host.duplex.close();
    client.duplex.close();
}

// A client that sends a byte now and then waits less than the timeout of each read. The whole
// handshake still ends at one deadline, so such a client holds no thread of the host for long.
#[test]
fn a_client_that_trickles_its_preamble_is_cut_at_the_handshake_deadline() {
    let listener = HostListener::bind("127.0.0.1:0", host_identity()).unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let mut tcp = TcpStream::connect(addr).unwrap();
        // Six bytes 2 s apart: without the deadline the preamble alone would take 10 s
        for byte in client_preamble(cranvr_proto::PROTOCOL_VERSION) {
            if tcp.write_all(&[byte]).is_err() {
                break;
            }
            thread::sleep(Duration::from_secs(2));
        }
    });
    let started = Instant::now();
    let cut = listener.accept();
    let took = started.elapsed();
    assert!(cut.is_err());
    assert!(took >= HANDSHAKE_TIMEOUT && took < HANDSHAKE_TIMEOUT + Duration::from_millis(500), "the handshake ended after {took:?}");
}

#[test]
fn client_capture_commands_and_file_chunks_round_trip_over_sealed_tcp() {
    use cranvr_proto::message::{CaptureKind, CaptureOrigin, ClientCaptureCommand, ClientCaptureEvent, ClientMsg, HostMsg};

    let listener = HostListener::bind("127.0.0.1:0", host_identity()).unwrap();
    let addr = listener.local_addr().unwrap();
    let host = thread::spawn(move || {
        let pending = listener.accept().unwrap();
        assert!(pending.caps.screen_capture && pending.caps.media_sync);
        let stream = negotiate(&wishes(), &pending.caps).unwrap();
        pending.accept(stream, MediaMode::Tcp, DEFAULT_SHARD_LEN).unwrap()
    });
    let mut client_caps = caps();
    client_caps.screen_capture = true;
    client_caps.media_sync = true;
    let client = Arc::new(ClientLink::connect(addr, &client_caps, &identity(), None, WAIT).unwrap());
    let host = Arc::new(host.join().unwrap());

    let (client_tx, client_rx) = mpsc::channel();
    let c = Arc::clone(&client);
    thread::spawn(move || {
        let _ = c.duplex.read_tcp(|m| {
            if let Incoming::Control(msg) = m {
                let _ = client_tx.send(msg);
            }
        });
    });
    let (host_tx, host_rx) = mpsc::channel();
    let h = Arc::clone(&host);
    thread::spawn(move || {
        let _ = h.duplex.read_tcp(|m| {
            if let Incoming::Control(msg) = m {
                let _ = host_tx.send(msg);
            }
        });
    });

    let cmd = HostMsg::ClientCapture(ClientCaptureCommand::StartVideo {
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_bps: 12_000_000,
    });
    host.duplex.send_control(&cmd).unwrap();
    assert_eq!(client_rx.recv_timeout(WAIT).unwrap(), cmd);

    let events = [
        ClientMsg::ClientCapture(ClientCaptureEvent::State { recording: true, capturing: false, finalizing: false }),
        ClientMsg::ClientCapture(ClientCaptureEvent::SyncStatus { enabled: true, permitted: true, blocked: false }),
        ClientMsg::ClientCapture(ClientCaptureEvent::FileStart {
            transfer_id: 7,
            kind: CaptureKind::Video,
            origin: CaptureOrigin::ScreenShare,
            name: "quest-rec.mp4".into(),
            total_bytes: 5,
            started_at_client_ns: 42,
        }),
        ClientMsg::ClientCapture(ClientCaptureEvent::FileChunk { transfer_id: 7, data: b"hello".to_vec() }),
        ClientMsg::ClientCapture(ClientCaptureEvent::FileEnd { transfer_id: 7 }),
    ];
    for ev in &events {
        client.duplex.send_control(ev).unwrap();
        assert_eq!(&host_rx.recv_timeout(WAIT).unwrap(), ev);
    }

    host.duplex.close();
    client.duplex.close();
}
