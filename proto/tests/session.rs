mod common;

use cranvr_proto::{
    discovery::{Answer, Query, QUERY_LEN},
    fec::ParityController,
    identity::{fingerprint, Identity},
    media::{FrameMeta, FrameReceiver, DEFAULT_SHARD_LEN},
    message::{
        client_preamble, host_takes_cable, parse_host_preamble, ClientDatagram, ClientMsg,
        HostDatagram, HostMsg, Pong, StreamParams, DESKTOP_STREAM, HOST_PREAMBLE_LEN,
    },
    secure::{
        approval_code, derive, sign_as_client, transcript_hash, verify_host, Ephemeral, HostHello,
        Role,
    },
    session::{HostSessionCore, HostSessionEvent, SessionMediaMode},
    wire::{decode, encode, Codec, PacketBuf, Rect, KIND_CONTROL, KIND_DATAGRAM, KIND_HANDSHAKE},
    PROTOCOL_VERSION,
};

fn test_stream_params() -> StreamParams {
    StreamParams {
        stream: 0,
        eye_size: [1024, 1024],
        codec: Codec::Hevc,
        refresh_hz: 90.0,
        bitrate_bps: 40_000_000,
        foveation: None,
        full_range: true,
        slices: 1,
        flip_y: false,
        audio: None,
    }
}

#[test]
fn sealed_udp_packet_matches_aes256_gcm_wire_vector_under_active_crypto_backend() {
    let key: [u8; 32] = std::array::from_fn(|i| i as u8);
    let cipher = cranvr_proto::secure::Cipher::new(&key);
    let mut buf = PacketBuf::new();
    let content = buf.begin(b'c');
    content.extend_from_slice(b"ranvr-wire-v25");
    buf.seal(&cipher, 7).expect("seal");
    let expected: [u8; 39] = [
        7, 0, 0, 0, 0, 0, 0, 0,
        0x9b, 0xd6, 0x9c, 0x8b, 0x3b, 0x85, 0x2a, 0xf4, 0x7d, 0x78, 0x10, 0x9f, 0xc4, 0x3f, 0xfd,
        0x73, 0x9b, 0xe1, 0x8f, 0xe2, 0x64, 0xff, 0xcd, 0x93, 0x7b, 0x0b, 0xf7, 0x59, 0xdd, 0x6a, 0x92,
    ];
    assert_eq!(buf.datagram(), expected);
}

