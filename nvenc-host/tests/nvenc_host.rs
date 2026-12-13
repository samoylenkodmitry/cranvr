use cranvr_nvenc_host::{
    annex_b::{inspect_access_unit, CodecKind, ParameterSets},
    nvenc_client::{NvencClient, NvencCodec, NvencError, NvencFormat, NvencInit, NvencSlot},
    runtime_link::{
        append_message, read_message, GameEvent, GameHaptic, RuntimeLink, PROTOCOL_VERSION,
    },
    slot_receiver::{send_slot_clear, send_slot_fd, send_slot_unregister, SlotReceiver, MAX_SLOTS},
    stream_server::{HostConfig, StreamServer},
};
use cranvr_proto::{
    identity::Identity,
    link::{ClientLink, Incoming},
    media::FrameReceiver,
    message::{ClientCaps, ClientDatagram, ClientMsg, HostDatagram, HostMsg, Tracking, Views},
    wire::{Codec, Fov, Motion, Pose},
};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const NVENC_MAGIC: u32 = 0x434E_5645;
const NVENC_VERSION: u16 = 1;
const OP_INIT: u16 = 1;
const OP_RECONFIGURE: u16 = 3;
const OP_SHUTDOWN: u16 = 4;
const OP_REGISTER_SLOT: u16 = 5;
const OP_ENCODE_SLOT: u16 = 6;
const OP_UNREGISTER_SLOT: u16 = 7;

fn sample_hevc_idr() -> Vec<u8> {
    let mut b = Vec::new();
    // VPS (nal_type 32 -> 0x40 0x01)
    b.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0xAA, 0xBB]);
    // SPS (nal_type 33 -> 0x42 0x01)
    b.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0xCC, 0xDD]);
    // PPS (nal_type 34 -> 0x44 0x01)
    b.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xEE]);
    // IDR_W_RADL (nal_type 19 -> 0x26 0x01)
    b.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x11, 0x22, 0x33, 0x44]);
    b
}

fn sample_hevc_pframe() -> Vec<u8> {
    // TRAIL_R (nal_type 1 -> 0x02 0x01)
    vec![0, 0, 0, 1, 0x02, 0x01, 0x55, 0x66, 0x77, 0x88]
}

fn spawn_mock_nvenc_worker(mut sock: UnixStream) -> thread::JoinHandle<Vec<(u16, u32)>> {
    thread::spawn(move || {
        let mut seen = Vec::new();
        let mut hdr = [0u8; 24];
        while sock.read_exact(&mut hdr).is_ok() {
            let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let version = u16::from_le_bytes(hdr[4..6].try_into().unwrap());
            let opcode = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
            let payload_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
            let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
            assert_eq!(magic, NVENC_MAGIC);
            assert_eq!(version, NVENC_VERSION);

            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                sock.read_exact(&mut payload).unwrap();
            }

            let mut reply_payload = Vec::new();
            match opcode {
                OP_INIT | OP_REGISTER_SLOT | OP_UNREGISTER_SLOT | OP_RECONFIGURE => {
                    seen.push((opcode, 0));
                }
                OP_ENCODE_SLOT => {
                    let flags = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                    let frame_index = u64::from_le_bytes(payload[8..16].try_into().unwrap());
                    seen.push((opcode, flags));
                    let force_idr = (flags & 1) != 0 || frame_index == 0;
                    let bs = if force_idr { sample_hevc_idr() } else { sample_hevc_pframe() };
                    reply_payload.extend_from_slice(&frame_index.to_le_bytes());
                    reply_payload.extend_from_slice(&(bs.len() as u32).to_le_bytes());
                    reply_payload.extend_from_slice(&2100u32.to_le_bytes());
                    reply_payload.extend_from_slice(&(if force_idr { 3u32 } else { 1u32 }).to_le_bytes());
                    reply_payload.extend_from_slice(&0u32.to_le_bytes());
                    reply_payload.extend_from_slice(&bs);
                }
                OP_SHUTDOWN => {
                    seen.push((opcode, 0));
                    let mut rhdr = [0u8; 24];
                    rhdr[0..4].copy_from_slice(&NVENC_MAGIC.to_le_bytes());
                    rhdr[4..6].copy_from_slice(&NVENC_VERSION.to_le_bytes());
                    rhdr[6..8].copy_from_slice(&opcode.to_le_bytes());
                    rhdr[16..24].copy_from_slice(&seq.to_le_bytes());
                    sock.write_all(&rhdr).unwrap();
                    break;
                }
                other => panic!("unexpected mock NVENC opcode {other}"),
            }

            let mut rhdr = [0u8; 24];
            rhdr[0..4].copy_from_slice(&NVENC_MAGIC.to_le_bytes());
            rhdr[4..6].copy_from_slice(&NVENC_VERSION.to_le_bytes());
            rhdr[6..8].copy_from_slice(&opcode.to_le_bytes());
            rhdr[12..16].copy_from_slice(&(reply_payload.len() as u32).to_le_bytes());
            rhdr[16..24].copy_from_slice(&seq.to_le_bytes());
            sock.write_all(&rhdr).unwrap();
            if !reply_payload.is_empty() {
                sock.write_all(&reply_payload).unwrap();
            }
        }
        seen
    })
}

