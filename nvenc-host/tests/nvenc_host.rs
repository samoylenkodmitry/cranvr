use cranvr_nvenc_host::{
    annex_b::{inspect_access_unit, CodecKind, ParameterSets},
    audio_receiver::{AudioReceiver, AUDIO_BYTES_PER_FRAME, AUDIO_FRAMES_PER_DATAGRAM},
    cranos_nvenc::{
        CranosNvencClient, RawDeviceIo, CRANOS_NVENC_GUEST_MAGIC, CRANOS_NVENC_GUEST_VERSION,
        OP_BIND_RESOURCE as GUEST_OP_BIND_RESOURCE, OP_ENCODE_SLOT as GUEST_OP_ENCODE_SLOT,
        OP_HELLO as GUEST_OP_HELLO, OP_INIT as GUEST_OP_INIT, OP_SHUTDOWN as GUEST_OP_SHUTDOWN,
        OP_UNBIND_SLOT as GUEST_OP_UNBIND_SLOT,
    },
    nvenc_client::{
        NvencClient, NvencCodec, NvencError, NvencFormat, NvencInit, NvencSession, NvencSlot,
    },
    runtime_link::{
        append_message, read_message, GameEvent, GameHaptic, RuntimeError, RuntimeLink,
        PROTOCOL_VERSION,
    },
    slot_receiver::{
        send_slot_clear, send_slot_fd, send_slot_resource, send_slot_unregister, SlotReceiver,
        MAX_SLOTS,
    },
    stream_server::{
        accept_one_draining_runtime, run_session_loop, HostConfig, SessionOutcome, StreamServer,
    },
};
use cranvr_proto::{
    identity::Identity,
    link::{ClientLink, Incoming},
    media::{FrameReceiver, MediaHeader},
    message::{
        AudioFormat, ClientCaps, ClientDatagram, ClientMsg, Focus, FrameTiming, HandInput,
        HostDatagram, HostMsg, Input, InputHold, Tracking, Views,
    },
    wire::{Codec, Fov, Motion, Pose},
};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixDatagram, UnixStream};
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
                    let bs = if force_idr {
                        sample_hevc_idr()
                    } else {
                        sample_hevc_pframe()
                    };
                    reply_payload.extend_from_slice(&frame_index.to_le_bytes());
                    reply_payload.extend_from_slice(&(bs.len() as u32).to_le_bytes());
                    reply_payload.extend_from_slice(&2100u32.to_le_bytes());
                    reply_payload
                        .extend_from_slice(&(if force_idr { 3u32 } else { 1u32 }).to_le_bytes());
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
    let fov = Fov {
        left: -0.9,
        right: 0.7,
        up: 0.75,
        down: -0.9,
    };
    ClientCaps {
        name: "Test Quest 3".into(),
        eye_size: [1024, 1024],
        views: Views {
            fov: [
                fov,
                Fov {
                    left: -fov.right,
                    right: -fov.left,
                    ..fov
                },
            ],
            eye_pose: [
                Pose {
                    position: [-0.032, 0.0, 0.0],
                    ..Pose::IDENTITY
                },
                Pose {
                    position: [0.032, 0.0, 0.0],
                    ..Pose::IDENTITY
                },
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
            NvencSlot {
                slot_id: 0,
                pitch: 2048 * 4,
                mem_size: 2048 * 1024 * 4,
                offset: 0,
            },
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
    rt_client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut hello = PROTOCOL_VERSION.to_le_bytes().to_vec();
    hello.extend_from_slice(runtime.token().as_bytes());
    hello.extend_from_slice(&1u64.to_le_bytes());
    hello.extend_from_slice(&9u16.to_le_bytes());
    hello.extend_from_slice(b"BeatSaber");
    let mut msg_buf = Vec::new();
    append_message(&mut msg_buf, 1, &hello);
    rt_client.write_all(&msg_buf).unwrap();
    assert_eq!(read_message(&mut rt_client).unwrap().0, 2); // HELLO_ACK
    let mut next = read_message(&mut rt_client).unwrap().0;
    if next == 15 {
        // Optional cached VIEW_CONFIG replayed when a headset already connected earlier.
        next = read_message(&mut rt_client).unwrap().0;
    }
    assert_eq!(next, 13); // left profile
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
        audio: false,
        ..HostConfig::default()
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
                pose: Pose {
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    position: [0.0, 1.65, 0.0],
                },
                linear_velocity: [0.0; 3],
                angular_velocity: [0.0; 3],
            },
            left_grip: None,
            right_grip: None,
            left_aim: None,
            right_aim: None,
        };
        link.duplex
            .send_datagram(&ClientDatagram::Tracking(sample))
            .unwrap();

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
        let mut media_packets = 0;
        let _ = tcp_link.duplex.read_udp(|inc| {
            if let Incoming::Media(pkt) = inc {
                if let Ok(Some(unit)) = receiver.push(pkt, 1_000_000) {
                    // The receiver may finish a frame before its parity packets arrive.
                    let (header, _) = MediaHeader::parse(pkt).unwrap();
                    media_packets += u64::from(header.data_count) + u64::from(header.parity_count);
                    received_frames.push((unit.meta.frame, unit.meta.key, unit.payload().to_vec()));
                    if received_frames.len() == 1 {
                        // Ask host for a keyframe on the next frame.
                        let _ = tcp_link.duplex.send_control(&ClientMsg::RequestKeyFrame {
                            stream: 0,
                            frame: 0,
                        });
                    }
                    if received_frames.len() >= 3 {
                        tcp_link.duplex.close();
                    }
                }
            }
        });
        let _ = tcp_handle.join();
        let cfg = got_config.lock().unwrap().take();
        (cfg, received_frames, media_packets)
    });

    let init = server.accept_one(Some(Arc::clone(&runtime))).unwrap();
    assert_eq!((init.width, init.height, init.fps_num), (2048, 1024, 90));

    let (nv_client_sock, nv_worker_sock) = UnixStream::pair().unwrap();
    let nv_worker = spawn_mock_nvenc_worker(nv_worker_sock);
    let mut nvenc = NvencClient::from_stream(nv_client_sock, Duration::from_secs(2)).unwrap();
    nvenc.init(init).unwrap();

    // accept_one forwards the headset's initial IPD/FOV immediately before tracking arrives.
    assert_eq!(read_message(&mut rt_client).unwrap().0, 15); // VIEW_CONFIG

    // Verify headset tracking reaches the BasaltVR runtime link.
    let (kind, payload) = read_message(&mut rt_client).unwrap();
    assert_eq!(kind, 9); // HEAD_POSE
    assert_eq!(
        u64::from_le_bytes(payload[0..8].try_into().unwrap()),
        777_000
    );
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

    let (decoder_cfg, frames, media_packets) = client_thread.join().unwrap();
    let cfg_bytes = decoder_cfg.expect("host must send HEVC VPS/SPS/PPS DecoderConfig");
    assert!(!cfg_bytes.is_empty());
    assert_eq!(frames.len(), 3);
    assert_eq!((frames[0].0, frames[0].1), (0, true));
    assert_eq!((frames[1].0, frames[1].1), (1, true));
    assert_eq!((frames[2].0, frames[2].1), (2, false));
    assert_eq!(frames[2].2, sample_hevc_pframe());

    let stats = server.stats();
    assert_eq!(stats.frames_sent, 3);
    assert_eq!(stats.media_packets, media_packets);
    assert_eq!(stats.udp_refused, 0);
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
        audio: false,
        ..HostConfig::default()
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
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();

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
    assert_eq!(
        u32::from_le_bytes(ack_payload[8..12].try_into().unwrap()),
        1
    );

    // VIEW_CONFIG -> 36-byte [ipd: f32, left[4], right[4]]
    let fov_l = Fov {
        left: -0.9,
        right: 0.7,
        up: 0.75,
        down: -0.9,
    };
    let fov_r = Fov {
        left: -0.7,
        right: 0.9,
        up: 0.75,
        down: -0.9,
    };
    runtime.send_view_config(
        [fov_l, fov_r],
        [
            Pose {
                position: [-0.032, 0.0, 0.0],
                ..Pose::IDENTITY
            },
            Pose {
                position: [0.032, 0.0, 0.0],
                ..Pose::IDENTITY
            },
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
    assert!(
        matches!(err, NvencError::Malformed(_)),
        "unexpected err: {err:?}"
    );

    let follow = client.shutdown().unwrap_err();
    assert!(
        matches!(follow, NvencError::Disconnected),
        "expected Disconnected, got {follow:?}"
    );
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
        NvencSlot {
            slot_id: 8,
            pitch: 0,
            mem_size: 4096,
            offset: 0
        },
        pipe_r.as_raw_fd(),
    )
    .is_err());
    assert!(send_slot_fd(
        &sock_path,
        NvencSlot {
            slot_id: 0,
            pitch: 0,
            mem_size: 0,
            offset: 0
        },
        pipe_r.as_raw_fd(),
    )
    .is_err());
    assert!(send_slot_fd(
        &sock_path,
        NvencSlot {
            slot_id: 0,
            pitch: 0,
            mem_size: 4096,
            offset: 4096
        },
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

fn open_cooked_pty_pair() -> (std::fs::File, std::fs::File) {
    use std::ffi::CStr;
    use std::os::fd::FromRawFd;

    let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    assert!(
        master_fd >= 0,
        "posix_openpt failed: {}",
        std::io::Error::last_os_error()
    );
    assert_eq!(unsafe { libc::grantpt(master_fd) }, 0);
    assert_eq!(unsafe { libc::unlockpt(master_fd) }, 0);
    let name_ptr = unsafe { libc::ptsname(master_fd) };
    assert!(!name_ptr.is_null(), "ptsname returned null");
    let slave_path = unsafe { CStr::from_ptr(name_ptr) }
        .to_str()
        .unwrap()
        .to_owned();
    let slave_c = std::ffi::CString::new(slave_path).unwrap();
    let slave_fd = unsafe { libc::open(slave_c.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    assert!(
        slave_fd >= 0,
        "open(pty slave) failed: {}",
        std::io::Error::last_os_error()
    );

    // Deliberately put the slave TTY in cooked mode with signal/flow-control/CRLF translation so
    // RawDeviceIo::from_file must switch it to raw mode or binary frames will corrupt/hang.
    let mut tio: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(slave_fd, &mut tio) }, 0);
    tio.c_lflag |= libc::ICANON | libc::ECHO | libc::ISIG;
    tio.c_iflag |= libc::IXON | libc::ICRNL;
    tio.c_oflag |= libc::OPOST;
    assert_eq!(unsafe { libc::tcsetattr(slave_fd, libc::TCSANOW, &tio) }, 0);

    unsafe {
        (
            std::fs::File::from_raw_fd(master_fd),
            std::fs::File::from_raw_fd(slave_fd),
        )
    }
}

fn sample_large_hevc_idr_with_tty_control_bytes(size: usize) -> Vec<u8> {
    let mut b = sample_hevc_idr();
    let pattern: [u8; 10] = [0x03, 0x04, 0x0A, 0x0D, 0x11, 0x13, 0x1A, 0x1C, 0x7F, 0xA5];
    while b.len() < size {
        let take = (size - b.len()).min(pattern.len());
        b.extend_from_slice(&pattern[..take]);
    }
    b
}

enum MockEncode {
    Success,
    StaleOnce,
    Failed { status: u32, shutdown_status: u32 },
}

fn spawn_mock_cranos_nvenc_host<S: Read + Write + Send + 'static>(
    mut stream: S,
    large_idr_len: usize,
    encode: MockEncode,
) -> thread::JoinHandle<Vec<(u16, u32, u64)>> {
    thread::spawn(move || {
        let mut seen = Vec::new();
        let mut next_gen = 100u64;
        let mut bound = [0u64; MAX_SLOTS];
        let mut stale_injected = false;
        let mut hdr = [0u8; 24];
        while stream.read_exact(&mut hdr).is_ok() {
            let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let version = u16::from_le_bytes(hdr[4..6].try_into().unwrap());
            let opcode = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
            let payload_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
            let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
            assert_eq!(magic, CRANOS_NVENC_GUEST_MAGIC);
            assert_eq!(version, CRANOS_NVENC_GUEST_VERSION);

            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                stream.read_exact(&mut payload).unwrap();
            }

            let mut status = 0u32;
            let mut reply_payload = Vec::new();
            match opcode {
                GUEST_OP_HELLO => {
                    seen.push((opcode, 0, 0));
                    reply_payload.extend_from_slice(&(MAX_SLOTS as u32).to_le_bytes());
                    reply_payload.extend_from_slice(&(4u32 * 1024 * 1024).to_le_bytes());
                    reply_payload.extend_from_slice(&1u32.to_le_bytes());
                    reply_payload.extend_from_slice(&0u32.to_le_bytes());
                }
                GUEST_OP_INIT => {
                    seen.push((opcode, 0, 0));
                    bound.fill(0);
                }
                GUEST_OP_BIND_RESOURCE => {
                    let res_handle = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                    let slot_id = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
                    next_gen += 1;
                    bound[slot_id] = next_gen;
                    seen.push((opcode, res_handle, next_gen));
                    reply_payload.extend_from_slice(&next_gen.to_le_bytes());
                }
                GUEST_OP_ENCODE_SLOT => {
                    let slot_id = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
                    let flags = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                    let slot_gen = u64::from_le_bytes(payload[8..16].try_into().unwrap());
                    let frame_index = u64::from_le_bytes(payload[16..24].try_into().unwrap());
                    seen.push((opcode, flags, slot_gen));
                    if let MockEncode::Failed {
                        status: failure, ..
                    } = encode
                    {
                        status = failure;
                    } else if matches!(encode, MockEncode::StaleOnce) && !stale_injected {
                        stale_injected = true;
                        bound[slot_id] = 0;
                        status = 4; // STALE_SLOT
                    } else if bound[slot_id] == 0 || bound[slot_id] != slot_gen {
                        status = 4;
                    } else {
                        let force_idr = (flags & 1) != 0 || frame_index == 0;
                        let bs = if force_idr {
                            if large_idr_len > 0 {
                                sample_large_hevc_idr_with_tty_control_bytes(large_idr_len)
                            } else {
                                sample_hevc_idr()
                            }
                        } else {
                            sample_hevc_pframe()
                        };
                        reply_payload.extend_from_slice(&frame_index.to_le_bytes());
                        reply_payload.extend_from_slice(&(bs.len() as u32).to_le_bytes());
                        reply_payload.extend_from_slice(&1850u32.to_le_bytes());
                        reply_payload.extend_from_slice(
                            &(if force_idr { 3u32 } else { 1u32 }).to_le_bytes(),
                        );
                        reply_payload.extend_from_slice(&0u32.to_le_bytes());
                        reply_payload.extend_from_slice(&bs);
                    }
                }
                GUEST_OP_UNBIND_SLOT => {
                    let slot_id = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
                    bound[slot_id] = 0;
                    seen.push((opcode, slot_id as u32, 0));
                }
                GUEST_OP_SHUTDOWN => {
                    if let MockEncode::Failed {
                        shutdown_status, ..
                    } = encode
                    {
                        status = shutdown_status;
                    }
                    seen.push((opcode, 0, 0));
                }
                other => panic!("unexpected mock CranOS NVENC opcode {other}"),
            }

            let mut rhdr = [0u8; 24];
            rhdr[0..4].copy_from_slice(&CRANOS_NVENC_GUEST_MAGIC.to_le_bytes());
            rhdr[4..6].copy_from_slice(&CRANOS_NVENC_GUEST_VERSION.to_le_bytes());
            rhdr[6..8].copy_from_slice(&opcode.to_le_bytes());
            rhdr[8..12].copy_from_slice(&status.to_le_bytes());
            rhdr[12..16].copy_from_slice(&(reply_payload.len() as u32).to_le_bytes());
            rhdr[16..24].copy_from_slice(&seq.to_le_bytes());
            stream.write_all(&rhdr).unwrap();
            if !reply_payload.is_empty() {
                stream.write_all(&reply_payload).unwrap();
            }
            let _ = stream.flush();
        }
        seen
    })
}