/// Runs a full Protocol v26 session between `HostSessionCore` and an independent peer speaking
/// raw Protocol v26 wire packets — runs under BOTH `ring-crypto` AND `--no-default-features --features pure-crypto`.
#[test]
fn host_session_core_completes_handshake_pairing_udp_media_and_control_in_pure_bytes() {
    let host_id = Identity::from_seed([0x11; 32]);
    let client_id = Identity::from_seed([0x22; 32]);
    let mut host = HostSessionCore::new(host_id.clone(), true);

    // Discovery reply check (no sockets needed).
    let query = Query {
        version: PROTOCOL_VERSION,
        nonce: 0xDEAD_BEEF_1234_5678,
    }
    .to_bytes();
    assert_eq!(query.len(), QUERY_LEN);
    let reply_bytes = Answer::reply_to(&query, 9950, fingerprint(&host_id.public_key()), "CranOS")
        .expect("discovery answer");
    let answer = Answer::parse(&reply_bytes).expect("parse answer");
    assert_eq!(answer.name, "CranOS");
    assert_eq!(answer.port, 9950);
    assert_eq!(answer.nonce, 0xDEAD_BEEF_1234_5678);

    // 1. Client preamble -> Host preamble.
    let client_pre = client_preamble(PROTOCOL_VERSION);
    let mut host_out = Vec::new();
    assert!(host.feed_tcp(&client_pre, &mut host_out).unwrap().is_empty());
    let host_pre: [u8; HOST_PREAMBLE_LEN] = host_out
        .as_slice()
        .try_into()
        .expect("7-byte host preamble");
    assert_eq!(parse_host_preamble(&host_pre).expect("version"), PROTOCOL_VERSION);
    assert!(host_takes_cable(&host_pre).expect("cable flag"));
    host_out.clear();

    // 2. Flight 1 (Client ephemeral) -> Flight 2 (HostHello).
    let client_eph = Ephemeral::new().unwrap();
    let mut flight1 = Vec::new();
    flight1.extend_from_slice(&((1 + 32) as u32).to_le_bytes());
    flight1.push(KIND_HANDSHAKE);
    flight1.extend_from_slice(&client_eph.public());
    assert!(host.feed_tcp(&flight1, &mut host_out).unwrap().is_empty());
    let len2 = u32::from_le_bytes(host_out[0..4].try_into().unwrap()) as usize;
    assert_eq!(host_out[4], KIND_HANDSHAKE);
    let host_hello = HostHello::parse(&host_out[5..4 + len2]).expect("parse HostHello");
    assert_eq!(host_hello.key, host_id.public_key());
    let transcript = transcript_hash(
        &client_pre,
        &host_pre,
        &client_eph.public(),
        &host_hello.ephemeral,
        &host_hello.key,
    );
    assert!(verify_host(&host_hello.key, &transcript, &host_hello.signature));
    let shared = client_eph.agree(&host_hello.ephemeral).unwrap();
    let mut client_ch = derive(Role::Client, &shared, &transcript);
    host_out.clear();

    // 3. Flight 3 (sealed ClientAuth) + sealed ClientMsg::Hello(caps).
    let mut cbuf = PacketBuf::new();
    {
        let body = cbuf.begin(KIND_HANDSHAKE);
        body.extend_from_slice(&client_id.public_key());
        body.extend_from_slice(&sign_as_client(&client_id, &transcript));
    }
    let mut to_host = client_ch.tcp_tx.seal(&mut cbuf).unwrap().to_vec();
    encode(&ClientMsg::Hello(common::caps()), cbuf.begin(KIND_CONTROL)).unwrap();
    to_host.extend_from_slice(client_ch.tcp_tx.seal(&mut cbuf).unwrap());

    let evs = host.feed_tcp(&to_host, &mut host_out).expect("auth + caps");
    assert_eq!(evs.len(), 1);
    assert!(matches!(
        &evs[0],
        HostSessionEvent::Authenticated { client_key, .. } if *client_key == client_id.public_key()
    ));

    // 4. Pairing approval code exchange matches on both sides.
    host.start_approval("CranOS", &mut host_out)
        .expect("start approval");
    let mut record = read_one_framed(&mut host_out);
    let content = client_ch.tcp_rx.open(&mut record).unwrap();
    let HostMsg::AwaitApproval { host_name, .. } = decode::<HostMsg>(&content[1..]).unwrap() else {
        panic!("expected AwaitApproval");
    };
    assert_eq!(host_name, "CranOS");
    let client_nonce = [0x5Au8; 32];
    encode(&ClientMsg::PairNonce(client_nonce), cbuf.begin(KIND_CONTROL)).unwrap();
    let evs = host
        .feed_tcp(client_ch.tcp_tx.seal(&mut cbuf).unwrap(), &mut host_out)
        .expect("pair nonce");
    let HostSessionEvent::ApprovalCode { code: host_code, .. } = evs[0] else {
        panic!("expected ApprovalCode");
    };
    let mut reveal_rec = read_one_framed(&mut host_out);
    let reveal_content = client_ch.tcp_rx.open(&mut reveal_rec).unwrap();
    let HostMsg::PairReveal(host_nonce) = decode::<HostMsg>(&reveal_content[1..]).unwrap() else {
        panic!("expected PairReveal");
    };
    let client_code =
        approval_code(&transcript, &client_id.public_key(), &host_nonce, &client_nonce);
    assert_eq!(host_code, client_code);

    // 5. Accept in UDP mode -> Welcome -> Client UDP Hello -> MediaReady.
    let immediate = host
        .accept(
            test_stream_params(),
            SessionMediaMode::Udp { udp_port: 9951 },
            DEFAULT_SHARD_LEN,
            &mut host_out,
        )
        .expect("accept udp");
    assert!(!immediate);
    let mut welcome_rec = read_one_framed(&mut host_out);
    let welcome_content = client_ch.tcp_rx.open(&mut welcome_rec).unwrap();
    let HostMsg::Welcome(welcome) = decode::<HostMsg>(&welcome_content[1..]).unwrap() else {
        panic!("expected Welcome");
    };
    assert_eq!(host.session_id(), Some(welcome.session));

    encode(
        &ClientDatagram::Hello {
            session: welcome.session,
        },
        cbuf.begin(KIND_DATAGRAM),
    )
    .unwrap();
    client_ch.udp_tx.seal(&mut cbuf).unwrap();
    let mut udp_hello = cbuf.datagram().to_vec();
    let ready_ev = host
        .feed_udp(&mut udp_hello, &mut host_out)
        .expect("udp hello");
    assert!(matches!(ready_ev, Some(HostSessionEvent::MediaReady)));
    assert!(host.is_running());

    let mut ready_rec = read_one_framed(&mut host_out);
    let ready_content = client_ch.tcp_rx.open(&mut ready_rec).unwrap();
    assert!(matches!(
        decode::<HostMsg>(&ready_content[1..]).unwrap(),
        HostMsg::MediaReady
    ));

    // 6. Send a multi-packet FEC media unit over UDP and reconstruct it even with 1 lost packet.
    let payload: Vec<u8> = (0..4096u32).map(|i| (i & 0xFF) as u8).collect();
    let meta = FrameMeta {
        stream: DESKTOP_STREAM,
        frame: 1,
        slice: 0,
        key: true,
        slices: vec![Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        }],
        ..Default::default()
    };
    let parity = ParityController::new(0.25, 0.5);
    let mut udp_packets = Vec::new();
    let stats = host
        .send_unit(&meta, &payload, &parity, &mut host_out, |dg| {
            udp_packets.push(dg.to_vec());
        })
        .expect("send media unit");
    assert!(stats.data_packets >= 3);
    assert!(stats.parity_packets >= 1);

    let mut rx = FrameReceiver::new();
    let mut recovered = None;
    for (idx, mut pkt) in udp_packets.into_iter().enumerate() {
        if idx == 1 {
            continue; // Drop one data shard; Reed-Solomon parity must recover it cleanly!
        }
        let plain = client_ch.udp_rx.open(&mut pkt).expect("open media datagram");
        if let Some(frame) = rx.push(plain, 1_000_000).expect("push media shard") {
            recovered = Some(frame);
        }
    }
    let unit = recovered.expect("FEC must reconstruct dropped shard");
    assert_eq!(unit.meta.stream, DESKTOP_STREAM);
    assert_eq!(unit.payload(), payload.as_slice());

    // 7. Bidirectional datagram round-trip.
    let mut host_dg_packets = Vec::new();
    let pong = Pong {
        id: 7,
        ping_sent: 123,
        received: 456,
        sent: 789,
    };
    host.send_datagram(&HostDatagram::Pong(pong), &mut host_out, |dg| {
        host_dg_packets.push(dg.to_vec());
    })
    .expect("send datagram");
    assert_eq!(host_dg_packets.len(), 1);
    let opened = client_ch.udp_rx.open(&mut host_dg_packets[0]).unwrap();
    assert_eq!(
        decode::<HostDatagram>(&opened[1..]).unwrap(),
        HostDatagram::Pong(pong)
    );
}