fn quest_caps() -> ClientCaps {
    let fov = Fov { left: -0.9, right: 0.7, up: 0.75, down: -0.9 };
    ClientCaps {
        name: "Test Quest 3".into(),
        eye_size: [1024, 1024],
        views: Views {
            fov: [fov, Fov { left: -fov.right, right: -fov.left, ..fov }],
            eye_pose: [
                Pose { position: [-0.032, 0.0, 0.0], ..Pose::IDENTITY },
                Pose { position: [0.032, 0.0, 0.0], ..Pose::IDENTITY },
            ],
        },
        refresh_rates: vec![72.0, 90.0],
        codecs: vec![Codec::Hevc],
        decoders: 1,
        foveation: false,
        tcp_only: false,
        cable: false,
        microphone: false,
        screen_capture: false,
        media_sync: false,
        flip_eye_y: false,
        link_kbps: None,
    }
}

#[test]
fn annex_b_extracts_hevc_parameter_sets_and_classifies_keyframes() {
    let mut params = ParameterSets::default();
    let mut scratch = Vec::new();

    let idr = sample_hevc_idr();
    let r0 = inspect_access_unit(CodecKind::Hevc, &idr, &mut params, &mut scratch);
    assert!(r0.keyframe);
    assert!(r0.params_changed);
    assert_eq!(r0.nal_count, 4);
    assert!(!params.is_empty());

    let p = sample_hevc_pframe();
    let r1 = inspect_access_unit(CodecKind::Hevc, &p, &mut params, &mut scratch);
    assert!(!r1.keyframe);
    assert!(!r1.params_changed);
    assert_eq!(r1.nal_count, 1);

    let r2 = inspect_access_unit(CodecKind::Hevc, &idr, &mut params, &mut scratch);
    assert!(r2.keyframe);
    assert!(!r2.params_changed);
}

