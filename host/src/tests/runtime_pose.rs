//! Projection view poses through the runtime link: valid eye poses reach the frame loop in host
//! space. Malformed poses yield `None` so the host falls back to the tracking sample.

use super::*;

fn frame_message(number: u64, tracking_ns: u64, poses: [[f32; 7]; 2]) -> Vec<u8> {
    let mut frame = number.to_le_bytes().to_vec();
    frame.extend_from_slice(&0i64.to_le_bytes());
    frame.extend_from_slice(&tracking_ns.to_le_bytes());
    frame.extend_from_slice(&2u32.to_le_bytes());
    for (eye, pose) in poses.iter().enumerate() {
        frame.extend_from_slice(&(eye as u64 + 1).to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        for v in [0i32, 0, 1600, 1700] {
            frame.extend_from_slice(&v.to_le_bytes());
        }
        for v in pose {
            frame.extend_from_slice(&v.to_le_bytes());
        }
        for v in [-0.8f32, 0.8, 0.8, -0.8] {
            frame.extend_from_slice(&v.to_le_bytes());
        }
    }
    let mut m = (2 + frame.len() as u32).to_le_bytes().to_vec();
    m.extend_from_slice(&msg::FRAME_READY.to_le_bytes());
    m.extend_from_slice(&frame);
    m
}

fn connect(link: &RuntimeLink) -> TcpStream {
    let text = fs::read_to_string(link.control_file()).unwrap();
    let fields: Vec<&str> = text.split_whitespace().collect();
    let mut runtime = TcpStream::connect(("127.0.0.1", fields[0].parse::<u16>().unwrap())).unwrap();
    let mut hello = PROTOCOL_VERSION.to_le_bytes().to_vec();
    hello.extend_from_slice(fields[1].as_bytes());
    hello.extend_from_slice(&7u64.to_le_bytes());
    hello.extend_from_slice(&0u16.to_le_bytes());
    let mut m = (2 + hello.len() as u32).to_le_bytes().to_vec();
    m.extend_from_slice(&msg::HELLO.to_le_bytes());
    m.extend_from_slice(&hello);
    runtime.write_all(&m).unwrap();
    assert_eq!(read_message(&mut runtime).unwrap().0, msg::HELLO_ACK);
    for _ in 0..2 {
        assert_eq!(read_message(&mut runtime).unwrap().0, msg::INTERACTION_PROFILE);
    }
    runtime
}

#[test]
fn valid_projection_view_poses_arrive_and_malformed_poses_yield_none() {
    let dir = std::env::temp_dir().join(format!("cranvr-pose-test-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let (link, events) = RuntimeLink::start(&dir.join("control.txt"), (1600, 1700), 120, |_| (), |_| ()).unwrap();
    let mut runtime = connect(&link);
    assert!(matches!(events.recv_timeout(Duration::from_secs(2)), Ok(GameEvent::Connected { .. })));

    let rot = Quat::from_rotation_y(0.35);
    let [qx, qy, qz, qw] = rot.to_array();
    let left_pos = [0.22, 1.55, -0.40];
    let right_pos = [0.28, 1.55, -0.42];
    runtime
        .write_all(&frame_message(1, 500_000, [[qx, qy, qz, qw, left_pos[0], left_pos[1], left_pos[2]], [qx, qy, qz, qw, right_pos[0], right_pos[1], right_pos[2]]]))
        .unwrap();
    match events.recv_timeout(Duration::from_secs(2)).unwrap() {
        GameEvent::Frame(f) => {
            let left = f.views[0].pose.expect("left eye pose is valid");
            let right = f.views[1].pose.expect("right eye pose is valid");
            assert!(left.orientation.dot(rot).abs() > 0.9999);
            assert!((left.position - Vec3::from_array(left_pos)).length() < 1e-5);
            assert!((right.position - Vec3::from_array(right_pos)).length() < 1e-5);
        }
        _ => panic!("expected frame"),
    }

    // Zero quaternion or non-finite coordinate yields None so the host falls back cleanly.
    runtime.write_all(&frame_message(2, 600_000, [[0.0, 0.0, 0.0, 0.0, 0.0, 1.6, 0.0], [0.0, 0.0, 0.0, 1.0, f32::NAN, 1.6, 0.0]])).unwrap();
    match events.recv_timeout(Duration::from_secs(2)).unwrap() {
        GameEvent::Frame(f) => {
            assert_eq!(f.views[0].pose, None);
            assert_eq!(f.views[1].pose, None);
        }
        _ => panic!("expected frame"),
    }
    fs::remove_dir_all(&dir).ok();
}