#[test]
fn cranos_nvenc_client_enforces_raw_pty_framing_generations_and_large_frames() {
    let (master, slave) = open_cooked_pty_pair();
    let large_len = 300 * 1024;
    let host = spawn_mock_cranos_nvenc_host(master, large_len, MockEncode::StaleOnce);

    let dev = RawDeviceIo::from_file(slave, Duration::from_secs(3)).unwrap();
    let mut client = CranosNvencClient::from_io(dev).unwrap();
    assert!(client.hello().nvenc_available);
    assert_eq!(client.hello().max_slots, MAX_SLOTS as u32);
    assert_eq!(client.hello().max_bitstream_bytes, 4 * 1024 * 1024);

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

    // Include TTY control bytes inside the resource handle (0x03040A0D) and mem_size/offset.
    let res_handle: u32 = 0x0304_0A0D;
    let slot = NvencSlot {
        slot_id: 1,
        pitch: 0,
        mem_size: 8 << 20,
        offset: 0x0013_0000,
    };
    let gen1 = client.bind_resource(slot, res_handle).unwrap();
    assert_eq!(client.slot_generation(1), Some(gen1));

    // First encode injects STALE_SLOT (status 4), clearing local slot_generation without
    // poisoning the transport.
    let mut bs = Vec::new();
    let stale_err = client.encode_slot(1, 0, true, &mut bs).unwrap_err();
    assert!(
        matches!(stale_err, NvencError::StaleSlot(1)),
        "expected StaleSlot(1), got {stale_err:?}"
    );
    assert_eq!(client.slot_generation(1), None);
    assert!(matches!(
        client.encode_slot(1, 0, true, &mut bs),
        Err(NvencError::InvalidSlot(1))
    ));

    // Rebind receives a fresh monotonic slot_generation and encodes a 300 KiB keyframe containing
    // ^C/^D/\n/\r/XON/XOFF bytes cleanly across the PTY.
    let gen2 = client.bind_resource(slot, res_handle).unwrap();
    assert!(gen2 > gen1);
    let out0 = client.encode_slot(1, 0, true, &mut bs).unwrap();
    assert_eq!(out0.bitstream_bytes, large_len);
    assert_eq!(bs, sample_large_hevc_idr_with_tty_control_bytes(large_len));

    client.unregister_slot(1).unwrap();
    assert_eq!(client.slot_generation(1), None);
    client.shutdown().unwrap();
    drop(client);

    let seen = host.join().unwrap();
    assert_eq!(seen[0], (GUEST_OP_HELLO, 0, 0));
    assert_eq!(seen[1], (GUEST_OP_INIT, 0, 0));
    assert_eq!(seen[2], (GUEST_OP_BIND_RESOURCE, res_handle, gen1));
    assert_eq!(seen[3], (GUEST_OP_ENCODE_SLOT, 1, gen1));
    assert_eq!(seen[4], (GUEST_OP_BIND_RESOURCE, res_handle, gen2));
    assert_eq!(seen[5], (GUEST_OP_ENCODE_SLOT, 1, gen2));
    assert_eq!(seen[6], (GUEST_OP_UNBIND_SLOT, 1, 0));
    assert_eq!(seen[7], (GUEST_OP_SHUTDOWN, 0, 0));
}

#[test]
fn cranos_nvenc_client_rejects_wrong_device_magic_closed() {
    let (client_sock, mut peer_sock) = UnixStream::pair().unwrap();
    let peer = thread::spawn(move || {
        let mut hdr = [0u8; 24];
        peer_sock.read_exact(&mut hdr).unwrap();
        // Reply with wrong magic ("CNVE" instead of "CNVG").
        let mut bad = hdr;
        bad[0..4].copy_from_slice(&NVENC_MAGIC.to_le_bytes());
        peer_sock.write_all(&bad).unwrap();
    });
    let err = CranosNvencClient::from_io(client_sock).err().unwrap();
    assert!(
        matches!(err, NvencError::Malformed(_)),
        "unexpected err: {err:?}"
    );
    let _ = peer.join();
}

#[test]
fn stream_server_and_slot_receiver_deliver_large_frame_over_cranos_nvenc() {
    let sock_path = std::env::temp_dir().join(format!(
        "cranvr-cranos-slot-test-{}-{}.sock",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let receiver = SlotReceiver::bind(&sock_path).unwrap();
    let slot_meta = NvencSlot {
        slot_id: 0,
        pitch: 0,
        mem_size: 8 << 20,
        offset: 0,
    };
    assert!(send_slot_resource(&sock_path, slot_meta, 0).is_err());
    send_slot_resource(&sock_path, slot_meta, 42).unwrap();
    assert!(receiver.has_slot(0));

    let host_id = Identity::generate().unwrap();
    let cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        fps: 90.0,
        eye_width: 1024,
        bitrate_bps: 80_000_000,
        codec: NvencCodec::Hevc,
        tcp_media: true,
        audio: false,
        ..HostConfig::default()
    };
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();
    let host_pub = server.public_key();
    let large_idr_len = 280 * 1024;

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
        let mut frame_rx = FrameReceiver::new();
        let mut frames = Vec::new();
        let _ = link.duplex.read_tcp(|inc| {
            if let Incoming::Media(pkt) = inc {
                if let Ok(Some(unit)) = frame_rx.push(pkt, 1_000_000) {
                    frames.push((unit.meta.frame, unit.meta.key, unit.payload().to_vec()));
                    if frames.len() >= 2 {
                        link.duplex.close();
                    }
                }
            }
        });
        frames
    });

    let init = server.accept_one(None).unwrap();
    let (nv_client_sock, nv_host_sock) = UnixStream::pair().unwrap();
    let nv_host = spawn_mock_cranos_nvenc_host(nv_host_sock, large_idr_len, MockEncode::Success);
    let mut nvenc = CranosNvencClient::from_io(nv_client_sock).unwrap();
    nvenc.init(init).unwrap();

    let mut synced = [0u64; MAX_SLOTS];
    let dummy_drm = std::path::Path::new("/dev/dri/renderD128");
    receiver
        .sync_to_cranos_nvenc(&mut nvenc, dummy_drm, &mut synced)
        .unwrap();
    assert!(nvenc.slot_generation(0).is_some());

    server
        .encode_and_send_slot(&mut nvenc, 0, [Pose::IDENTITY; 2], 1_000_000)
        .unwrap();
    server
        .encode_and_send_slot(&mut nvenc, 0, [Pose::IDENTITY; 2], 1_011_111)
        .unwrap();

    let frames = client_thread.join().unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!((frames[0].0, frames[0].1), (0, true));
    assert_eq!(
        frames[0].2,
        sample_large_hevc_idr_with_tty_control_bytes(large_idr_len)
    );
    assert_eq!((frames[1].0, frames[1].1), (1, false));
    assert_eq!(frames[1].2, sample_hevc_pframe());

    nvenc.shutdown().unwrap();
    drop(nvenc);
    let seen = nv_host.join().unwrap();
    assert!(seen
        .iter()
        .any(|(op, res, _)| *op == GUEST_OP_BIND_RESOURCE && *res == 42));
    server.close_session();
    drop(receiver);
    assert!(!sock_path.exists());
}

fn connect_runtime_client(runtime: &RuntimeLink) -> TcpStream {
    connect_runtime_at(runtime.port(), runtime.token())
}

fn connect_runtime_at(port: u16, token: &str) -> TcpStream {
    let mut rt_client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    rt_client
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut hello = PROTOCOL_VERSION.to_le_bytes().to_vec();
    hello.extend_from_slice(token.as_bytes());
    hello.extend_from_slice(&1u64.to_le_bytes());
    hello.extend_from_slice(&9u16.to_le_bytes());
    hello.extend_from_slice(b"BeatSaber");
    let mut msg_buf = Vec::new();
    append_message(&mut msg_buf, 1, &hello);
    rt_client.write_all(&msg_buf).unwrap();
    assert_eq!(read_message(&mut rt_client).unwrap().0, 2); // HELLO_ACK
    let mut next = read_message(&mut rt_client).unwrap().0;
    if next == 15 {
        // Optional cached VIEW_CONFIG replayed when a headset already connected earlier.
        next = read_message(&mut rt_client).unwrap().0;
    }
    assert_eq!(next, 13); // left profile
    assert_eq!(read_message(&mut rt_client).unwrap().0, 13); // right profile
    rt_client
}

fn f32_le(bytes: &[u8]) -> f32 {
    f32::from_le_bytes(bytes.try_into().unwrap())
}

fn send_runtime_frame_with_eyes(
    rt_client: &mut TcpStream,
    frame_number: u64,
    tracking_ns: u64,
    image_index: u32,
    eye_pos: Option<[[f32; 3]; 2]>,
) {
    // BasaltVR v9 FRAME_READY (kind 7):
    // [u64 frame_number][u64 display_time_ns][u64 tracking_ns][u32 view_count]
    // then views * (u64 swapchain_id, u32 image_index, u32 array_index, 4*i32 rect, 11*f32)
    let mut payload = Vec::new();
    payload.extend_from_slice(&frame_number.to_le_bytes());
    payload.extend_from_slice(&(tracking_ns + 5_000).to_le_bytes());
    payload.extend_from_slice(&tracking_ns.to_le_bytes());
    let views = eye_pos.map_or(0u32, |_| 2);
    payload.extend_from_slice(&views.to_le_bytes());
    if let Some(positions) = eye_pos {
        for (eye, [x, y, z]) in positions.into_iter().enumerate() {
            payload.extend_from_slice(&1u64.to_le_bytes());
            payload.extend_from_slice(&(image_index + eye as u32).to_le_bytes());
            payload.extend_from_slice(&0u32.to_le_bytes());
            for r in [0i32, 0, 1024, 1024] {
                payload.extend_from_slice(&r.to_le_bytes());
            }
            for f in [0.0f32, 0.0, 0.0, 1.0, x, y, z, -0.8, 0.8, 0.8, -0.8] {
                payload.extend_from_slice(&f.to_le_bytes());
            }
        }
    }
    let mut wire = Vec::new();
    append_message(&mut wire, 7, &payload);
    rt_client.write_all(&wire).unwrap();
}