#[test]
fn nvenc_client_registers_slot_with_scm_rights_and_encodes_frames() {
    let (client_sock, worker_sock) = UnixStream::pair().unwrap();
    let worker = spawn_mock_nvenc_worker(worker_sock);

    let mut client = NvencClient::from_stream(client_sock, Duration::from_secs(2)).unwrap();
    client
        .init(NvencInit {
            width: 2048,
            height: 1024,
            fps_num: 90,
            fps_den: 1,
            bitrate_bps: 80_000_000,
            max_bitrate_bps: 100_000_000,
            codec: NvencCodec::Hevc,
            format: NvencFormat::Bgra8,
        })
        .unwrap();

    let tmp_file = std::fs::File::open("/dev/null").unwrap();
    client
        .register_slot(
            NvencSlot { slot_id: 0, pitch: 2048 * 4, mem_size: 2048 * 1024 * 4, offset: 0 },
            tmp_file.as_raw_fd(),
        )
        .unwrap();

    let mut bs = Vec::new();
    let out0 = client.encode_slot(0, 0, true, &mut bs).unwrap();
    assert_eq!(out0.frame_index, 0);
    assert_eq!(out0.encode_us, 2100);
    assert_eq!(bs, sample_hevc_idr());

    let out1 = client.encode_slot(0, 1, false, &mut bs).unwrap();
    assert_eq!(out1.frame_index, 1);
    assert_eq!(bs, sample_hevc_pframe());

    client.reconfigure(60_000_000, 75_000_000, 90, 1).unwrap();
    client.unregister_slot(0).unwrap();
    client.shutdown().unwrap();

    let seen = worker.join().unwrap();
    assert_eq!(
        seen,
        vec![
            (OP_INIT, 0),
            (OP_REGISTER_SLOT, 0),
            (OP_ENCODE_SLOT, 1),
            (OP_ENCODE_SLOT, 0),
            (OP_RECONFIGURE, 0),
            (OP_UNREGISTER_SLOT, 0),
            (OP_SHUTDOWN, 0),
        ]
    );
}