fn read_one_framed(buf: &mut Vec<u8>) -> Vec<u8> {
    let len = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    let body = buf[4..4 + len].to_vec();
    buf.drain(..4 + len);
    body
}

#[cfg(feature = "std-link")]
#[test]
fn host_session_core_interoperates_with_real_client_link_over_loopback() {
    use cranvr_proto::link::{ClientLink, Incoming};
    use std::io::{Read, Write};
    use std::net::{TcpListener, UdpSocket};
    use std::thread;
    use std::time::Duration;

    let host_id = Identity::from_seed([0x33; 32]);
    let client_id = Identity::from_seed([0x44; 32]);
    let tcp_listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp");
    let tcp_addr = tcp_listener.local_addr().unwrap();
    let udp_sock = UdpSocket::bind("127.0.0.1:0").expect("bind udp");
    let udp_port = udp_sock.local_addr().unwrap().port();
    udp_sock
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();

    let host_id_clone = host_id.clone();
    let host_thread = thread::spawn(move || {
        let (mut tcp, _) = tcp_listener.accept().expect("accept client");
        tcp.set_nodelay(true).unwrap();
        tcp.set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let mut core = HostSessionCore::new(host_id_clone, true);
        let mut out_tcp = Vec::new();
        let mut rx_buf = [0u8; 4096];
        let mut udp_buf = [0u8; 2048];
        let mut got_hello_msg = false;

        for _ in 0..400 {
            if let Ok(n) = tcp.read(&mut rx_buf) {
                if n == 0 {
                    break;
                }
                let evs = core.feed_tcp(&rx_buf[..n], &mut out_tcp).expect("feed_tcp");
                for ev in evs {
                    match ev {
                        HostSessionEvent::Authenticated { .. } => {
                            core.accept(
                                test_stream_params(),
                                SessionMediaMode::Udp { udp_port },
                                DEFAULT_SHARD_LEN,
                                &mut out_tcp,
                            )
                            .expect("accept");
                        }
                        HostSessionEvent::Control(ClientMsg::KeyText(t)) if t == "bare-metal" => {
                            got_hello_msg = true;
                            core.send_control(&HostMsg::OpenMenu, &mut out_tcp)
                                .expect("send OpenMenu");
                        }
                        HostSessionEvent::Control(ClientMsg::Bye) => return got_hello_msg,
                        _ => {}
                    }
                }
            }
            if let Ok((n, _from)) = udp_sock.recv_from(&mut udp_buf) {
                let _ = core.feed_udp(&mut udp_buf[..n], &mut out_tcp);
            }
            if !out_tcp.is_empty() {
                tcp.write_all(&out_tcp).expect("write tcp");
                out_tcp.clear();
            }
        }
        got_hello_msg
    });

    let client = ClientLink::connect(
        tcp_addr,
        &common::caps(),
        &client_id,
        Some(host_id.public_key()),
        Duration::from_secs(5),
    )
    .expect("ClientLink connects directly to HostSessionCore");
    client
        .duplex
        .send_control(&ClientMsg::KeyText("bare-metal".into()))
        .expect("send key text");

    let mut saw_open_menu = false;
    let duplex = &client.duplex;
    let _ = duplex.read_tcp(|inc| {
        if let Incoming::Control(HostMsg::OpenMenu) = inc {
            saw_open_menu = true;
            let _ = duplex.send_control(&ClientMsg::Bye);
            duplex.close();
        }
    });
    assert!(saw_open_menu);
    assert!(host_thread.join().expect("host thread"));
}