fn send_runtime_frame(rt_client: &mut TcpStream, frame_number: u64, image_index: u32) {
    send_runtime_frame_with_eyes(
        rt_client,
        frame_number,
        frame_number * 11_111,
        image_index,
        Some([[0.0, 1.65, 0.0], [0.0, 1.65, 0.0]]),
    );
}

fn read_frame_consumed(rt_client: &mut TcpStream) -> Option<u64> {
    loop {
        match read_message(rt_client) {
            Ok((17, payload)) => {
                assert_eq!(payload.len(), 8);
                return Some(u64::from_le_bytes(payload[0..8].try_into().unwrap()));
            }
            Ok(_) => continue,
            Err(RuntimeError::Io(err))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return None;
            }
            Err(err) => panic!("unexpected runtime read error: {err:?}"),
        }
    }
}

#[test]
fn cranos_nvenc_pty_enforces_single_absolute_reply_deadline_on_slow_partial_frame() {
    let (mut master, slave) = open_cooked_pty_pair();
    let host = thread::spawn(move || {
        // Answer OP_HELLO immediately so client opens cleanly.
        let mut hdr = [0u8; 24];
        master.read_exact(&mut hdr).unwrap();
        let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
        let mut reply = [0u8; 24 + 16];
        reply[0..4].copy_from_slice(&CRANOS_NVENC_GUEST_MAGIC.to_le_bytes());
        reply[4..6].copy_from_slice(&CRANOS_NVENC_GUEST_VERSION.to_le_bytes());
        reply[6..8].copy_from_slice(&GUEST_OP_HELLO.to_le_bytes());
        reply[12..16].copy_from_slice(&16u32.to_le_bytes());
        reply[16..24].copy_from_slice(&seq.to_le_bytes());
        reply[24..28].copy_from_slice(&(MAX_SLOTS as u32).to_le_bytes());
        reply[28..32].copy_from_slice(&(4u32 * 1024 * 1024).to_le_bytes());
        reply[32..36].copy_from_slice(&1u32.to_le_bytes());
        master.write_all(&reply).unwrap();
        master.flush().unwrap();

        // Read OP_INIT request, then trickle 1 byte every 35 ms (24 * 35 ms = 840 ms > 150 ms
        // absolute RPC deadline, while each gap 35 ms < 150 ms would fool a per-read timeout!).
        master.read_exact(&mut hdr).unwrap();
        let mut init_body = [0u8; 32];
        master.read_exact(&mut init_body).unwrap();
        let init_seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
        let mut init_reply = [0u8; 24];
        init_reply[0..4].copy_from_slice(&CRANOS_NVENC_GUEST_MAGIC.to_le_bytes());
        init_reply[4..6].copy_from_slice(&CRANOS_NVENC_GUEST_VERSION.to_le_bytes());
        init_reply[6..8].copy_from_slice(&GUEST_OP_INIT.to_le_bytes());
        init_reply[16..24].copy_from_slice(&init_seq.to_le_bytes());
        for byte in init_reply {
            thread::sleep(Duration::from_millis(35));
            if master.write_all(&[byte]).is_err() {
                break;
            }
            let _ = master.flush();
        }
    });

    let dev = RawDeviceIo::from_file(slave, Duration::from_millis(150)).unwrap();
    let mut client = CranosNvencClient::from_io(dev).unwrap();
    let started = std::time::Instant::now();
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
    let elapsed = started.elapsed();
    assert!(
        matches!(&err, NvencError::Io(io_err) if io_err.kind() == std::io::ErrorKind::TimedOut),
        "expected absolute deadline TimedOut, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "slow partial frame escaped absolute 150ms deadline (took {elapsed:?})"
    );
    drop(client);
    let _ = host.join();
}

#[test]
fn slot_receiver_never_auto_rebinds_stale_direct_resource_handle_without_fresh_registration() {
    let sock_path = std::path::PathBuf::from(format!("/tmp/cvr-sr-{}.sock", std::process::id()));
    let receiver = SlotReceiver::bind(&sock_path).unwrap();
    let slot_meta = NvencSlot {
        slot_id: 0,
        pitch: 0,
        mem_size: 8 << 20,
        offset: 0,
    };
    send_slot_resource(&sock_path, slot_meta, 77).unwrap();

    let (client_sock, host_sock) = UnixStream::pair().unwrap();
    let host = spawn_mock_cranos_nvenc_host(host_sock, 0, MockEncode::StaleOnce);
    let mut nvenc = CranosNvencClient::from_io(client_sock).unwrap();
    nvenc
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

    let dummy_drm = std::path::Path::new("/dev/dri/renderD128");
    let mut synced = [0u64; MAX_SLOTS];
    receiver
        .sync_to_cranos_nvenc(&mut nvenc, dummy_drm, &mut synced)
        .unwrap();
    assert!(nvenc.slot_generation(0).is_some());

    // Simulate host STALE_SLOT invalidating slot 0.
    let mut bs = Vec::new();
    assert!(matches!(
        nvenc.encode_slot(0, 0, true, &mut bs),
        Err(NvencError::StaleSlot(0))
    ));
    assert_eq!(nvenc.slot_generation(0), None);

    // Syncing WITHOUT a fresh producer registration MUST NOT rebind numeric handle 77!
    receiver
        .sync_to_cranos_nvenc(&mut nvenc, dummy_drm, &mut synced)
        .unwrap();
    assert_eq!(nvenc.slot_generation(0), None);

    // Wrong expected generation MUST NOT evict the slot.
    assert!(!receiver.invalidate_resource_slot(0, synced[0].wrapping_add(1)));
    assert!(receiver.has_slot(0));

    // Matching expected generation evicts the stale resource slot so a fresh session cannot bind it.
    assert!(receiver.invalidate_resource_slot(0, synced[0]));
    assert!(!receiver.has_slot(0));
    receiver
        .sync_to_cranos_nvenc(&mut nvenc, dummy_drm, &mut synced)
        .unwrap();
    assert_eq!(nvenc.slot_generation(0), None);

    // Fresh producer registration binds cleanly and succeeds.
    send_slot_resource(&sock_path, slot_meta, 78).unwrap();
    receiver
        .sync_to_cranos_nvenc(&mut nvenc, dummy_drm, &mut synced)
        .unwrap();
    assert!(nvenc.slot_generation(0).is_some());
    nvenc.encode_slot(0, 1, true, &mut bs).unwrap();
    assert!(!bs.is_empty());

    nvenc.shutdown().unwrap();
    drop(nvenc);
    let seen = host.join().unwrap();
    let binds: Vec<u32> = seen
        .iter()
        .filter(|(op, _, _)| *op == GUEST_OP_BIND_RESOURCE)
        .map(|(_, res, _)| *res)
        .collect();
    assert_eq!(binds, vec![77, 78]);
    drop(receiver);
    assert!(!sock_path.exists());
}