#[test]
fn stream_server_delivers_encrypted_fec_hevc_and_bridges_tracking_to_runtime() {
    let dir = std::env::temp_dir().join(format!("cranvr-nvenc-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (runtime, rt_events) =
        RuntimeLink::start(dir.join("control.txt"), (1024, 1024), 90).unwrap();
    let runtime = Arc::new(runtime);

    // Connect fake SteamVR/BasaltVR runtime client.
    let mut rt_client = TcpStream::connect(("127.0.0.1", runtime.port())).unwrap();
    rt_client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut hello = PROTOCOL_VERSION.to_le_bytes().to_vec();
    hello.extend_from_slice(runtime.token().as_bytes());
    hello.extend_from_slice(&1u64.to_le_bytes());
    hello.extend_from_slice(&9u16.to_le_bytes());
    hello.extend_from_slice(b"BeatSaber");
    let mut msg_buf = Vec::new();
    append_message(&mut msg_buf, 1, &hello);
    rt_client.write_all(&msg_buf).unwrap();
    assert_eq!(read_message(&mut rt_client).unwrap().0, 2); // HELLO_ACK
    assert_eq!(read_message(&mut rt_client).unwrap().0, 13); // left profile
    assert_eq!(read_message(&mut rt_client).unwrap().0, 13); // right profile
    assert!(matches!(
        rt_events.recv_timeout(Duration::from_secs(2)).unwrap(),
        GameEvent::Connected { app_name } if app_name == "BeatSaber"
    ));

    // Start StreamServer + mock NVENC worker.
    let host_id = Identity::generate().unwrap();
    let cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        fps: 90.0,
        eye_width: 1024,
        bitrate_bps: 80_000_000,
        codec: NvencCodec::Hevc,
        tcp_media: false,
    };
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();
    let host_pub = server.public_key();

    let client_thread = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();

        // Send a tracking sample from headset to host.
        let sample = Tracking {
            sample_time: 777_000,
            display_time: 788_000,
            head: Motion {
                pose: Pose { orientation: [0.0, 0.0, 0.0, 1.0], position: [0.0, 1.65, 0.0] },
                linear_velocity: [0.0; 3],
                angular_velocity: [0.0; 3],
            },
            left_grip: None,
            right_grip: None,
            left_aim: None,
            right_aim: None,
        };
        link.duplex.send_datagram(&ClientDatagram::Tracking(sample)).unwrap();

        let tcp_link = Arc::new(link);
        let tcp_rx_link = Arc::clone(&tcp_link);
        let got_config = Arc::new(std::sync::Mutex::new(None::<Vec<u8>>));
        let cfg_clone = Arc::clone(&got_config);
        let tcp_handle = thread::spawn(move || {
            let _ = tcp_rx_link.duplex.read_tcp(|inc| {
                if let Incoming::Control(HostMsg::DecoderConfig { config, .. }) = inc {
                    *cfg_clone.lock().unwrap() = Some(config);
                }
            });
        });

        let mut receiver = FrameReceiver::new();
        let mut received_frames = Vec::new();
        let _ = tcp_link.duplex.read_udp(|inc| {
            if let Incoming::Media(pkt) = inc {
                if let Ok(Some(unit)) = receiver.push(pkt, 1_000_000) {
                    received_frames.push((unit.meta.frame, unit.meta.key, unit.payload().to_vec()));
                    if received_frames.len() == 1 {
                        // Ask host for a keyframe on the next frame.
                        let _ = tcp_link
                            .duplex
                            .send_control(&ClientMsg::RequestKeyFrame { stream: 0, frame: 0 });
                    }
                    if received_frames.len() >= 3 {
                        tcp_link.duplex.close();
                    }
                }
            }
        });
        let _ = tcp_handle.join();
        let cfg = got_config.lock().unwrap().take();
        (cfg, received_frames)
    });

    let init = server.accept_one(Some(Arc::clone(&runtime))).unwrap();
    assert_eq!((init.width, init.height, init.fps_num), (2048, 1024, 90));

    let (nv_client_sock, nv_worker_sock) = UnixStream::pair().unwrap();
    let nv_worker = spawn_mock_nvenc_worker(nv_worker_sock);
    let mut nvenc = NvencClient::from_stream(nv_client_sock, Duration::from_secs(2)).unwrap();
    nvenc.init(init).unwrap();

    // Verify headset tracking reaches the BasaltVR runtime link.
    let (kind, payload) = read_message(&mut rt_client).unwrap();
    assert_eq!(kind, 9); // HEAD_POSE
    assert_eq!(u64::from_le_bytes(payload[0..8].try_into().unwrap()), 777_000);
    assert_eq!(read_message(&mut rt_client).unwrap().0, 16); // CONTROLLER_MASK

    // Frame 0: initial IDR + DecoderConfig.
    server
        .encode_and_send_slot(&mut nvenc, 0, [Pose::IDENTITY; 2], 777_000)
        .unwrap();
    // Wait briefly so the client's RequestKeyFrame arrives before frame 1.
    thread::sleep(Duration::from_millis(40));
    // Frame 1: forced IDR due to RequestKeyFrame.
    server
        .encode_and_send_slot(&mut nvenc, 0, [Pose::IDENTITY; 2], 788_000)
        .unwrap();
    // Frame 2: steady P-frame.
    server
        .encode_and_send_slot(&mut nvenc, 0, [Pose::IDENTITY; 2], 799_000)
        .unwrap();

    let (decoder_cfg, frames) = client_thread.join().unwrap();
    let cfg_bytes = decoder_cfg.expect("host must send HEVC VPS/SPS/PPS DecoderConfig");
    assert!(!cfg_bytes.is_empty());
    assert_eq!(frames.len(), 3);
    assert_eq!((frames[0].0, frames[0].1), (0, true));
    assert_eq!((frames[1].0, frames[1].1), (1, true));
    assert_eq!((frames[2].0, frames[2].1), (2, false));
    assert_eq!(frames[2].2, sample_hevc_pframe());

    let stats = server.stats();
    assert_eq!(stats.frames_sent, 3);
    assert_eq!(stats.keyframes_sent, 2);
    assert_eq!(stats.decoder_configs_sent, 1);

    nvenc.shutdown().unwrap();
    let _ = nv_worker.join().unwrap();
    server.close_session();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stream_server_supports_tcp_media_and_forwards_haptics() {
    let host_id = Identity::generate().unwrap();
    let cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        fps: 90.0,
        eye_width: 1024,
        bitrate_bps: 80_000_000,
        codec: NvencCodec::Hevc,
        tcp_media: true,
    };
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();
    let host_pub = server.public_key();

    let client_thread = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();
        let mut receiver = FrameReceiver::new();
        let mut got_frame = false;
        let mut got_haptic = None;
        let _ = link.duplex.read_tcp(|inc| match inc {
            Incoming::Media(pkt) => {
                if let Ok(Some(unit)) = receiver.push(pkt, 1_000_000) {
                    got_frame = unit.meta.key;
                }
            }
            Incoming::Datagram(HostDatagram::Haptics(h)) => {
                got_haptic = Some((h.hand, h.duration_ns, h.amplitude));
                link.duplex.close();
            }
            _ => {}
        });
        (got_frame, got_haptic)
    });

    let init = server.accept_one(None).unwrap();
    let (nv_client_sock, nv_worker_sock) = UnixStream::pair().unwrap();
    let nv_worker = spawn_mock_nvenc_worker(nv_worker_sock);
    let mut nvenc = NvencClient::from_stream(nv_client_sock, Duration::from_secs(2)).unwrap();
    nvenc.init(init).unwrap();

    server
        .encode_and_send_slot(&mut nvenc, 0, [Pose::IDENTITY; 2], 500_000)
        .unwrap();
    server
        .send_haptic(GameHaptic {
            hand: 1,
            duration_ns: 20_000_000,
            frequency_hz: 160.0,
            amplitude: 0.75,
        })
        .unwrap();

    let (got_frame, got_haptic) = client_thread.join().unwrap();
    assert!(got_frame);
    assert_eq!(got_haptic, Some((1, 20_000_000, 0.75)));

    nvenc.shutdown().unwrap();
    let _ = nv_worker.join().unwrap();
    server.close_session();
}

