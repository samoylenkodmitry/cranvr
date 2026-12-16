use super::{
    append_message, connect_runtime_at, f32_le, open_cooked_pty_pair, read_frame_consumed,
    read_message, sample_large_hevc_idr_with_tty_control_bytes, send_runtime_frame,
    send_runtime_frame_with_eyes, send_slot_resource, NvencSlot,
};
use cranos_runtime::{
    gpu_protocol::{Frame, FrameHeader, Opcode, WireStatus},
    gpu_service::ClientGrant,
    nvenc_bridge::{
        LiveResourceInfo, NvencBridge, GUEST_NVENC_HDR_BYTES, GUEST_OP_ENCODE_TO_VR_BUS as DIRECT,
    },
    vr_bus::{frame_len, Codec, GuestEvent, Message, SessionState, VrBus, HEADER_BYTES},
};
use cranvr_proto::{
    message::{InputHold, Tracking},
    wire,
};
use std::{
    ffi::CStr,
    fs::{self, File},
    io::{Read, Write},
    net::TcpListener,
    os::{fd::AsRawFd, unix::net::UnixDatagram},
    path::PathBuf,
    process::{Child, Command},
    time::{Duration, Instant},
};

const CLIENT: ClientGrant = ClientGrant {
    service_generation: 1,
    client_generation: 3,
};
const STATE: SessionState = SessionState {
    connected: true,
    eye_w: 1024,
    eye_h: 1024,
    fps: 120,
    codec: Codec::Hevc,
    max_bitrate_mbps: 100,
    focus: true,
};

struct Guest(Child, PathBuf);
impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.0.kill();
        self.0.wait().unwrap();
        fs::remove_dir_all(&self.1).unwrap();
    }
}
fn slave_path(tty: &File) -> PathBuf {
    let mut path = [0; 256];
    assert_eq!(
        unsafe { libc::ttyname_r(tty.as_raw_fd(), path.as_mut_ptr(), path.len()) },
        0
    );
    unsafe { CStr::from_ptr(path.as_ptr()) }
        .to_str()
        .unwrap()
        .into()
}