#[test]
fn run_session_loop_retires_safe_frames_once_and_withholds_ambiguous_timeout() {
    let dir = std::path::PathBuf::from(format!("/tmp/cvr-lc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("slots.sock");
    let slots = SlotReceiver::bind(&sock_path).unwrap();
    let (runtime, rx) = RuntimeLink::start(dir.join("control.txt"), (1024, 1024), 90).unwrap();
    let runtime = Arc::new(runtime);
    let mut rt_client = connect_runtime_client(&runtime);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        GameEvent::Connected { .. }
    ));

    let slot_meta = NvencSlot {
        slot_id: 0,
        pitch: 0,
        mem_size: 8 << 20,
        offset: 0,
    };
    let dummy_drm = std::path::Path::new("/dev/dri/renderD128");

    let start_pair = |tcp_media: bool| {
        let host_id = Identity::generate().unwrap();
        let cfg = HostConfig {
            bind_addr: ([127, 0, 0, 1], 0).into(),
            fps: 90.0,
            eye_width: 1024,
            bitrate_bps: 80_000_000,
            codec: NvencCodec::Hevc,
            tcp_media,
            audio: false,
            ..HostConfig::default()
        };
        let mut server = StreamServer::bind(cfg, host_id).unwrap();
        let addr = server.local_addr().unwrap();
        let host_pub = server.public_key();
        let client_handle = thread::spawn(move || {
            let client_id = Identity::generate().unwrap();
            ClientLink::connect(
                addr,
                &quest_caps(),
                &client_id,
                Some(host_pub),
                Duration::from_secs(3),
            )
            .unwrap()
        });
        let init = server.accept_one(Some(Arc::clone(&runtime))).unwrap();
        let client_link = client_handle.join().unwrap();
        (server, init, client_link)
    };

    // A supervisor timeout can arrive as a complete error reply while the GPU still reads the slot.
    for (number, status, shutdown_status) in [(91, 6, 6), (92, 6, 0), (93, 2, 2), (94, 99, 6)] {
        let (mut server, init, _client_link) = start_pair(true);
        let (guest, host) = UnixStream::pair().unwrap();
        let worker = spawn_mock_cranos_nvenc_host(
            host,
            0,
            MockEncode::Failed {
                status,
                shutdown_status,
            },
        );
        let mut nvenc = CranosNvencClient::from_io(guest).unwrap();
        nvenc.init(init).unwrap();
        send_slot_resource(&sock_path, slot_meta, 500).unwrap();
        send_runtime_frame(&mut rt_client, number, 0);
        let outcome = run_session_loop(
            &mut server,
            &runtime,
            &rx,
            &slots,
            &mut nvenc,
            |client, synced| slots.sync_to_cranos_nvenc(client, dummy_drm, synced),
            |client| client.shutdown().is_ok(),
        );
        let retired = shutdown_status == 0;
        assert_eq!(
            read_frame_consumed(&mut rt_client),
            retired.then_some(number)
        );
        assert_eq!(
            outcome,
            SessionOutcome::AmbiguousEncodeError {
                frame_number: number,
                retired
            }
        );
        drop(nvenc);
        worker.join().unwrap();
        server.close_session();
    }

    // A stale slot needs a new registration. An invalid request can retire immediately.
    {
        let (mut server, init, _client_link) = start_pair(true);
        send_slot_resource(&sock_path, slot_meta, 501).unwrap();
        let (nv_c, mut nv_h) = UnixStream::pair().unwrap();
        let host_thr = thread::spawn(move || {
            let mut hdr = [0u8; 24];
            let mut gen_id = 10u64;
            let mut encode_calls = 0u32;
            while nv_h.read_exact(&mut hdr).is_ok() {
                let op = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
                let len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
                let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
                let mut body = vec![0u8; len];
                if len > 0 {
                    nv_h.read_exact(&mut body).unwrap();
                }
                let mut status = 0u32;
                let mut out = Vec::new();
                match op {
                    GUEST_OP_HELLO => {
                        out.extend_from_slice(&(MAX_SLOTS as u32).to_le_bytes());
                        out.extend_from_slice(&(4u32 * 1024 * 1024).to_le_bytes());
                        out.extend_from_slice(&1u32.to_le_bytes());
                        out.extend_from_slice(&0u32.to_le_bytes());
                    }
                    GUEST_OP_INIT | GUEST_OP_UNBIND_SLOT | GUEST_OP_SHUTDOWN => {}
                    GUEST_OP_BIND_RESOURCE => {
                        gen_id += 1;
                        out.extend_from_slice(&gen_id.to_le_bytes());
                    }
                    GUEST_OP_ENCODE_SLOT => {
                        encode_calls += 1;
                        let frame_idx = u64::from_le_bytes(body[16..24].try_into().unwrap());
                        match encode_calls {
                            1 => status = 4, // STALE_SLOT
                            2 => {
                                let bs = sample_hevc_idr();
                                out.extend_from_slice(&frame_idx.to_le_bytes());
                                out.extend_from_slice(&(bs.len() as u32).to_le_bytes());
                                out.extend_from_slice(&1200u32.to_le_bytes());
                                out.extend_from_slice(&3u32.to_le_bytes());
                                out.extend_from_slice(&0u32.to_le_bytes());
                                out.extend_from_slice(&bs);
                            }
                            _ => status = 1, // INVALID
                        }
                    }
                    _ => unreachable!(),
                }
                let mut rhdr = [0u8; 24];
                rhdr[0..4].copy_from_slice(&CRANOS_NVENC_GUEST_MAGIC.to_le_bytes());
                rhdr[4..6].copy_from_slice(&CRANOS_NVENC_GUEST_VERSION.to_le_bytes());
                rhdr[6..8].copy_from_slice(&op.to_le_bytes());
                rhdr[8..12].copy_from_slice(&status.to_le_bytes());
                rhdr[12..16].copy_from_slice(&(out.len() as u32).to_le_bytes());
                rhdr[16..24].copy_from_slice(&seq.to_le_bytes());
                nv_h.write_all(&rhdr).unwrap();
                if !out.is_empty() {
                    nv_h.write_all(&out).unwrap();
                }
            }
        });
        let mut nvenc = CranosNvencClient::from_io(nv_c).unwrap();
        nvenc.init(init).unwrap();

        let rt_clone = Arc::clone(&runtime);
        let loop_thr = thread::spawn(move || {
            let outcome = run_session_loop(
                &mut server,
                &rt_clone,
                &rx,
                &slots,
                &mut nvenc,
                |c, synced| slots.sync_to_cranos_nvenc(c, dummy_drm, synced),
                |_| false,
            );
            (outcome, server, rx, slots, nvenc)
        });

        // Frame 101 hits STALE_SLOT -> retired immediately, stale slot evicted.
        send_runtime_frame(&mut rt_client, 101, 0);
        assert_eq!(read_frame_consumed(&mut rt_client), Some(101));

        // Fresh producer registration enables frame 102 -> encodes & retires once.
        send_slot_resource(&sock_path, slot_meta, 502).unwrap();
        send_runtime_frame(&mut rt_client, 102, 0);
        assert_eq!(read_frame_consumed(&mut rt_client), Some(102));

        // CranOS rejects frame 103 before submission.
        send_runtime_frame(&mut rt_client, 103, 0);
        assert_eq!(read_frame_consumed(&mut rt_client), Some(103));
        assert_eq!(read_frame_consumed(&mut rt_client), None);

        let (outcome, mut server, rx_back, slots_back, nvenc) = loop_thr.join().unwrap();
        assert_eq!(outcome, SessionOutcome::EncodeRejected);
        drop(nvenc);
        let _ = host_thr.join();
        server.close_session();

        // Case 2: Network failure AFTER NVENC completes still retires frame 201 once.
        let (mut server2, init2, client_link2) = start_pair(true);
        let (nv_c2, mut nv_h2) = UnixStream::pair().unwrap();
        let host_thr2 = thread::spawn(move || {
            let mut hdr = [0u8; 24];
            let mut client_opt = Some(client_link2);
            let mut encoded_frames = 0u32;
            while nv_h2.read_exact(&mut hdr).is_ok() {
                let op = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
                let len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
                let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
                let mut body = vec![0u8; len];
                if len > 0 {
                    nv_h2.read_exact(&mut body).unwrap();
                }
                let mut out = Vec::new();
                if op == GUEST_OP_HELLO {
                    out.extend_from_slice(&(MAX_SLOTS as u32).to_le_bytes());
                    out.extend_from_slice(&(4u32 * 1024 * 1024).to_le_bytes());
                    out.extend_from_slice(&1u32.to_le_bytes());
                    out.extend_from_slice(&0u32.to_le_bytes());
                } else if op == GUEST_OP_BIND_RESOURCE {
                    out.extend_from_slice(&700u64.to_le_bytes());
                } else if op == GUEST_OP_ENCODE_SLOT {
                    encoded_frames += 1;
                    // Drop the headset link mid-encode so encode_slot succeeds and releases the
                    // swapchain slot, then network transmission fails cleanly.
                    if let Some(link) = client_opt.take() {
                        link.duplex.close();
                        drop(link);
                        thread::sleep(Duration::from_millis(30));
                    }
                    let frame_idx = u64::from_le_bytes(body[16..24].try_into().unwrap());
                    let bs = sample_hevc_idr();
                    out.extend_from_slice(&frame_idx.to_le_bytes());
                    out.extend_from_slice(&(bs.len() as u32).to_le_bytes());
                    out.extend_from_slice(&1100u32.to_le_bytes());
                    out.extend_from_slice(&3u32.to_le_bytes());
                    out.extend_from_slice(&0u32.to_le_bytes());
                    out.extend_from_slice(&bs);
                }
                let mut rhdr = [0u8; 24];
                rhdr[0..4].copy_from_slice(&CRANOS_NVENC_GUEST_MAGIC.to_le_bytes());
                rhdr[4..6].copy_from_slice(&CRANOS_NVENC_GUEST_VERSION.to_le_bytes());
                rhdr[6..8].copy_from_slice(&op.to_le_bytes());
                rhdr[12..16].copy_from_slice(&(out.len() as u32).to_le_bytes());
                rhdr[16..24].copy_from_slice(&seq.to_le_bytes());
                nv_h2.write_all(&rhdr).unwrap();
                if !out.is_empty() {
                    nv_h2.write_all(&out).unwrap();
                }
            }
            encoded_frames
        });
        let mut nvenc2 = CranosNvencClient::from_io(nv_c2).unwrap();
        nvenc2.init(init2).unwrap();
        send_slot_resource(&sock_path, slot_meta, 503).unwrap();

        let rt_clone2 = Arc::clone(&runtime);
        let loop_thr2 = thread::spawn(move || {
            let outcome = run_session_loop(
                &mut server2,
                &rt_clone2,
                &rx_back,
                &slots_back,
                &mut nvenc2,
                |c, synced| slots_back.sync_to_cranos_nvenc(c, dummy_drm, synced),
                |_| false,
            );
            (outcome, server2, rx_back, slots_back, nvenc2)
        });
        send_runtime_frame(&mut rt_client, 201, 0);
        assert_eq!(read_frame_consumed(&mut rt_client), Some(201));
        assert_eq!(read_frame_consumed(&mut rt_client), None);
        let (outcome2, mut server2, rx_back2, slots_back2, nvenc2) = loop_thr2.join().unwrap();
        assert_eq!(outcome2, SessionOutcome::NetworkFailed);
        drop(nvenc2);
        assert_eq!(host_thr2.join().unwrap(), 1);
        server2.close_session();

        // Case 3: Ambiguous NVENC timeout without confirmed teardown MUST NOT retire frame 301.
        let (mut server3, init3, _client_link3) = start_pair(true);
        let (mut master3, slave3) = open_cooked_pty_pair();
        let hang_thr = thread::spawn(move || {
            let mut hdr = [0u8; 24];
            while master3.read_exact(&mut hdr).is_ok() {
                let op = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
                let len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
                let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
                let mut body = vec![0u8; len];
                if len > 0 {
                    master3.read_exact(&mut body).unwrap();
                }
                if op == GUEST_OP_ENCODE_SLOT {
                    // Hang without replying -> client hits absolute timeout ambiguously.
                    thread::sleep(Duration::from_millis(400));
                    break;
                }
                let mut out = Vec::new();
                if op == GUEST_OP_HELLO {
                    out.extend_from_slice(&(MAX_SLOTS as u32).to_le_bytes());
                    out.extend_from_slice(&(4u32 * 1024 * 1024).to_le_bytes());
                    out.extend_from_slice(&1u32.to_le_bytes());
                    out.extend_from_slice(&0u32.to_le_bytes());
                } else if op == GUEST_OP_BIND_RESOURCE {
                    out.extend_from_slice(&999u64.to_le_bytes());
                }
                let mut rhdr = [0u8; 24];
                rhdr[0..4].copy_from_slice(&CRANOS_NVENC_GUEST_MAGIC.to_le_bytes());
                rhdr[4..6].copy_from_slice(&CRANOS_NVENC_GUEST_VERSION.to_le_bytes());
                rhdr[6..8].copy_from_slice(&op.to_le_bytes());
                rhdr[12..16].copy_from_slice(&(out.len() as u32).to_le_bytes());
                rhdr[16..24].copy_from_slice(&seq.to_le_bytes());
                master3.write_all(&rhdr).unwrap();
                if !out.is_empty() {
                    master3.write_all(&out).unwrap();
                }
                let _ = master3.flush();
            }
        });
        let dev3 = RawDeviceIo::from_file(slave3, Duration::from_millis(120)).unwrap();
        let mut nvenc3 = CranosNvencClient::from_io(dev3).unwrap();
        nvenc3.init(init3).unwrap();
        send_slot_resource(&sock_path, slot_meta, 504).unwrap();

        let rt_clone3 = Arc::clone(&runtime);
        let loop_thr3 = thread::spawn(move || {
            let outcome = run_session_loop(
                &mut server3,
                &rt_clone3,
                &rx_back2,
                &slots_back2,
                &mut nvenc3,
                |c, synced| slots_back2.sync_to_cranos_nvenc(c, dummy_drm, synced),
                |_| false,
            );
            (outcome, server3, nvenc3)
        });
        send_runtime_frame(&mut rt_client, 301, 0);
        let (outcome3, mut server3, nvenc3) = loop_thr3.join().unwrap();
        assert_eq!(
            outcome3,
            SessionOutcome::AmbiguousEncodeError {
                frame_number: 301,
                retired: false
            }
        );
        // Runtime MUST NOT have received FrameConsumed for the timed-out in-flight frame!
        assert_eq!(read_frame_consumed(&mut rt_client), None);
        drop(nvenc3);
        let _ = hang_thr.join();
        server3.close_session();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unix_worker_status_4_exits_as_encode_rejected_not_stale_slot() {
    let dir = std::path::PathBuf::from(format!("/tmp/cvr-ux4-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("slots.sock");
    let slots = SlotReceiver::bind(&sock_path).unwrap();
    let (runtime, rx) = RuntimeLink::start(dir.join("control.txt"), (1024, 1024), 90).unwrap();
    let runtime = Arc::new(runtime);
    let mut rt_client = connect_runtime_client(&runtime);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        GameEvent::Connected { .. }
    ));

    let tmp_file = std::fs::File::open("/dev/null").unwrap();
    send_slot_fd(
        &sock_path,
        NvencSlot {
            slot_id: 0,
            pitch: 0,
            mem_size: 8 << 20,
            offset: 0,
        },
        tmp_file.as_raw_fd(),
    )
    .unwrap();

    let host_id = Identity::generate().unwrap();
    let cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        fps: 90.0,
        eye_width: 1024,
        bitrate_bps: 80_000_000,
        codec: NvencCodec::Hevc,
        tcp_media: true,
        audio: false,
        ..HostConfig::default()
    };
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();
    let host_pub = server.public_key();
    let client_handle = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap()
    });
    let init = server.accept_one(Some(Arc::clone(&runtime))).unwrap();
    let _client_link = client_handle.join().unwrap();

    // Mock UNIX worker returning status = 4 (CRANOS_NVENC_ERR_ENCODE) on OP_ENCODE_SLOT.
    let (nv_c, mut nv_w) = UnixStream::pair().unwrap();
    let worker = thread::spawn(move || {
        let mut hdr = [0u8; 24];
        while nv_w.read_exact(&mut hdr).is_ok() {
            let op = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
            let len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
            let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
            let mut body = vec![0u8; len];
            if len > 0 {
                nv_w.read_exact(&mut body).unwrap();
            }
            let status = if op == OP_ENCODE_SLOT { 4u32 } else { 0u32 };
            let mut rhdr = [0u8; 24];
            rhdr[0..4].copy_from_slice(&NVENC_MAGIC.to_le_bytes());
            rhdr[4..6].copy_from_slice(&NVENC_VERSION.to_le_bytes());
            rhdr[6..8].copy_from_slice(&op.to_le_bytes());
            rhdr[8..12].copy_from_slice(&status.to_le_bytes());
            rhdr[16..24].copy_from_slice(&seq.to_le_bytes());
            nv_w.write_all(&rhdr).unwrap();
        }
    });
    let mut nvenc = NvencClient::from_stream(nv_c, Duration::from_secs(2)).unwrap();
    nvenc.init(init).unwrap();

    let rt_clone = Arc::clone(&runtime);
    let loop_thr = thread::spawn(move || {
        let outcome = run_session_loop(
            &mut server,
            &rt_clone,
            &rx,
            &slots,
            &mut nvenc,
            |c, synced| slots.sync_to_nvenc(c, synced),
            |_| false,
        );
        (outcome, server, nvenc)
    });

    send_runtime_frame(&mut rt_client, 401, 0);
    assert_eq!(read_frame_consumed(&mut rt_client), Some(401));
    assert_eq!(read_frame_consumed(&mut rt_client), None);

    let (outcome, mut server, nvenc) = loop_thr.join().unwrap();
    assert_eq!(outcome, SessionOutcome::EncodeRejected);
    drop(nvenc);
    let _ = worker.join();
    server.close_session();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stale_slot_reply_preserves_replacement_registration_arriving_mid_encode() {
    let dir = std::path::PathBuf::from(format!("/tmp/cvr-rep-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("slots.sock");
    let slots = SlotReceiver::bind(&sock_path).unwrap();
    let (runtime, rx) = RuntimeLink::start(dir.join("control.txt"), (1024, 1024), 90).unwrap();
    let runtime = Arc::new(runtime);
    let mut rt_client = connect_runtime_client(&runtime);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        GameEvent::Connected { .. }
    ));

    let slot_meta = NvencSlot {
        slot_id: 0,
        pitch: 0,
        mem_size: 8 << 20,
        offset: 0,
    };
    send_slot_resource(&sock_path, slot_meta, 801).unwrap();

    let host_id = Identity::generate().unwrap();
    let cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        fps: 90.0,
        eye_width: 1024,
        bitrate_bps: 80_000_000,
        codec: NvencCodec::Hevc,
        tcp_media: true,
        audio: false,
        ..HostConfig::default()
    };
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();
    let host_pub = server.public_key();
    let client_handle = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap()
    });
    let init = server.accept_one(Some(Arc::clone(&runtime))).unwrap();
    let client_link = client_handle.join().unwrap();

    // When the first OP_ENCODE_SLOT arrives, register replacement res_handle 802 on SlotReceiver
    // BEFORE replying STALE_SLOT to the previous encode. The replacement MUST NOT be evicted!
    let sock_for_host = sock_path.clone();
    let (nv_c, mut nv_h) = UnixStream::pair().unwrap();
    let host_thr = thread::spawn(move || {
        let mut hdr = [0u8; 24];
        let mut bound_handles = Vec::new();
        let mut gen_id = 50u64;
        let mut encode_calls = 0u32;
        while nv_h.read_exact(&mut hdr).is_ok() {
            let op = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
            let len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
            let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
            let mut body = vec![0u8; len];
            if len > 0 {
                nv_h.read_exact(&mut body).unwrap();
            }
            let mut status = 0u32;
            let mut out = Vec::new();
            match op {
                GUEST_OP_HELLO => {
                    out.extend_from_slice(&(MAX_SLOTS as u32).to_le_bytes());
                    out.extend_from_slice(&(4u32 * 1024 * 1024).to_le_bytes());
                    out.extend_from_slice(&1u32.to_le_bytes());
                    out.extend_from_slice(&0u32.to_le_bytes());
                }
                GUEST_OP_INIT | GUEST_OP_UNBIND_SLOT | GUEST_OP_SHUTDOWN => {}
                GUEST_OP_BIND_RESOURCE => {
                    let rh = u32::from_le_bytes(body[0..4].try_into().unwrap());
                    bound_handles.push(rh);
                    gen_id += 1;
                    out.extend_from_slice(&gen_id.to_le_bytes());
                }
                GUEST_OP_ENCODE_SLOT => {
                    encode_calls += 1;
                    if encode_calls == 1 {
                        // Producer registers replacement resource 802 mid-encode.
                        send_slot_resource(&sock_for_host, slot_meta, 802).unwrap();
                        status = 4; // STALE_SLOT for the old 801 encode
                    } else {
                        let frame_idx = u64::from_le_bytes(body[16..24].try_into().unwrap());
                        let bs = sample_hevc_idr();
                        out.extend_from_slice(&frame_idx.to_le_bytes());
                        out.extend_from_slice(&(bs.len() as u32).to_le_bytes());
                        out.extend_from_slice(&1000u32.to_le_bytes());
                        out.extend_from_slice(&3u32.to_le_bytes());
                        out.extend_from_slice(&0u32.to_le_bytes());
                        out.extend_from_slice(&bs);
                    }
                }
                _ => unreachable!(),
            }
            let mut rhdr = [0u8; 24];
            rhdr[0..4].copy_from_slice(&CRANOS_NVENC_GUEST_MAGIC.to_le_bytes());
            rhdr[4..6].copy_from_slice(&CRANOS_NVENC_GUEST_VERSION.to_le_bytes());
            rhdr[6..8].copy_from_slice(&op.to_le_bytes());
            rhdr[8..12].copy_from_slice(&status.to_le_bytes());
            rhdr[12..16].copy_from_slice(&(out.len() as u32).to_le_bytes());
            rhdr[16..24].copy_from_slice(&seq.to_le_bytes());
            nv_h.write_all(&rhdr).unwrap();
            if !out.is_empty() {
                nv_h.write_all(&out).unwrap();
            }
        }
        bound_handles
    });

    let mut nvenc = CranosNvencClient::from_io(nv_c).unwrap();
    nvenc.init(init).unwrap();
    let dummy_drm = std::path::Path::new("/dev/dri/renderD128");
    let rt_clone = Arc::clone(&runtime);
    let loop_thr = thread::spawn(move || {
        let outcome = run_session_loop(
            &mut server,
            &rt_clone,
            &rx,
            &slots,
            &mut nvenc,
            |c, synced| slots.sync_to_cranos_nvenc(c, dummy_drm, synced),
            |_| false,
        );
        (outcome, server, slots, nvenc)
    });

    // Frame 501 hits STALE_SLOT after replacement 802 was registered -> retired, 802 preserved!
    send_runtime_frame(&mut rt_client, 501, 0);
    assert_eq!(read_frame_consumed(&mut rt_client), Some(501));

    // Frame 502 binds 802 automatically and encodes cleanly without any re-registration!
    send_runtime_frame(&mut rt_client, 502, 0);
    assert_eq!(read_frame_consumed(&mut rt_client), Some(502));

    // Wait for the encoded frame to reach the headset before closing the client link so closing
    // never races with `send_unit` after early swapchain retirement.
    let mut framer = FrameReceiver::new();
    let mut received_frame = false;
    let _ = client_link.duplex.read_tcp(|inc| {
        if let Incoming::Media(shard) = inc {
            if framer.push(shard, 0).ok().flatten().is_some() {
                received_frame = true;
                client_link.duplex.close();
            }
        }
    });
    assert!(received_frame, "headset must receive frame 502");
    drop(rt_client);
    let (outcome, mut server, slots, nvenc) = loop_thr.join().unwrap();
    assert_eq!(outcome, SessionOutcome::NetworkFailed);
    assert!(slots.has_slot(0));
    assert_eq!(server.stats().frames_sent, 1);
    drop(nvenc);
    let bound_handles = host_thr.join().unwrap();
    assert_eq!(bound_handles, vec![801, 802]);
    server.close_session();
    drop(slots);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn runtime_link_set_view_size_atomically_updates_control_file() {
    let dir = std::env::temp_dir().join(format!(
        "cranvr-viewsize-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let control = dir.join("control.txt");
    let (runtime, _rx) = RuntimeLink::start(&control, (1024, 1072), 90).unwrap();
    let initial = std::fs::read_to_string(&control).unwrap();
    assert_eq!(
        initial,
        format!("{} {} 1024 1072 90\n", runtime.port(), runtime.token())
    );

    runtime.set_view_size((1024, 1094), 72).unwrap();
    let updated = std::fs::read_to_string(&control).unwrap();
    assert_eq!(
        updated,
        format!("{} {} 1024 1094 72\n", runtime.port(), runtime.token())
    );
    assert!(!control.with_extension("tmp").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn audio_receiver_negotiates_and_forwards_pcm_across_reconnect_and_focus() {
    let dir = std::env::temp_dir().join(format!(
        "cranvr-audio-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("audio.sock");

    let cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        tcp_media: true,
        audio: true,
        ..HostConfig::default()
    };
    let host_id = Identity::generate().unwrap();
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();
    let host_pub = server.public_key();

    let receiver = AudioReceiver::bind(&sock_path, server.audio_slot()).unwrap();
    let sender = UnixDatagram::unbound().unwrap();

    // Datagrams sent before any headset connects are counted as received and safely dropped.
    let pre_pcm = vec![0x11u8; AUDIO_FRAMES_PER_DATAGRAM * AUDIO_BYTES_PER_FRAME];
    sender.send_to(&pre_pcm, &sock_path).unwrap();
    for _ in 0..40 {
        if receiver.datagrams_received() >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(receiver.datagrams_received(), 1);
    assert_eq!(receiver.frames_forwarded(), 0);

    // Session 1: verify AudioFormat::HOST_CAPTURE negotiation, 10 ms -> two 5 ms chunks,
    // focus gating, and clean reconnect sequence reset.
    let expected_10ms: Vec<u8> = (0..(AUDIO_FRAMES_PER_DATAGRAM * 2 * AUDIO_BYTES_PER_FRAME))
        .map(|i| (i & 0xFF) as u8)
        .collect();
    let expected_after_reconnect: Vec<u8> =
        vec![0x5Au8; AUDIO_FRAMES_PER_DATAGRAM * AUDIO_BYTES_PER_FRAME];

    let client1 = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();
        let negotiated_audio = link.welcome.stream.audio;
        let mut received: Vec<(u32, u64, Vec<u8>)> = Vec::new();
        let _ = link.duplex.read_tcp(|inc| {
            if let Incoming::Datagram(HostDatagram::Audio(a)) = inc {
                received.push((a.sequence, a.host_time, a.pcm));
                if received.len() == 2 {
                    let _ = link.duplex.send_control(&ClientMsg::Focus(Focus::Hidden));
                }
            }
        });
        (negotiated_audio, received)
    });

    let _init1 = server.accept_one(None).unwrap();
    sender.send_to(&expected_10ms, &sock_path).unwrap();
    for _ in 0..100 {
        if receiver.frames_forwarded() >= (AUDIO_FRAMES_PER_DATAGRAM * 2) as u64 {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    // Give the server TCP reader time to observe Focus::Hidden, then confirm audio drops
    // while unfocused and resumes on a fresh session with sequence reset to 0.
    thread::sleep(Duration::from_millis(40));
    let unfocused_pcm = vec![0xEEu8; AUDIO_FRAMES_PER_DATAGRAM * AUDIO_BYTES_PER_FRAME];
    sender.send_to(&unfocused_pcm, &sock_path).unwrap();
    thread::sleep(Duration::from_millis(30));
    assert_eq!(
        receiver.frames_forwarded(),
        (AUDIO_FRAMES_PER_DATAGRAM * 2) as u64
    );

    server.close_session();
    let (negotiated_audio, packets1) = client1.join().unwrap();
    assert_eq!(negotiated_audio, Some(AudioFormat::HOST_CAPTURE));
    assert_eq!(packets1.len(), 2);
    assert_eq!(packets1[0].0, 0);
    assert_eq!(packets1[1].0, 1);
    assert!(packets1[1].1 >= packets1[0].1);
    let mut joined = Vec::new();
    joined.extend_from_slice(&packets1[0].2);
    joined.extend_from_slice(&packets1[1].2);
    assert_eq!(joined, expected_10ms);

    let client2 = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();
        let mut first = None;
        let _ = link.duplex.read_tcp(|inc| {
            if let Incoming::Datagram(HostDatagram::Audio(a)) = inc {
                first = Some((a.sequence, a.pcm));
                link.duplex.close();
            }
        });
        first
    });
    let _init2 = server.accept_one(None).unwrap();
    sender
        .send_to(&expected_after_reconnect, &sock_path)
        .unwrap();
    let pkt2 = client2
        .join()
        .unwrap()
        .expect("session 2 should receive audio");
    assert_eq!(
        pkt2.0, 0,
        "new headset session must reset audio sequence to 0"
    );
    assert_eq!(pkt2.1, expected_after_reconnect);

    server.close_session();
    drop(receiver);
    assert!(
        !sock_path.exists(),
        "AudioReceiver::drop must remove its socket"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_session_loop_exits_promptly_when_headset_disconnects_before_first_frame() {
    let dir = std::env::temp_dir().join(format!(
        "cranvr-idle-disconnect-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ctrl_path = dir.join("ctrl.txt");
    let slot_sock = dir.join("slots.sock");

    let host_id = Identity::generate().unwrap();
    let host_pub = host_id.public_key();
    let mut cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        tcp_media: true,
        ..HostConfig::default()
    };
    cfg.fps = 90.0;
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();

    let (runtime, rx) = RuntimeLink::start(&ctrl_path, (1024, 1024), 90).unwrap();
    let runtime = Arc::new(runtime);
    let slots = SlotReceiver::bind(&slot_sock).unwrap();

    let (master, slave) = open_cooked_pty_pair();
    let host_mock = spawn_mock_cranos_nvenc_host(master, 0, MockEncode::Success);
    let dev = RawDeviceIo::from_file(slave, Duration::from_secs(3)).unwrap();
    let mut nvenc = CranosNvencClient::from_io(dev).unwrap();

    let client = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(80));
        let _ = link.duplex.send_control(&ClientMsg::Bye);
        link.duplex.close();
    });

    let init = server.accept_one(Some(Arc::clone(&runtime))).unwrap();
    nvenc.init(init).unwrap();

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let loop_thread = thread::spawn(move || {
        let outcome = run_session_loop(
            &mut server,
            &runtime,
            &rx,
            &slots,
            &mut nvenc,
            |_, _| Ok(()),
            |c| c.shutdown().is_ok(),
        );
        let _ = done_tx.send(outcome);
        let _ = nvenc.shutdown();
        server.close_session();
    });

    let outcome = done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("run_session_loop hung after idle headset disconnect");
    assert_eq!(outcome, SessionOutcome::NetworkFailed);

    loop_thread.join().unwrap();
    client.join().unwrap();
    let _ = host_mock.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn runtime_link_replays_initial_headset_view_config_to_late_connecting_runtime() {
    let dir = std::env::temp_dir().join(format!(
        "cranvr-view-config-replay-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ctrl_path = dir.join("ctrl.txt");

    let host_id = Identity::generate().unwrap();
    let host_pub = host_id.public_key();
    let mut cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        tcp_media: true,
        ..HostConfig::default()
    };
    cfg.fps = 90.0;
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();

    let (runtime, _rx) = RuntimeLink::start(&ctrl_path, (1024, 1024), 90).unwrap();
    let runtime = Arc::new(runtime);

    let mut caps = quest_caps();
    caps.views.eye_pose[0].position = [-0.0315, 0.0, 0.0];
    caps.views.eye_pose[1].position = [0.0315, 0.0, 0.0];
    caps.views.fov[0] = Fov { left: -0.94, right: 0.70, up: 0.77, down: -0.96 };
    caps.views.fov[1] = Fov { left: -0.70, right: 0.94, up: 0.77, down: -0.96 };
    let expected_caps = caps.clone();

    let (close_tx, close_rx) = std::sync::mpsc::channel::<()>();
    let client = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &caps,
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();
        let _ = close_rx.recv_timeout(Duration::from_secs(3));
        link.duplex.close();
    });

    // Headset connects BEFORE the game/SteamVR runtime connects to RuntimeLink.
    let _init = server.accept_one(Some(Arc::clone(&runtime))).unwrap();

    // Now the runtime connects and sends HELLO; it must immediately receive HELLO_ACK + VIEW_CONFIG.
    let mut rt_sock = TcpStream::connect(("127.0.0.1", runtime.port())).unwrap();
    rt_sock
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut hello = PROTOCOL_VERSION.to_le_bytes().to_vec();
    hello.extend_from_slice(runtime.token().as_bytes());
    hello.extend_from_slice(&1u64.to_le_bytes());
    hello.extend_from_slice(&0u16.to_le_bytes());
    let mut buf = Vec::new();
    append_message(&mut buf, 1, &hello);
    rt_sock.write_all(&buf).unwrap();

    assert_eq!(read_message(&mut rt_sock).unwrap().0, 2); // HELLO_ACK
    let (vc_kind, vc_payload) = read_message(&mut rt_sock).unwrap();
    assert_eq!(vc_kind, 15, "late-connecting runtime must immediately receive cached VIEW_CONFIG");
    assert_eq!(vc_payload.len(), 36);
    let ipd = f32::from_le_bytes(vc_payload[0..4].try_into().unwrap());
    let left_fov_left = f32::from_le_bytes(vc_payload[4..8].try_into().unwrap());
    let right_fov_right = f32::from_le_bytes(vc_payload[24..28].try_into().unwrap());
    assert!((ipd - 0.063).abs() < 1e-5, "unexpected ipd {ipd}");
    assert!((left_fov_left - expected_caps.views.fov[0].left).abs() < 1e-6);
    assert!((right_fov_right - expected_caps.views.fov[1].right).abs() < 1e-6);
    assert_eq!(read_message(&mut rt_sock).unwrap().0, 13); // left INTERACTION_PROFILE
    assert_eq!(read_message(&mut rt_sock).unwrap().0, 13); // right INTERACTION_PROFILE

    let _ = close_tx.send(());
    client.join().unwrap();
    server.close_session();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nvenc_host_sends_zero_target_display_records_frame_timing_and_deduplicates_stop_haptics() {
    let dir = std::env::temp_dir().join(format!(
        "cranvr-timing-haptics-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ctrl_path = dir.join("ctrl.txt");
    let slot_sock = dir.join("slots.sock");

    let host_id = Identity::generate().unwrap();
    let host_pub = host_id.public_key();
    let cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        tcp_media: true,
        ..HostConfig::default()
    };
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();

    let (runtime, rx) = RuntimeLink::start(&ctrl_path, (1024, 1024), 90).unwrap();
    let runtime = Arc::new(runtime);
    let mut rt_sock = connect_runtime_client(&runtime);
    let slots = SlotReceiver::bind(&slot_sock).unwrap();

    let (client_sock, worker_sock) = UnixStream::pair().unwrap();
    let worker = spawn_mock_nvenc_worker(worker_sock);
    let mut nvenc = NvencClient::from_stream(client_sock, Duration::from_secs(2)).unwrap();
    let dmabuf = std::fs::File::open("/dev/null").unwrap();
    send_slot_fd(
        &slot_sock,
        NvencSlot {
            slot_id: 0,
            pitch: 8192,
            mem_size: 8192 * 1024,
            offset: 0,
        },
        dmabuf.as_raw_fd(),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !slots.has_slot(0) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(slots.has_slot(0));

    let (haptics_tx, haptics_rx) = std::sync::mpsc::channel();
    let (meta_tx, meta_rx) = std::sync::mpsc::channel();
    let (close_tx, close_rx) = std::sync::mpsc::channel::<()>();

    let client = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();

        // Send controller input and two headset FrameTiming reports.
        link.duplex
            .send_datagram(&ClientDatagram::InputHold(InputHold {
                input: Input {
                    sample_time: 1_000_000_000,
                    hands: [HandInput::default(), HandInput::default()],
                },
                held: [false, false],
            }))
            .unwrap();
        link.duplex
            .send_datagram(&ClientDatagram::FrameTiming(FrameTiming {
                stream: 0,
                frame: 0,
                tracking_sample: 1_000_000_000,
                received: 1_010_000_000,
                decode_end: 1_015_500_000, // 5.5 ms decode
                picked: 1_016_000_000,
                display_time: 1_030_000_000, // 30.0 ms pose-to-display
                next_display_time: 1_041_111_111,
            }))
            .unwrap();
        link.duplex
            .send_datagram(&ClientDatagram::FrameTiming(FrameTiming {
                stream: 0,
                frame: 1,
                tracking_sample: 2_000_000_000,
                received: 2_010_000_000,
                decode_end: 2_014_000_000, // 4.0 ms decode
                picked: 2_015_000_000,
                display_time: 2_020_000_000, // 20.0 ms pose-to-display
                next_display_time: 2_031_111_111,
            }))
            .unwrap();

        let mut framer = FrameReceiver::new();
        let mut got_meta = false;
        let mut got_haptics = 0usize;
        let _ = link.duplex.read_tcp(|inc| match inc {
            Incoming::Media(shard) => {
                if let Ok(Some(unit)) = framer.push(shard, 0) {
                    if !got_meta {
                        got_meta = true;
                        let _ = meta_tx.send((unit.meta.tracking_sample, unit.meta.target_display));
                    }
                }
            }
            Incoming::Datagram(HostDatagram::Haptics(h)) => {
                let _ = haptics_tx.send((h.hand, h.amplitude));
                got_haptics += 1;
                if got_haptics >= 3 {
                    link.duplex.close();
                }
            }
            Incoming::Control(HostMsg::Bye) => link.duplex.close(),
            _ => {}
        });
        let _ = close_rx.recv_timeout(Duration::from_secs(2));
    });

    let init = server.accept_one(Some(Arc::clone(&runtime))).unwrap();
    nvenc.init(init).unwrap();
    let mut synced = [0u64; MAX_SLOTS];
    slots.sync_to_nvenc(&mut nvenc, &mut synced).unwrap();

    // Verify target_display == 0 while tracking_sample is preserved verbatim.
    let expected_sample_ns = 9_876_543_210u64;
    server
        .encode_and_send_slot(&mut nvenc, 0, [Pose::IDENTITY, Pose::IDENTITY], expected_sample_ns)
        .unwrap();
    let (got_sample, got_target) = meta_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(got_sample, expected_sample_ns);
    assert_eq!(got_target, 0, "unplanned game frames must set target_display=0");

    // Send: duplicate initial zero stop (dropped), active pulse (sent),
    // first stop after active (sent), and two duplicate stops (dropped).
    let send_haptic = |sock: &mut TcpStream, hand: u32, amp: f32| {
        let mut p = Vec::with_capacity(20);
        p.extend_from_slice(&hand.to_le_bytes());
        p.extend_from_slice(&10_000_000u64.to_le_bytes());
        p.extend_from_slice(&160.0f32.to_le_bytes());
        p.extend_from_slice(&amp.to_le_bytes());
        let mut msg = Vec::new();
        append_message(&mut msg, 12, &p);
        sock.write_all(&msg).unwrap();
    };
    send_haptic(&mut rt_sock, 1, 0.0); // already quiet -> dropped
    send_haptic(&mut rt_sock, 1, 0.75); // active -> forwarded
    send_haptic(&mut rt_sock, 1, 0.0); // first stop after active -> forwarded
    send_haptic(&mut rt_sock, 1, 0.0); // duplicate stop -> dropped
    send_haptic(&mut rt_sock, 1, f32::NAN); // NaN stop while quiet -> dropped
    send_haptic(&mut rt_sock, 1, 0.5); // second active -> forwarded

    let mut forwarded = Vec::new();
    let h_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while forwarded.len() < 3 && std::time::Instant::now() < h_deadline {
        if let Ok(GameEvent::Haptic(h)) = rx.recv_timeout(Duration::from_millis(50)) {
            server.send_haptic(h).unwrap();
            forwarded.push(h);
        }
    }
    assert_eq!(forwarded.len(), 3, "only active + first stop + second active must forward");
    assert!((forwarded[0].amplitude - 0.75).abs() < 1e-6);
    assert_eq!(forwarded[1].amplitude, 0.0);
    assert!((forwarded[2].amplitude - 0.5).abs() < 1e-6);

    for expected_amp in [0.75f32, 0.0, 0.5] {
        let (hand, amp) = haptics_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(hand, 1);
        assert!((amp - expected_amp).abs() < 1e-6);
    }

    let stats_deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut stats = server.stats();
    while (stats.timing_samples < 2 || stats.input_events < 1)
        && std::time::Instant::now() < stats_deadline
    {
        thread::sleep(Duration::from_millis(10));
        stats = server.stats();
    }
    assert_eq!(stats.input_events, 1);
    assert_eq!(stats.haptics_sent, 3);
    assert_eq!(stats.timing_samples, 2);
    assert_eq!(stats.last_decode_us, 4_000);
    assert_eq!(stats.last_pose_to_display_us, 20_000);
    assert_eq!(stats.min_pose_to_display_us, 20_000);
    assert_eq!(stats.max_pose_to_display_us, 30_000);
    assert_eq!(stats.mean_pose_to_display_us, 25_000);

    server.close_session();
    let _ = close_tx.send(());
    client.join().unwrap();
    drop(nvenc);
    let _ = worker.join();
    drop(rt_sock);
    drop(slots);
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn accept_one_draining_runtime_retires_frames_during_disconnect_and_resumes_on_reconnect() {
    let dir = std::env::temp_dir().join(format!(
        "cranvr-reconnect-drain-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ctrl_path = dir.join("ctrl.txt");
    let slot_sock = dir.join("slots.sock");

    let host_id = Identity::generate().unwrap();
    let host_pub = host_id.public_key();
    let cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        tcp_media: true,
        ..HostConfig::default()
    };
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();

    let (runtime, mut rx) = RuntimeLink::start(&ctrl_path, (1024, 1024), 90).unwrap();
    let runtime = Arc::new(runtime);
    let slots = SlotReceiver::bind(&slot_sock).unwrap();

    let dmabuf = std::fs::File::open("/dev/null").unwrap();
    send_slot_fd(
        &slot_sock,
        NvencSlot {
            slot_id: 0,
            pitch: 8192,
            mem_size: 8192 * 1024,
            offset: 0,
        },
        dmabuf.as_raw_fd(),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !slots.has_slot(0) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(slots.has_slot(0));

    let mut rt_sock = connect_runtime_client(&runtime);
    let (connect_tx, connect_rx) = std::sync::mpsc::channel::<()>();
    let (frame_tx, frame_rx) = std::sync::mpsc::channel::<bool>();

    let client2 = thread::spawn(move || {
        connect_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let client_id = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();
        let mut framer = FrameReceiver::new();
        let mut saw_config = false;
        let _ = link.duplex.read_tcp(|inc| match inc {
            Incoming::Control(HostMsg::DecoderConfig { .. }) => {
                saw_config = true;
            }
            Incoming::Media(shard) => {
                if let Ok(Some(unit)) = framer.push(shard, 0) {
                    let _ = frame_tx.send(saw_config && unit.meta.key);
                    link.duplex.close();
                }
            }
            _ => {}
        });
    });

    // Spawn accept_one_draining_runtime on a helper thread so we can push 8 frames (>4 swapchain
    // slots) while NO headset is connected and verify every single one is retired without stalling.
    let rt_for_accept = Arc::clone(&runtime);
    let accept_handle = thread::spawn(move || {
        let init = accept_one_draining_runtime(&mut server, &rt_for_accept, &mut rx, &slots).unwrap();
        (server, rx, slots, init)
    });

    for n in 1..=8u64 {
        send_runtime_frame(&mut rt_sock, n, ((n - 1) as u32 % 4) * 2);
        assert_eq!(
            read_frame_consumed(&mut rt_sock),
            Some(n),
            "frame {n} must be retired while waiting for headset reconnect"
        );
    }

    // Now connect the reconnecting headset and verify fresh DecoderConfig + IDR delivery for frame 9.
    connect_tx.send(()).unwrap();
    let (mut server, rx, slots, init) = accept_handle.join().unwrap();

    let (client_sock, worker_sock) = UnixStream::pair().unwrap();
    let worker = spawn_mock_nvenc_worker(worker_sock);
    let mut nvenc = NvencClient::from_stream(client_sock, Duration::from_secs(2)).unwrap();
    nvenc.init(init).unwrap();

    let loop_rt = Arc::clone(&runtime);
    let session_handle = thread::spawn(move || {
        let outcome = run_session_loop(
            &mut server,
            &loop_rt,
            &rx,
            &slots,
            &mut nvenc,
            |client, synced| slots.sync_to_nvenc(client, synced),
            |_| true,
        );
        server.close_session();
        drop(nvenc);
        outcome
    });

    send_runtime_frame(&mut rt_sock, 9, 0);
    assert_eq!(read_frame_consumed(&mut rt_sock), Some(9));
    assert!(
        frame_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        "reconnected headset must receive fresh DecoderConfig + IDR keyframe"
    );

    client2.join().unwrap();
    let outcome = session_handle.join().unwrap();
    assert_eq!(outcome, SessionOutcome::NetworkFailed);
    let _ = worker.join();
    drop(rt_sock);
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stream_server_announces_game_runs_on_connect_frame_and_runtime_disconnect() {
    let dir = std::env::temp_dir().join(format!("cranvr-game-runs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ctrl_path = dir.join("ctrl.txt");
    let slot_sock = dir.join("slots.sock");

    let host_id = Identity::generate().unwrap();
    let host_pub = host_id.public_key();
    let cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        tcp_media: true,
        ..HostConfig::default()
    };
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();

    // Part 1: headset connects before runtime, receives GameRuns(true) once runtime connects
    // (deduplicated across frames), and GameRuns(false) when the runtime disconnects.
    let (runtime, rx) = RuntimeLink::start(&ctrl_path, (1024, 1024), 90).unwrap();
    let runtime = Arc::new(runtime);
    let slots = SlotReceiver::bind(&slot_sock).unwrap();

    let dmabuf = std::fs::File::open("/dev/null").unwrap();
    send_slot_fd(
        &slot_sock,
        NvencSlot {
            slot_id: 0,
            pitch: 8192,
            mem_size: 8192 * 1024,
            offset: 0,
        },
        dmabuf.as_raw_fd(),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !slots.has_slot(0) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(slots.has_slot(0));

    let (ev_tx, ev_rx) = std::sync::mpsc::channel::<bool>();
    let (frame_tx, frame_rx) = std::sync::mpsc::channel::<(u32, bool)>();
    let (close_tx, close_rx) = std::sync::mpsc::channel::<()>();
    let client1 = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        let link = Arc::new(
            ClientLink::connect(
                addr,
                &quest_caps(),
                &client_id,
                Some(host_pub),
                Duration::from_secs(3),
            )
            .unwrap(),
        );
        let closer_link = Arc::clone(&link);
        let closer = thread::spawn(move || {
            let _ = close_rx.recv();
            closer_link.duplex.close();
        });
        let mut framer = FrameReceiver::new();
        let _ = link.duplex.read_tcp(|inc| match inc {
            Incoming::Control(HostMsg::GameRuns(runs)) => {
                let _ = ev_tx.send(runs);
            }
            Incoming::Media(shard) => {
                if let Ok(Some(unit)) = framer.push(shard, 0) {
                    let _ = frame_tx.send((unit.meta.frame, unit.meta.key));
                }
            }
            Incoming::Control(HostMsg::Bye) => link.duplex.close(),
            _ => {}
        });
        let _ = closer.join();
    });

    let init = server.accept_one(Some(Arc::clone(&runtime))).unwrap();
    assert!(
        ev_rx.recv_timeout(Duration::from_millis(120)).is_err(),
        "must not send GameRuns(true) before runtime connects"
    );

    let (client_sock, worker_sock) = UnixStream::pair().unwrap();
    let worker = spawn_mock_nvenc_worker(worker_sock);
    let mut nvenc = NvencClient::from_stream(client_sock, Duration::from_secs(2)).unwrap();
    nvenc.init(init).unwrap();

    let loop_rt = Arc::clone(&runtime);
    let session_handle = thread::spawn(move || {
        let outcome = run_session_loop(
            &mut server,
            &loop_rt,
            &rx,
            &slots,
            &mut nvenc,
            |client, synced| slots.sync_to_nvenc(client, synced),
            |_| true,
        );
        server.close_session();
        drop(nvenc);
        (server, slots, outcome)
    });

    let mut rt_sock = connect_runtime_client(&runtime);
    assert!(
        ev_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        "headset must receive GameRuns(true) when runtime connects"
    );
    send_runtime_frame(&mut rt_sock, 1, 0);
    assert_eq!(read_frame_consumed(&mut rt_sock), Some(1));
    assert_eq!(frame_rx.recv_timeout(Duration::from_secs(3)).unwrap(), (0, true));

    // Simulate SteamVR driver_cranvr's HostLink::Reconnect() when a game attaches: teardown +
    // immediate TCP reconnect + DESTROY_SWAPCHAIN + CREATE_SWAPCHAIN without re-exporting Vulkan
    // slots. The headset MUST stay connected without flashing GameRuns(false), slots MUST stay
    // intact, and the next frame MUST encode cleanly as a fresh IDR keyframe.
    let mut td_buf = Vec::new();
    append_message(&mut td_buf, 8, &1u32.to_le_bytes());
    let _ = rt_sock.write_all(&td_buf);
    drop(rt_sock);
    thread::sleep(Duration::from_millis(50));
    let mut rt_sock2 = connect_runtime_client(&runtime);
    let mut sc_buf = Vec::new();
    append_message(&mut sc_buf, 5, &1u64.to_le_bytes()); // DESTROY_SWAPCHAIN(1)
    let mut create_sc = Vec::new();
    create_sc.extend_from_slice(&2u64.to_le_bytes());
    create_sc.extend_from_slice(&1024u32.to_le_bytes());
    create_sc.extend_from_slice(&1024u32.to_le_bytes());
    create_sc.extend_from_slice(&87u32.to_le_bytes());
    create_sc.extend_from_slice(&8u32.to_le_bytes());
    append_message(&mut sc_buf, 3, &create_sc); // CREATE_SWAPCHAIN(2)
    rt_sock2.write_all(&sc_buf).unwrap();
    assert_eq!(read_message(&mut rt_sock2).unwrap().0, 6); // DESTROY_SWAPCHAIN_ACK
    assert_eq!(read_message(&mut rt_sock2).unwrap().0, 4); // SWAPCHAIN_ACK
    send_runtime_frame(&mut rt_sock2, 2, 0);
    assert_eq!(read_frame_consumed(&mut rt_sock2), Some(2));
    assert_eq!(
        frame_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        (1, true),
        "post-reconnect frame must reuse live VRAM slot and emit a fresh IDR keyframe"
    );
    assert!(
        ev_rx.try_recv().is_err(),
        "brief SteamVR runtime reconnect must not flash GameRuns(false)"
    );

    // True game exit: disconnecting without reconnecting past GAME_EXIT_GRACE (2s) announces
    // GameRuns(false) so the headset returns to passthrough while staying connected.
    drop(rt_sock2);
    assert!(
        !ev_rx.recv_timeout(Duration::from_secs(4)).unwrap(),
        "headset must receive GameRuns(false) after game exit grace period"
    );
    close_tx.send(()).unwrap();

    let (mut server, slots, outcome) = session_handle.join().unwrap();
    assert_eq!(outcome, SessionOutcome::NetworkFailed);
    assert!(slots.has_slot(0), "logical SwapchainDestroyed must not clear live VRAM slots");
    client1.join().unwrap();
    let _ = worker.join();
    assert!(ev_rx.try_recv().is_err(), "unexpected duplicate GameRuns control messages");

    // Part 2: direct encode_and_send_slot without a RuntimeLink still announces GameRuns(true)
    // once on the first frame so Quest 3 exits passthrough.
    let (ev2_tx, ev2_rx) = std::sync::mpsc::channel::<bool>();
    let client2 = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();
        let _ = link.duplex.read_tcp(|inc| match inc {
            Incoming::Control(HostMsg::GameRuns(runs)) => {
                let _ = ev2_tx.send(runs);
            }
            Incoming::Control(HostMsg::Bye) => link.duplex.close(),
            _ => {}
        });
    });

    let init2 = server.accept_one(None).unwrap();
    let (client_sock2, worker_sock2) = UnixStream::pair().unwrap();
    let worker2 = spawn_mock_nvenc_worker(worker_sock2);
    let mut nvenc2 = NvencClient::from_stream(client_sock2, Duration::from_secs(2)).unwrap();
    nvenc2.init(init2).unwrap();
    let mut synced = [0u64; MAX_SLOTS];
    slots.sync_to_nvenc(&mut nvenc2, &mut synced).unwrap();
    server
        .encode_and_send_slot(&mut nvenc2, 0, [Pose::IDENTITY; 2], 1000)
        .unwrap();
    server
        .encode_and_send_slot(&mut nvenc2, 0, [Pose::IDENTITY; 2], 2000)
        .unwrap();
    assert!(ev2_rx.recv_timeout(Duration::from_secs(3)).unwrap());
    server.close_session();
    client2.join().unwrap();
    assert!(ev2_rx.try_recv().is_err(), "GameRuns(true) must be sent only once per session");

    // Part 3: headset connecting while a runtime is already connected receives GameRuns(true)
    // immediately on accept_one without waiting for the first frame.
    let rt_sock3 = connect_runtime_client(&runtime);
    let (ev3_tx, ev3_rx) = std::sync::mpsc::channel::<bool>();
    let client3 = thread::spawn(move || {
        let client_id = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();
        let _ = link.duplex.read_tcp(|inc| match inc {
            Incoming::Control(HostMsg::GameRuns(runs)) => {
                let _ = ev3_tx.send(runs);
            }
            Incoming::Control(HostMsg::Bye) => link.duplex.close(),
            _ => {}
        });
    });
    let _init3 = server.accept_one(Some(Arc::clone(&runtime))).unwrap();
    assert!(
        ev3_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        "headset connecting while runtime is already active must get GameRuns(true) immediately"
    );
    server.close_session();
    client3.join().unwrap();
    assert!(ev3_rx.try_recv().is_err());

    drop(rt_sock3);
    drop(nvenc2);
    let _ = worker2.join();
    drop(slots);
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dual_stack_server_streams_over_ipv6_and_answers_v4_v6_discovery() {
    use cranvr_proto::{discovery, identity::fingerprint, PROTOCOL_VERSION};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

    let dir = std::env::temp_dir().join(format!("cranvr-dualstack-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let slot_sock = dir.join("slots.sock");
    let slots = SlotReceiver::bind(&slot_sock).unwrap();
    let dmabuf = std::fs::File::open("/dev/null").unwrap();
    send_slot_fd(
        &slot_sock,
        NvencSlot {
            slot_id: 0,
            pitch: 8192,
            mem_size: 8192 * 1024,
            offset: 0,
        },
        dmabuf.as_raw_fd(),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !slots.has_slot(0) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(slots.has_slot(0));

    let host_id = Identity::generate().unwrap();
    let cfg = HostConfig {
        bind_addr: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        host_name: String::from("CranOS DualStack"),
        discovery_port: Some(0),
        tcp_media: true,
        ..HostConfig::default()
    };
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let v4_addr = server.local_addr().unwrap();
    let v6_addr = server
        .local_ipv6_addr()
        .expect("dual-stack server must bind IPv6 companion listener");
    assert_eq!(v4_addr.port(), v6_addr.port());
    let host_pub = server.public_key();
    let expected_fp = fingerprint(&host_pub);

    let (disc_v4, disc_v6) = server.discovery_addrs();
    let disc_v4 = disc_v4.expect("IPv4 discovery responder bound");
    let disc_v6 = disc_v6.expect("IPv6 discovery responder bound");

    // Probe IPv4 discovery responder over loopback.
    {
        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let query = discovery::Query {
            version: PROTOCOL_VERSION,
            nonce: 0x1122_3344_5566_7788,
        };
        sock.send_to(
            &query.to_bytes(),
            SocketAddr::from((Ipv4Addr::LOCALHOST, disc_v4.port())),
        )
        .unwrap();
        let mut buf = [0u8; 256];
        let (n, _) = sock.recv_from(&mut buf).unwrap();
        let ans = discovery::Answer::parse(&buf[..n]).expect("valid IPv4 discovery answer");
        assert_eq!(ans.version, PROTOCOL_VERSION);
        assert_eq!(ans.port, v4_addr.port());
        assert_eq!(ans.fingerprint, expected_fp);
        assert_eq!(ans.nonce, query.nonce);
        assert_eq!(ans.name, "CranOS DualStack");
    }

    // Probe IPv6 discovery responder over loopback (mirrors Quest 3 USB link-local path).
    {
        let sock = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let query = discovery::Query {
            version: PROTOCOL_VERSION,
            nonce: 0x8877_6655_4433_2211,
        };
        sock.send_to(
            &query.to_bytes(),
            SocketAddr::from((Ipv6Addr::LOCALHOST, disc_v6.port())),
        )
        .unwrap();
        let mut buf = [0u8; 256];
        let (n, _) = sock.recv_from(&mut buf).unwrap();
        let ans = discovery::Answer::parse(&buf[..n]).expect("valid IPv6 discovery answer");
        assert_eq!(ans.version, PROTOCOL_VERSION);
        assert_eq!(ans.port, v4_addr.port());
        assert_eq!(ans.fingerprint, expected_fp);
        assert_eq!(ans.nonce, query.nonce);
        assert_eq!(ans.name, "CranOS DualStack");
    }

    // Stream one HEVC frame over IPv6, then reconnect and stream over IPv4 on the same server.
    for target in [
        SocketAddr::from((Ipv6Addr::LOCALHOST, v6_addr.port())),
        SocketAddr::from((Ipv4Addr::LOCALHOST, v4_addr.port())),
    ] {
        let (got_tx, got_rx) = std::sync::mpsc::channel::<u32>();
        let client_thr = thread::spawn(move || {
            let cid = Identity::generate().unwrap();
            let link = ClientLink::connect(
                target,
                &quest_caps(),
                &cid,
                Some(host_pub),
                Duration::from_secs(3),
            )
            .unwrap();
            let mut framer = FrameReceiver::new();
            let _ = link.duplex.read_tcp(|inc| match inc {
                Incoming::Media(shard) => {
                    if let Ok(Some(unit)) = framer.push(shard, 0) {
                        let _ = got_tx.send(unit.meta.frame);
                        link.duplex.close();
                    }
                }
                Incoming::Control(HostMsg::Bye) => link.duplex.close(),
                _ => {}
            });
        });

        let init = server.accept_one(None).unwrap();
        let (csock, wsock) = UnixStream::pair().unwrap();
        let worker = spawn_mock_nvenc_worker(wsock);
        let mut nvenc = NvencClient::from_stream(csock, Duration::from_secs(2)).unwrap();
        nvenc.init(init).unwrap();
        let mut synced = [0u64; MAX_SLOTS];
        slots.sync_to_nvenc(&mut nvenc, &mut synced).unwrap();
        server
            .encode_and_send_slot(&mut nvenc, 0, [Pose::IDENTITY; 2], 1234)
            .unwrap();
        let frame_idx = got_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(frame_idx, 0, "headset must receive frame 0 over {target}");
        server.close_session();
        client_thr.join().unwrap();
        drop(nvenc);
        let _ = worker.join();
    }

    drop(server);
    drop(slots);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persistent_identity_file_keeps_host_key_stable_across_restarts_and_fails_closed_on_corruption() {
    use cranvr_nvenc_host::load_or_create_identity;
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("cranvr-identity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let key_path = dir.join("nested").join("host-identity.txt");

    let first = load_or_create_identity(&key_path).expect("initial identity creation");
    let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "identity file must be user-only 0600");

    let second = load_or_create_identity(&key_path).expect("reload persisted identity");
    assert_eq!(first.public_key(), second.public_key());

    // A paired client pinning the first boot's public key must connect seamlessly to a restarted
    // StreamServer that reloads the same identity file.
    let cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        discovery_port: None,
        ..HostConfig::default()
    };
    let mut server = StreamServer::bind(cfg, second).unwrap();
    let addr = server.local_addr().unwrap();
    let pinned_pub = first.public_key();
    let client_thr = thread::spawn(move || {
        let cid = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &cid,
            Some(pinned_pub),
            Duration::from_secs(3),
        )
        .expect("paired client must trust restarted server with persisted identity");
        link.duplex.close();
    });
    let _ = server.accept_one(None).expect("server accept");
    server.close_session();
    client_thr.join().unwrap();
    drop(server);

    // Corrupting the file must fail closed instead of silently generating a new key.
    std::fs::write(&key_path, "not-a-valid-hex-seed\n").unwrap();
    let err = load_or_create_identity(&key_path)
        .err()
        .expect("corrupt identity file must fail closed");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(
        std::fs::read_to_string(&key_path).unwrap(),
        "not-a-valid-hex-seed\n",
        "corrupt identity file must not be overwritten"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stream_server_floor_calibration_raises_poses_inverts_late_frames_and_resets_on_reconnect() {
    use cranvr_proto::space::FloorCalibration;

    let dir = std::env::temp_dir().join(format!("cranvr-stream-floor-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (runtime, rt_events) =
        RuntimeLink::start(dir.join("control.txt"), (1024, 1024), 90).unwrap();
    let runtime = Arc::new(runtime);
    let mut rt_client = connect_runtime_at(runtime.port(), runtime.token());
    assert!(matches!(
        rt_events.recv_timeout(Duration::from_secs(2)).unwrap(),
        GameEvent::Connected { .. }
    ));

    let slot_sock = dir.join("slots.sock");
    let slots = SlotReceiver::bind(&slot_sock).unwrap();
    let dev_null = std::fs::File::open("/dev/null").unwrap();
    send_slot_fd(
        &slot_sock,
        NvencSlot {
            slot_id: 0,
            pitch: 2048 * 4,
            mem_size: 2048 * 1024 * 4,
            offset: 0,
        },
        dev_null.as_raw_fd(),
    )
    .unwrap();
    while !slots.has_slot(0) {
        thread::sleep(Duration::from_millis(5));
    }

    let host_id = Identity::generate().unwrap();
    let cfg = HostConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        fps: 90.0,
        eye_width: 1024,
        bitrate_bps: 80_000_000,
        codec: NvencCodec::Hevc,
        tcp_media: true,
        audio: false,
        ..HostConfig::default()
    };
    let mut server = StreamServer::bind(cfg, host_id).unwrap();
    let addr = server.local_addr().unwrap();
    let host_pub = server.public_key();

    let (s1_tx, s1_rx) = std::sync::mpsc::channel::<()>();
    let (recenter_tx, recenter_rx) = std::sync::mpsc::channel::<()>();
    let (s2_tx, s2_rx) = std::sync::mpsc::channel::<()>();
    let mk_motion = |y: f32| Motion {
        pose: Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.0, y, 0.0],
        },
        linear_velocity: [0.0; 3],
        angular_velocity: [0.0; 3],
    };

    let client_thr = thread::spawn(move || {
        let cid = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &cid,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();
        link.duplex
            .send_control(&ClientMsg::Floor(-1.62))
            .unwrap();
        s1_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        link.duplex
            .send_datagram(&ClientDatagram::Tracking(Tracking {
                sample_time: 100_000,
                display_time: 107_000,
                head: mk_motion(0.03),
                left_grip: Some(mk_motion(-0.40)),
                right_grip: Some(mk_motion(-0.35)),
                left_aim: Some(mk_motion(-0.32)),
                right_aim: Some(mk_motion(-0.28)),
            }))
            .unwrap();

        recenter_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        link.duplex
            .send_control(&ClientMsg::Floor(-1.10))
            .unwrap();
        s2_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        link.duplex
            .send_datagram(&ClientDatagram::Tracking(Tracking {
                sample_time: 200_000,
                display_time: 207_000,
                head: mk_motion(0.02),
                left_grip: None,
                right_grip: None,
                left_aim: None,
                right_aim: None,
            }))
            .unwrap();

        let mut receiver = FrameReceiver::new();
        let mut eye_poses = Vec::new();
        let _ = link.duplex.read_tcp(|inc| {
            if let Incoming::Media(pkt) = inc {
                if let Ok(Some(unit)) = receiver.push(pkt, 1_000_000) {
                    eye_poses.push(unit.meta.eye_poses);
                    if eye_poses.len() >= 3 {
                        link.duplex.close();
                    }
                }
            }
        });
        eye_poses
    });

    let init = server.accept_one(Some(Arc::clone(&runtime))).unwrap();
    let (nv_client_sock, nv_worker_sock) = UnixStream::pair().unwrap();
    let nv_worker = spawn_mock_nvenc_worker(nv_worker_sock);
    let mut nvenc = NvencClient::from_stream(nv_client_sock, Duration::from_secs(2)).unwrap();
    nvenc.init(init).unwrap();

    // Relative IPD in initial VIEW_CONFIG must not shift.
    let (vc_kind, vc) = read_message(&mut rt_client).unwrap();
    assert_eq!(vc_kind, 15);
    assert!((f32_le(&vc[0..4]) - 0.064).abs() < 1e-5);

    let wait_floor = |srv: &StreamServer, expected: FloorCalibration| {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while srv.floor_calibration() != expected {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {expected:?}, got {:?}",
                srv.floor_calibration()
            );
            thread::sleep(Duration::from_millis(2));
        }
    };
    wait_floor(&server, FloorCalibration::Calibrated(-1.62));
    s1_tx.send(()).unwrap();

    // Sample 1 with Floor(-1.62): head=1.65, grips=1.22/1.27, aims=1.30/1.34.
    let mut saw_head = None;
    let mut saw_grips = [None; 2];
    let mut saw_aims = [None; 2];
    for _ in 0..4 {
        let (k, p) = read_message(&mut rt_client).unwrap();
        match k {
            9 => saw_head = Some(f32_le(&p[28..32])),
            18 => {
                let hand = u32::from_le_bytes(p[8..12].try_into().unwrap()) as usize;
                saw_grips[hand] = Some(f32_le(&p[36..40]));
                saw_aims[hand] = Some(f32_le(&p[88..92]));
            }
            16 => {}
            other => panic!("unexpected runtime msg {other}"),
        }
    }
    assert!((saw_head.unwrap() - 1.65).abs() < 1e-4, "{saw_head:?}");
    assert!((saw_grips[0].unwrap() - 1.22).abs() < 1e-4, "{saw_grips:?}");
    assert!((saw_grips[1].unwrap() - 1.27).abs() < 1e-4, "{saw_grips:?}");
    assert!((saw_aims[0].unwrap() - 1.30).abs() < 1e-4, "{saw_aims:?}");
    assert!((saw_aims[1].unwrap() - 1.34).abs() < 1e-4, "{saw_aims:?}");

    // Trigger floor update to -1.10 and sample 2 BEFORE submitting sample 1's late frame.
    recenter_tx.send(()).unwrap();
    wait_floor(&server, FloorCalibration::Calibrated(-1.10));
    s2_tx.send(()).unwrap();
    let (k2, p2) = read_message(&mut rt_client).unwrap();
    assert_eq!(k2, 9);
    assert!((f32_le(&p2[28..32]) - 1.12).abs() < 1e-4);
    assert_eq!(read_message(&mut rt_client).unwrap().0, 16);

    // Queue late frame (s1), new frame (s2), and missing-view frame (None) through run_session_loop.
    send_runtime_frame_with_eyes(
        &mut rt_client,
        1,
        100_000,
        0,
        Some([[-0.032, 1.65, 0.0], [0.032, 1.65, 0.0]]),
    );
    send_runtime_frame_with_eyes(
        &mut rt_client,
        2,
        200_000,
        0,
        Some([[-0.032, 1.12, 0.0], [0.032, 1.12, 0.0]]),
    );
    send_runtime_frame_with_eyes(&mut rt_client, 3, 200_000, 0, None);

    let outcome = run_session_loop(
        &mut server,
        &runtime,
        &rt_events,
        &slots,
        &mut nvenc,
        |enc, synced| slots.sync_to_nvenc(enc, synced),
        |enc| enc.shutdown().is_ok(),
    );
    assert_eq!(outcome, SessionOutcome::NetworkFailed);
    for expected in [1u64, 2, 3] {
        assert_eq!(read_frame_consumed(&mut rt_client), Some(expected));
    }

    let eye_poses = client_thr.join().unwrap();
    assert_eq!(eye_poses.len(), 3);
    // Late frame for sample 1 uses original -1.62 -> 1.65 + (-1.62) = 0.03.
    assert!((eye_poses[0][0].position[1] - 0.03).abs() < 1e-4, "{:?}", eye_poses[0]);
    assert!((eye_poses[0][1].position[1] - 0.03).abs() < 1e-4, "{:?}", eye_poses[0]);
    // Sample 2 uses updated -1.10 -> 1.12 + (-1.10) = 0.02.
    assert!((eye_poses[1][0].position[1] - 0.02).abs() < 1e-4, "{:?}", eye_poses[1]);
    // Missing views must remain Pose::IDENTITY without shifting by floor.
    assert_eq!(eye_poses[2], [Pose::IDENTITY; 2]);

    server.close_session();
    nvenc.shutdown().unwrap();
    let _ = nv_worker.join().unwrap();

    // Reconnect without Floor -> calibration must reset to Uncalibrated (y=0.11 stays 0.11).
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let client_thr2 = thread::spawn(move || {
        let cid = Identity::generate().unwrap();
        let link = ClientLink::connect(
            addr,
            &quest_caps(),
            &cid,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .unwrap();
        link.duplex
            .send_datagram(&ClientDatagram::Tracking(Tracking {
                sample_time: 300_000,
                display_time: 307_000,
                head: mk_motion(0.11),
                left_grip: None,
                right_grip: None,
                left_aim: None,
                right_aim: None,
            }))
            .unwrap();
        let _ = done_rx.recv_timeout(Duration::from_secs(3));
        link.duplex.close();
    });
    let _ = server.accept_one(Some(Arc::clone(&runtime))).unwrap();
    assert_eq!(server.floor_calibration(), FloorCalibration::Uncalibrated);
    let head_y_after_reconnect = loop {
        let (k, p) = read_message(&mut rt_client).unwrap();
        if k == 9 {
            break f32_le(&p[28..32]);
        }
    };
    assert!(
        (head_y_after_reconnect - 0.11).abs() < 1e-4,
        "floor must reset on reconnect, got {head_y_after_reconnect}"
    );
    let _ = done_tx.send(());
    server.close_session();
    client_thr2.join().unwrap();
    drop(server);
    drop(slots);
    let _ = std::fs::remove_dir_all(&dir);
}

#[path = "vr_bus/mod.rs"]
mod vr_bus;