#[test]
fn runtime_link_matches_basalt_v9_wire_framing_view_config_and_swapchain_ack() {
    let mut raw = Vec::new();
    append_message(&mut raw, 15, &[1, 2, 3, 4]);
    // [u32 (2 + 4) = 6][u16 kind = 15][payload]
    assert_eq!(&raw[0..4], &6u32.to_le_bytes());
    assert_eq!(&raw[4..6], &15u16.to_le_bytes());
    assert_eq!(&raw[6..10], &[1, 2, 3, 4]);

    let dir = std::env::temp_dir().join(format!("cranvr-wire-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (runtime, _events) = RuntimeLink::start(dir.join("control.txt"), (1024, 1024), 90).unwrap();
    let mut client = TcpStream::connect(("127.0.0.1", runtime.port())).unwrap();
    client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

    let mut hello = PROTOCOL_VERSION.to_le_bytes().to_vec();
    hello.extend_from_slice(runtime.token().as_bytes());
    hello.extend_from_slice(&1u64.to_le_bytes());
    hello.extend_from_slice(&0u16.to_le_bytes());
    let mut buf = Vec::new();
    append_message(&mut buf, 1, &hello);
    client.write_all(&buf).unwrap();
    assert_eq!(read_message(&mut client).unwrap().0, 2); // HELLO_ACK
    assert_eq!(read_message(&mut client).unwrap().0, 13);
    assert_eq!(read_message(&mut client).unwrap().0, 13);

    // CREATE_SWAPCHAIN -> 12-byte SWAPCHAIN_ACK ([u64 id][u32 generation])
    let mut sc = Vec::new();
    sc.extend_from_slice(&7u64.to_le_bytes());
    sc.extend_from_slice(&1024u32.to_le_bytes());
    sc.extend_from_slice(&1024u32.to_le_bytes());
    sc.extend_from_slice(&87u32.to_le_bytes());
    sc.extend_from_slice(&2u32.to_le_bytes());
    buf.clear();
    append_message(&mut buf, 3, &sc);
    client.write_all(&buf).unwrap();
    let (ack_kind, ack_payload) = read_message(&mut client).unwrap();
    assert_eq!(ack_kind, 4);
    assert_eq!(ack_payload.len(), 12);
    assert_eq!(u64::from_le_bytes(ack_payload[0..8].try_into().unwrap()), 7);
    assert_eq!(u32::from_le_bytes(ack_payload[8..12].try_into().unwrap()), 1);

    // VIEW_CONFIG -> 36-byte [ipd: f32, left[4], right[4]]
    let fov_l = Fov { left: -0.9, right: 0.7, up: 0.75, down: -0.9 };
    let fov_r = Fov { left: -0.7, right: 0.9, up: 0.75, down: -0.9 };
    runtime.send_view_config(
        [fov_l, fov_r],
        [
            Pose { position: [-0.032, 0.0, 0.0], ..Pose::IDENTITY },
            Pose { position: [0.032, 0.0, 0.0], ..Pose::IDENTITY },
        ],
    );
    let (vc_kind, vc_payload) = read_message(&mut client).unwrap();
    assert_eq!(vc_kind, 15);
    assert_eq!(vc_payload.len(), 36);
    let ipd = f32::from_le_bytes(vc_payload[0..4].try_into().unwrap());
    assert!((ipd - 0.064).abs() < 1e-6);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nvenc_client_invalidates_stream_after_malformed_reply_length() {
    let (client_sock, mut worker_sock) = UnixStream::pair().unwrap();
    let worker = thread::spawn(move || {
        let mut req_hdr = [0u8; 24];
        worker_sock.read_exact(&mut req_hdr).unwrap();
        let mut req_body = [0u8; 32];
        worker_sock.read_exact(&mut req_body).unwrap();
        let seq = u64::from_le_bytes(req_hdr[16..24].try_into().unwrap());
        // Reply to OP_INIT with unexpected 16-byte payload length + trailing bytes.
        let mut rhdr = [0u8; 24];
        rhdr[0..4].copy_from_slice(&NVENC_MAGIC.to_le_bytes());
        rhdr[4..6].copy_from_slice(&NVENC_VERSION.to_le_bytes());
        rhdr[6..8].copy_from_slice(&OP_INIT.to_le_bytes());
        rhdr[12..16].copy_from_slice(&16u32.to_le_bytes());
        rhdr[16..24].copy_from_slice(&seq.to_le_bytes());
        let _ = worker_sock.write_all(&rhdr);
        let _ = worker_sock.write_all(&[0xAB; 16]);
    });

    let mut client = NvencClient::from_stream(client_sock, Duration::from_secs(2)).unwrap();
    let err = client
        .init(NvencInit {
            width: 2048,
            height: 1024,
            fps_num: 90,
            fps_den: 1,
            bitrate_bps: 80_000_000,
            max_bitrate_bps: 100_000_000,
            codec: NvencCodec::Hevc,
            format: NvencFormat::Bgra8,
        })
        .unwrap_err();
    assert!(matches!(err, NvencError::Malformed(_)), "unexpected err: {err:?}");

    let follow = client.shutdown().unwrap_err();
    assert!(matches!(follow, NvencError::Disconnected), "expected Disconnected, got {follow:?}");
    let _ = worker.join();
}

#[test]
fn slot_receiver_syncs_tiled_fds_across_reconnect_and_rejects_invalid_requests() {
    let sock_path = std::env::temp_dir().join(format!(
        "cranvr-slot-test-{}-{}.sock",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let receiver = SlotReceiver::bind(&sock_path).unwrap();
    assert!(!receiver.has_slot(0));

    let (pipe_r, _pipe_w) = UnixStream::pair().unwrap();
    let tiled_slot = NvencSlot {
        slot_id: 2,
        pitch: 0,
        mem_size: 8 << 20,
        offset: 0,
    };
    send_slot_fd(&sock_path, tiled_slot, pipe_r.as_raw_fd()).unwrap();
    assert!(receiver.has_slot(2));
    assert!(!receiver.has_slot(0));

    assert!(send_slot_fd(
        &sock_path,
        NvencSlot { slot_id: 8, pitch: 0, mem_size: 4096, offset: 0 },
        pipe_r.as_raw_fd(),
    )
    .is_err());
    assert!(send_slot_fd(
        &sock_path,
        NvencSlot { slot_id: 0, pitch: 0, mem_size: 0, offset: 0 },
        pipe_r.as_raw_fd(),
    )
    .is_err());
    assert!(send_slot_fd(
        &sock_path,
        NvencSlot { slot_id: 0, pitch: 0, mem_size: 4096, offset: 4096 },
        pipe_r.as_raw_fd(),
    )
    .is_err());
    assert!(send_slot_unregister(&sock_path, 8).is_err());

    let (c1, w1) = UnixStream::pair().unwrap();
    let mock1 = spawn_mock_nvenc_worker(w1);
    let mut nv1 = NvencClient::from_stream(c1, Duration::from_secs(2)).unwrap();
    nv1.init(NvencInit {
        width: 2048,
        height: 1024,
        fps_num: 90,
        fps_den: 1,
        bitrate_bps: 60_000_000,
        max_bitrate_bps: 80_000_000,
        codec: NvencCodec::Hevc,
        format: NvencFormat::Bgra8,
    })
    .unwrap();

    let mut synced1 = [0u64; MAX_SLOTS];
    receiver.sync_to_nvenc(&mut nv1, &mut synced1).unwrap();
    let gen_first = synced1[2];
    assert_ne!(gen_first, 0);
    // Repeated sync with unchanged slots sends zero IPC.
    receiver.sync_to_nvenc(&mut nv1, &mut synced1).unwrap();
    assert_eq!(synced1[2], gen_first);

    // Dropping nv1 without OP_SHUTDOWN keeps the worker reusable on reconnect.
    drop(nv1);
    let seen1 = mock1.join().unwrap();
    assert_eq!(seen1, vec![(OP_INIT, 0), (OP_REGISTER_SLOT, 0)]);

    let (c2, w2) = UnixStream::pair().unwrap();
    let mock2 = spawn_mock_nvenc_worker(w2);
    let mut nv2 = NvencClient::from_stream(c2, Duration::from_secs(2)).unwrap();
    nv2.init(NvencInit {
        width: 2048,
        height: 1024,
        fps_num: 90,
        fps_den: 1,
        bitrate_bps: 60_000_000,
        max_bitrate_bps: 80_000_000,
        codec: NvencCodec::Hevc,
        format: NvencFormat::Bgra8,
    })
    .unwrap();
    let mut synced2 = [0u64; MAX_SLOTS];
    receiver.sync_to_nvenc(&mut nv2, &mut synced2).unwrap();
    assert_eq!(synced2[2], gen_first);
    let mut bs = Vec::new();
    let out = nv2.encode_slot(2, 1, true, &mut bs).unwrap();
    assert_eq!(out.frame_index, 1);
    assert!(!bs.is_empty());

    send_slot_unregister(&sock_path, 2).unwrap();
    assert!(!receiver.has_slot(2));
    receiver.sync_to_nvenc(&mut nv2, &mut synced2).unwrap();
    send_slot_fd(&sock_path, tiled_slot, pipe_r.as_raw_fd()).unwrap();
    receiver.sync_to_nvenc(&mut nv2, &mut synced2).unwrap();
    send_slot_clear(&sock_path).unwrap();
    assert!(!receiver.has_slot(2));
    receiver.sync_to_nvenc(&mut nv2, &mut synced2).unwrap();

    drop(nv2);
    let seen2 = mock2.join().unwrap();
    assert_eq!(
        seen2,
        vec![
            (OP_INIT, 0),
            (OP_REGISTER_SLOT, 0),
            (OP_ENCODE_SLOT, 1),
            (OP_UNREGISTER_SLOT, 0),
            (OP_REGISTER_SLOT, 0),
            (OP_UNREGISTER_SLOT, 0),
        ]
    );
    drop(receiver);
    assert!(!sock_path.exists());
}