fn read(tty: &mut File, mut out: &mut [u8]) {
    while !out.is_empty() {
        let mut event = libc::pollfd {
            fd: tty.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&mut event, 1, 3000) },
            1,
            "timeout on guest console"
        );
        let n = tty.read(out).unwrap();
        assert_ne!(n, 0);
        out = &mut out[n..];
    }
}
fn receive(bus: &mut VrBus, tty: &mut File) -> GuestEvent {
    let mut bytes = vec![0; HEADER_BYTES];
    read(tty, &mut bytes);
    bytes.resize(frame_len(&bytes).unwrap(), 0);
    read(tty, &mut bytes[HEADER_BYTES..]);
    bus.push_guest_rx(CLIENT, &bytes).unwrap();
    bus.pop_event(CLIENT).unwrap()
}
fn send(bus: &mut VrBus, tty: &mut File, msg: Message) {
    bus.send(CLIENT, msg).unwrap();
    let mut bytes = [0; 71];
    while bus.has_guest_tx(CLIENT) {
        let n = bus.drain_guest_tx_into(CLIENT, &mut bytes);
        tty.write_all(&bytes[..n]).unwrap();
    }
}
fn lookup(g: ClientGrant, resource: u32) -> Option<LiveResourceInfo> {
    (g == CLIENT && resource == 11).then_some(LiveResourceInfo {
        incarnation: 1,
        size: 16 << 20,
    })
}
fn request(bridge: &mut NvencBridge, tty: &mut File) -> u16 {
    let mut wire = vec![0; GUEST_NVENC_HDR_BYTES];
    read(tty, &mut wire);
    let n = u32::from_le_bytes(wire[12..16].try_into().unwrap()) as usize;
    assert!(n <= 128);
    wire.resize(GUEST_NVENC_HDR_BYTES + n, 0);
    read(tty, &mut wire[GUEST_NVENC_HDR_BYTES..]);
    bridge.push_guest_rx(CLIENT, &wire, lookup).unwrap();
    u16::from_le_bytes(wire[6..8].try_into().unwrap())
}
fn complete(bridge: &mut NvencBridge, tty: &mut File, op: Opcode, payload: Vec<u8>) {
    let req = bridge.pop_service_tx_frame().unwrap();
    assert_eq!(req.header.opcode, op);
    let header = FrameHeader {
        payload_len: payload.len() as u32,
        status_or_flags: WireStatus::Ok as u32,
        ..req.header
    };
    bridge
        .handle_service_frame(Frame { header, payload }, lookup)
        .unwrap();
    reply(bridge, tty);
}
fn reply(bridge: &mut NvencBridge, tty: &mut File) {
    let out = bridge.drain_guest_tx(CLIENT, usize::MAX);
    if u16::from_le_bytes(out[6..8].try_into().unwrap()) == DIRECT {
        assert_eq!(out.len(), GUEST_NVENC_HDR_BYTES + 24);
    }
    assert_eq!(&out[8..12], &[0; 4]);
    tty.write_all(&out).unwrap();
}
#[test]
fn cli_routes_game_frames_without_a_headset_socket_or_guest_video_bytes() {
    let dir = PathBuf::from(format!("/tmp/cranvr-bus-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let control = dir.join("ctl");
    let slot = dir.join("slots");
    let audio = dir.join("audio");
    let key = dir.join("key");
    let (mut bus_tty, bus_dev) = open_cooked_pty_pair();
    let (mut gpu_tty, gpu_dev) = open_cooked_pty_pair();
    // A guest that binds the headset port or opens its own identity fails this test.
    let reserved = TcpListener::bind(("0.0.0.0", 0)).unwrap();
    let mut guest = Guest(
        Command::new(env!("CARGO_BIN_EXE_cranvr-nvenc-host"))
            .arg("--cranos-vr-bus")
            .arg(slave_path(&bus_dev))
            .arg("--cranos-nvenc-device")
            .arg(slave_path(&gpu_dev))
            .arg("--control-file")
            .arg(&control)
            .arg("--slot-socket")
            .arg(&slot)
            .arg("--identity-file")
            .arg(&key)
            .arg("--audio-socket")
            .arg(&audio)
            .arg("--port")
            .arg(reserved.local_addr().unwrap().port().to_string())
            .spawn()
            .unwrap(),
        dir,
    );
    let mut bus = VrBus::new();
    bus.register_client(CLIENT).unwrap();
    let mut gpu = NvencBridge::new(true);
    gpu.register_client(CLIENT).unwrap();
    assert_eq!(receive(&mut bus, &mut bus_tty), GuestEvent::Hello);
    send(&mut bus, &mut bus_tty, Message::SessionState(STATE));
    let until = Instant::now() + Duration::from_secs(3);
    while !slot.exists() {
        assert!(guest.0.try_wait().unwrap().is_none() && Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!key.exists());
    let text = fs::read_to_string(&control).unwrap();
    let fields: Vec<_> = text.split_whitespace().collect();
    assert_eq!(&fields[2..], &["1024", "1024", "120"]);
    let mut rt = connect_runtime_at(fields[0].parse().unwrap(), fields[1]);
    send_slot_resource(
        &slot,
        NvencSlot {
            slot_id: 0,
            pitch: 0,
            mem_size: 12 << 20,
            offset: 0,
        },
        11,
    )
    .unwrap();
    assert!(matches!(
        receive(&mut bus, &mut bus_tty),
        GuestEvent::GameAttach(_)
    ));
    send_runtime_frame(&mut rt, 1, 0);
    assert_eq!(read_frame_consumed(&mut rt), Some(1));
    gpu.set_vr_bus_enabled(CLIENT, true).unwrap();
    send(&mut bus, &mut bus_tty, Message::SessionState(STATE));
    assert_eq!(request(&mut gpu, &mut gpu_tty), 1);
    reply(&mut gpu, &mut gpu_tty);
    assert_eq!(request(&mut gpu, &mut gpu_tty), 2);
    complete(&mut gpu, &mut gpu_tty, Opcode::NvencInit, vec![]);
    let mut wire = vec![];
    let sample = 2 * 11_111;
    let tracking = Tracking {
        sample_time: sample,
        display_time: sample + 7000,
        ..Default::default()
    };
    wire::encode(&tracking, &mut wire).unwrap();
    send(&mut bus, &mut bus_tty, Message::Tracking(&wire));
    let (kind, head) = read_message(&mut rt).unwrap();
    assert_eq!(kind, 9);
    assert_eq!(head[..8], sample.to_le_bytes());
    send_runtime_frame(&mut rt, 2, 0);
    assert_eq!(request(&mut gpu, &mut gpu_tty), 3);
    complete(&mut gpu, &mut gpu_tty, Opcode::NvencBindResource, vec![]);
    assert_eq!(request(&mut gpu, &mut gpu_tty), DIRECT);
    // Input and tracking must still reach the driver during a blocked encode.
    wire::encode(&InputHold::default(), &mut wire).unwrap();
    send(&mut bus, &mut bus_tty, Message::InputHold(&wire));
    loop {
        let (kind, _) = read_message(&mut rt).unwrap();
        assert_ne!(kind, 17, "premature retirement");
        if kind == 11 {
            break;
        }
    }
    let video = sample_large_hevc_idr_with_tty_control_bytes(40000);
    let mut bytes = 2u64.to_le_bytes().to_vec();
    for v in [40000u32, 40000, 818, 3] {
        bytes.extend(v.to_le_bytes());
    }
    bytes.extend(&video);
    complete(&mut gpu, &mut gpu_tty, Opcode::NvencEncodeSlot, bytes);
    assert_eq!(read_frame_consumed(&mut rt), Some(2));
    let frame = gpu.pop_vr_eye_frame(CLIENT).unwrap();
    assert_eq!(frame.pose_seq, sample);
    assert_eq!(frame.target_display_ns, sample + 7000);
    assert_eq!(frame.eye_poses.unwrap()[0], [0., 0., 0., 1., 0., 1.65, 0.]);
    assert_eq!(frame.bitstream, video);
    let mut pulse = 1u32.to_le_bytes().to_vec();
    pulse.extend(2_000_000u64.to_le_bytes());
    pulse.extend(82f32.to_le_bytes());
    pulse.extend(0.5f32.to_le_bytes());
    let mut msg = vec![];
    append_message(&mut msg, 12, &pulse);
    rt.write_all(&msg).unwrap();
    assert!(matches!(
        receive(&mut bus, &mut bus_tty),
        GuestEvent::Haptic { hand: 1, .. }
    ));
    UnixDatagram::unbound()
        .unwrap()
        .send_to(&[7; 1600], &audio)
        .unwrap();
    for (n, size) in [(0, 1200), (1, 400)] {
        let GuestEvent::GameAudio { data, sequence, .. } = receive(&mut bus, &mut bus_tty) else {
            panic!("missing audio")
        };
        assert_eq!(sequence, n);
        assert_eq!(data, vec![7; size]);
    }
    gpu.set_vr_bus_enabled(CLIENT, false).unwrap();
    send(
        &mut bus,
        &mut bus_tty,
        Message::SessionState(SessionState {
            connected: false,
            ..STATE
        }),
    );
    assert_eq!(receive(&mut bus, &mut bus_tty), GuestEvent::GameDetach);
    assert_eq!(request(&mut gpu, &mut gpu_tty), 6);
    complete(&mut gpu, &mut gpu_tty, Opcode::NvencShutdown, vec![]);
    send_runtime_frame(&mut rt, 3, 0);
    assert_eq!(read_frame_consumed(&mut rt), Some(3));
    let mut swap = 5u64.to_le_bytes().to_vec();
    for value in [980u32, 1010, 91, 8] {
        swap.extend(value.to_le_bytes());
    }
    msg.clear();
    append_message(&mut msg, 3, &swap);
    rt.write_all(&msg).unwrap();
    loop {
        if read_message(&mut rt).unwrap().0 == 4 {
            break;
        }
    }
    send_runtime_frame(&mut rt, 4, 0);
    assert_eq!(read_frame_consumed(&mut rt), Some(4));
    send(&mut bus, &mut bus_tty, Message::SessionState(STATE));
    let GuestEvent::GameAttach(game) = receive(&mut bus, &mut bus_tty) else {
        panic!("missing reattach")
    };
    assert_eq!((game.eye_w, game.eye_h), (980, 1010));
    drop(rt);
    assert_eq!(receive(&mut bus, &mut bus_tty), GuestEvent::GameDetach);
    assert!(!key.exists());
}

#[test]
fn missing_bus_device_argument_never_falls_back_to_a_network_server() {
    let code = Command::new(env!("CARGO_BIN_EXE_cranvr-nvenc-host"))
        .arg("--cranos-vr-bus")
        .status()
        .unwrap();
    assert_eq!(code.code(), Some(2));
}

#[test]
fn vr_bus_floor_calibration_raises_poses_inverts_late_frames_and_resets_on_reconnect() {
    use cranvr_proto::{
        message::Views,
        wire::{Fov, Motion, Pose},
    };
    let dir = PathBuf::from(format!("/tmp/cranvr-bus-floor-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let control = dir.join("ctl");
    let slot = dir.join("slots");
    let (mut bus_tty, bus_dev) = open_cooked_pty_pair();
    let (mut gpu_tty, gpu_dev) = open_cooked_pty_pair();
    let mut guest = Guest(
        Command::new(env!("CARGO_BIN_EXE_cranvr-nvenc-host"))
            .arg("--cranos-vr-bus")
            .arg(slave_path(&bus_dev))
            .arg("--cranos-nvenc-device")
            .arg(slave_path(&gpu_dev))
            .arg("--control-file")
            .arg(&control)
            .arg("--slot-socket")
            .arg(&slot)
            .spawn()
            .unwrap(),
        dir,
    );
    let mut bus = VrBus::new();
    bus.register_client(CLIENT).unwrap();
    let mut gpu = NvencBridge::new(true);
    gpu.register_client(CLIENT).unwrap();
    assert_eq!(receive(&mut bus, &mut bus_tty), GuestEvent::Hello);
    send(&mut bus, &mut bus_tty, Message::SessionState(STATE));
    let until = Instant::now() + Duration::from_secs(3);
    while !slot.exists() {
        assert!(guest.0.try_wait().unwrap().is_none() && Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    let text = fs::read_to_string(&control).unwrap();
    let fields: Vec<_> = text.split_whitespace().collect();
    let mut rt = connect_runtime_at(fields[0].parse().unwrap(), fields[1]);
    send_slot_resource(
        &slot,
        NvencSlot {
            slot_id: 0,
            pitch: 0,
            mem_size: 12 << 20,
            offset: 0,
        },
        11,
    )
    .unwrap();
    assert!(matches!(
        receive(&mut bus, &mut bus_tty),
        GuestEvent::GameAttach(_)
    ));
    gpu.set_vr_bus_enabled(CLIENT, true).unwrap();
    send(&mut bus, &mut bus_tty, Message::SessionState(STATE));
    assert_eq!(request(&mut gpu, &mut gpu_tty), 1);
    reply(&mut gpu, &mut gpu_tty);
    assert_eq!(request(&mut gpu, &mut gpu_tty), 2);
    complete(&mut gpu, &mut gpu_tty, Opcode::NvencInit, vec![]);

    // Calibrate standing floor at -1.62 m below headset startup origin.
    send(&mut bus, &mut bus_tty, Message::Floor(-1.62));
    // Relative view offsets must remain unshifted by floor height.
    let mut wire = Vec::new();
    let views = Views {
        fov: [
            Fov { left: -0.8, right: 0.8, up: 0.8, down: -0.8 },
            Fov { left: -0.8, right: 0.8, up: 0.8, down: -0.8 },
        ],
        eye_pose: [
            Pose { orientation: [0., 0., 0., 1.], position: [-0.032, 0.0, 0.0] },
            Pose { orientation: [0., 0., 0., 1.], position: [0.032, 0.0, 0.0] },
        ],
    };
    wire::encode(&views, &mut wire).unwrap();
    send(&mut bus, &mut bus_tty, Message::Views(&wire));
    let (kind, vc) = read_message(&mut rt).unwrap();
    assert_eq!(kind, 15);
    assert!((f32_le(&vc[0..4]) - 0.064).abs() < 1e-5, "relative IPD must not shift");

    let mk_motion = |y: f32| Motion {
        pose: Pose { orientation: [0., 0., 0., 1.], position: [0.0, y, 0.0] },
        linear_velocity: [0., 0., 0.],
        angular_velocity: [0., 0., 0.],
    };
    let s1 = 100_000u64;
    let t1 = Tracking {
        sample_time: s1,
        display_time: s1 + 7_000,
        head: mk_motion(0.03),
        left_grip: Some(mk_motion(-0.40)),
        right_grip: Some(mk_motion(-0.35)),
        left_aim: Some(mk_motion(-0.32)),
        right_aim: Some(mk_motion(-0.28)),
    };
    wire.clear();
    wire::encode(&t1, &mut wire).unwrap();
    send(&mut bus, &mut bus_tty, Message::Tracking(&wire));

    // Collect head (9), left+right grip+aim (18), and controller mask (16).
    let mut saw_head = None;
    let mut saw_grips = [None; 2];
    let mut saw_aims = [None; 2];
    for _ in 0..4 {
        let (k, p) = read_message(&mut rt).unwrap();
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

    // Recenter / floor change to -1.10 m BEFORE s1's frame finishes rendering.
    send(&mut bus, &mut bus_tty, Message::Floor(-1.10));
    let s2 = 200_000u64;
    let t2 = Tracking {
        sample_time: s2,
        display_time: s2 + 7_000,
        head: mk_motion(0.02),
        ..Default::default()
    };
    wire.clear();
    wire::encode(&t2, &mut wire).unwrap();
    send(&mut bus, &mut bus_tty, Message::Tracking(&wire));
    let (k2, p2) = read_message(&mut rt).unwrap();
    assert_eq!(k2, 9);
    assert!((f32_le(&p2[28..32]) - 1.12).abs() < 1e-4);
    assert_eq!(read_message(&mut rt).unwrap().0, 16);

    // Late frame for s1 (standing y=1.65) must invert with s1's original -1.62 -> wire y=0.03.
    let mut complete_frame = |frame_no: u64, tracking_ns: u64, eye_y: Option<[f32; 2]>, bind: bool| {
        let eye_pos = eye_y.map(|[ly, ry]| [[-0.032, ly, 0.0], [0.032, ry, 0.0]]);
        send_runtime_frame_with_eyes(&mut rt, frame_no, tracking_ns, 0, eye_pos);
        if bind {
            assert_eq!(request(&mut gpu, &mut gpu_tty), 3);
            complete(&mut gpu, &mut gpu_tty, Opcode::NvencBindResource, vec![]);
        }
        assert_eq!(request(&mut gpu, &mut gpu_tty), DIRECT);
        let mut resp = frame_no.to_le_bytes().to_vec();
        for v in [16u32, 16, 100, 3] {
            resp.extend(v.to_le_bytes());
        }
        resp.extend([0u8, 0, 0, 1, 0x26, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        complete(&mut gpu, &mut gpu_tty, Opcode::NvencEncodeSlot, resp);
        assert_eq!(read_frame_consumed(&mut rt), Some(frame_no));
        gpu.pop_vr_eye_frame(CLIENT).unwrap()
    };

    let f1 = complete_frame(1, s1, Some([1.65, 1.65]), true);
    assert!((f1.eye_poses.unwrap()[0][5] - 0.03).abs() < 1e-4, "{:?}", f1.eye_poses);
    assert!((f1.eye_poses.unwrap()[1][5] - 0.03).abs() < 1e-4, "{:?}", f1.eye_poses);

    // Frame for s2 (standing y=1.12) inverts with -1.10 -> wire y=0.02.
    let f2 = complete_frame(2, s2, Some([1.12, 1.12]), false);
    assert!((f2.eye_poses.unwrap()[0][5] - 0.02).abs() < 1e-4, "{:?}", f2.eye_poses);

    // Frame with missing views (0 views) must NOT shift Pose::IDENTITY by floor.
    let f3 = complete_frame(3, s2, None, false);
    assert_eq!(f3.eye_poses.unwrap()[0], [0., 0., 0., 1., 0., 0., 0.]);

    // Disconnect and reconnect without Floor -> calibration must reset to Uncalibrated (y=0.11 stays 0.11).
    gpu.set_vr_bus_enabled(CLIENT, false).unwrap();
    send(&mut bus, &mut bus_tty, Message::SessionState(SessionState { connected: false, ..STATE }));
    assert_eq!(receive(&mut bus, &mut bus_tty), GuestEvent::GameDetach);
    assert_eq!(request(&mut gpu, &mut gpu_tty), 6);
    complete(&mut gpu, &mut gpu_tty, Opcode::NvencShutdown, vec![]);

    send(&mut bus, &mut bus_tty, Message::SessionState(STATE));
    assert!(matches!(receive(&mut bus, &mut bus_tty), GuestEvent::GameAttach(_)));
    gpu.set_vr_bus_enabled(CLIENT, true).unwrap();
    send(&mut bus, &mut bus_tty, Message::SessionState(STATE));
    assert_eq!(request(&mut gpu, &mut gpu_tty), 1);
    reply(&mut gpu, &mut gpu_tty);
    assert_eq!(request(&mut gpu, &mut gpu_tty), 2);
    complete(&mut gpu, &mut gpu_tty, Opcode::NvencInit, vec![]);

    let s3 = 300_000u64;
    let t3 = Tracking {
        sample_time: s3,
        display_time: s3 + 7_000,
        head: mk_motion(0.11),
        ..Default::default()
    };
    wire.clear();
    wire::encode(&t3, &mut wire).unwrap();
    send(&mut bus, &mut bus_tty, Message::Tracking(&wire));
    let head_y_after_reconnect = loop {
        let (k, p) = read_message(&mut rt).unwrap();
        if k == 9 {
            break f32_le(&p[28..32]);
        }
    };
    assert!(
        (head_y_after_reconnect - 0.11).abs() < 1e-4,
        "floor must reset on reconnect, got {head_y_after_reconnect}"
    );

    drop(rt);
    assert_eq!(receive(&mut bus, &mut bus_tty), GuestEvent::GameDetach);
}
