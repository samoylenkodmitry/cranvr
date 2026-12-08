use super::*;
use cranpose_xr::{Button, FieldOfView, Squeeze, Thumbstick, Trigger};
/// The wrist's place among the hand's joints
const HAND_WRIST: usize = cranpose_xr::HandJointType::Wrist.index();
use cranvr_proto::{
    identity::Identity,
    link::{HostListener, Incoming, MediaMode},
    message::{negotiate, ClientCaps, HostWishes},
    wire::Codec,
};
use std::{sync::mpsc, thread};

fn pose_at(x: f32, y: f32, z: f32) -> XrPose {
    XrPose::at([x, y, z])
}

fn eye(x: f32) -> RenderViewpoint {
    RenderViewpoint {
        pose: pose_at(x, 1.6, 0.0),
        local_pose: pose_at(x, 0.0, 0.0),
        field_of_view: FieldOfView { angle_left: -0.8, angle_right: 0.7, angle_up: 0.75, angle_down: -0.9 },
    }
}

fn frame() -> XrFrame {
    let mut xr = XrFrame::default();
    xr.now = Duration::from_secs(100);
    xr.predicted_display_time = Duration::from_secs(100) + Duration::from_millis(17);
    xr.period = Duration::from_micros(8333);
    xr.device_pose = Some(pose_at(0.0, 1.6, 0.0));
    xr.left_eye = Some(eye(-0.032));
    xr.right_eye = Some(eye(0.032));
    xr
}

#[test]
fn the_display_time_is_the_clock_reading_plus_the_runtimes_lead() {
    let read = FrameReader::default().read(&frame(), 5_000_000_000);
    // The runtime's clock reads 100 s while the client's reads 5 s
    assert_eq!(read.display, Display { time: 5_017_000_000, period: 8_333_000, offset: -95_000_000_000 });
    let sent = read.frame.unwrap();
    assert_eq!((sent.sample_time, sent.display_time), (5_000_000_000, 5_017_000_000));
}

#[test]
fn a_time_of_the_client_becomes_a_time_of_the_runtime() {
    let feed = Feed::default();
    assert_eq!(feed.to_runtime_time(5_000_000_000), None);
    feed.push(FrameReader::default().read(&frame(), 5_000_000_000), None);
    // The frame's clock reading was 5 s on the client and 100 s on the runtime
    assert_eq!(feed.to_runtime_time(5_017_000_000), Some(Duration::from_millis(100_017)));
    assert_eq!(feed.to_runtime_time(4_990_000_000), Some(Duration::from_millis(99_990)));
}

#[test]
fn the_views_carry_the_angles_and_the_eyes_place_in_the_head() {
    let views = FrameReader::default().read(&frame(), 1).views.unwrap();
    assert_eq!(views.fov[0], Fov { left: -0.8, right: 0.7, up: 0.75, down: -0.9 });
    assert_eq!(views.eye_pose[0].position, [-0.032, 0.0, 0.0]);
    assert_eq!(views.eye_pose[1].position, [0.032, 0.0, 0.0]);
}

#[test]
fn a_head_that_is_not_tracked_sends_no_frame() {
    let mut xr = frame();
    xr.device_pose = None;
    xr.left_eye = None;
    let read = FrameReader::default().read(&xr, 1);
    assert!(read.frame.is_none() && read.views.is_none());
    assert_eq!(read.display.period, 8_333_000);
}

#[test]
fn the_head_velocity_follows_two_frames() {
    let mut reader = FrameReader::default();
    let mut xr = frame();
    reader.read(&xr, 1);
    xr.predicted_display_time += Duration::from_millis(10);
    xr.device_pose = Some(pose_at(0.01, 1.6, -0.02));
    let head = reader.read(&xr, 2).frame.unwrap().head;
    assert!((head.linear_velocity[0] - 1.0).abs() < 1e-3 && (head.linear_velocity[2] + 2.0).abs() < 1e-3);
    assert_eq!(head.angular_velocity, [0.0; 3]);
}

#[test]
fn the_runtimes_velocities_of_the_head_count_and_the_estimate_fills_the_gaps() {
    let mut reader = FrameReader::default();
    let mut xr = frame();
    xr.device_linear_velocity = Some([0.5, 0.0, -0.25]);
    xr.device_angular_velocity = Some([0.0, 1.5, 0.0]);
    let head = reader.read(&xr, 1).frame.unwrap().head;
    assert_eq!((head.linear_velocity, head.angular_velocity), ([0.5, 0.0, -0.25], [0.0, 1.5, 0.0]));
    // A runtime that gives only the linear velocity leaves the angular one to the estimate
    xr.predicted_display_time += Duration::from_millis(10);
    xr.device_pose = Some(pose_at(0.01, 1.6, 0.0));
    xr.device_linear_velocity = Some([2.0, 0.0, 0.0]);
    xr.device_angular_velocity = None;
    let head = reader.read(&xr, 2).frame.unwrap().head;
    assert_eq!(head.linear_velocity, [2.0, 0.0, 0.0]);
    assert_eq!(head.angular_velocity, [0.0; 3]);
    // A velocity that is not a number does not reach the host
    xr.device_linear_velocity = Some([f32::NAN, 0.0, 0.0]);
    assert!(reader.read(&xr, 3).frame.unwrap().head.linear_velocity.iter().all(|v| v.is_finite()));
}

#[test]
fn the_floor_comes_from_the_stage() {
    let mut xr = frame();
    assert_eq!(FrameReader::default().read(&xr, 1).floor, None);
    xr.stage_pose = Some(pose_at(0.3, -1.62, 0.1));
    assert_eq!(FrameReader::default().read(&xr, 1).floor, Some(-1.62));
}

#[test]
fn a_gap_between_frames_gives_no_velocity() {
    let mut reader = FrameReader::default();
    let mut xr = frame();
    reader.read(&xr, 1);
    xr.predicted_display_time += Duration::from_millis(200);
    xr.device_pose = Some(pose_at(1.0, 1.6, 0.0));
    assert_eq!(reader.read(&xr, 2).frame.unwrap().head.linear_velocity, [0.0; 3]);
}

#[test]
fn a_controller_gives_its_grip_pose_and_buttons() {
    let mut xr = frame();
    xr.right_controller = Controller {
        grip: Some(TrackedPose { pose: pose_at(0.2, 1.1, -0.3), linear_velocity: Some([1.0, 0.0, 0.0]), angular_velocity: None }),
        aim: Some(TrackedPose { pose: XrPose { orientation: [0.0, 0.382_683_43, 0.0, 0.923_879_5], position: [0.2, 1.05, -0.4] }, linear_velocity: Some([1.0, 0.1, 0.0]), angular_velocity: Some([0.0, 0.5, 0.0]) }),
        trigger: Trigger { value: 0.75, pressed: true, touched: true },
        squeeze: Squeeze { value: 0.25, pressed: false },
        thumbstick: Thumbstick { x: 0.5, y: -1.0, pressed: true, touched: true },
        primary: Button { pressed: true, touched: true },
        secondary: Button { pressed: false, touched: true },
        menu: false,
        thumbrest_touched: true,
        ..Controller::default()
    };
    let read = FrameReader::default().read(&xr, 1).frame.unwrap();
    assert!(read.left_grip.is_none() && read.left_aim.is_none());
    let grip = read.right_grip.unwrap();
    assert_eq!((grip.pose.position, grip.linear_velocity, grip.angular_velocity), ([0.2, 1.1, -0.3], [1.0, 0.0, 0.0], [0.0; 3]));
    // The aim pose has its own place and velocities: the client adds no offset to either pose
    let aim = read.right_aim.unwrap();
    assert_eq!((aim.pose.position, aim.linear_velocity, aim.angular_velocity), ([0.2, 1.05, -0.4], [1.0, 0.1, 0.0], [0.0, 0.5, 0.0]));
    assert_eq!((grip.pose.orientation, aim.pose.orientation), ([0.0, 0.0, 0.0, 1.0], [0.0, 0.382_683_43, 0.0, 0.923_879_5]));
    let input = read.input.hands[1];
    assert_eq!(input.buttons, bit::PRIMARY | bit::STICK_CLICK | bit::TRIGGER_CLICK);
    assert_eq!(input.touches, bit::PRIMARY | bit::SECONDARY | bit::STICK_CLICK | bit::TRIGGER_CLICK | bit::THUMB_REST);
    assert_eq!((input.trigger, input.grip, input.stick), (0.75, 0.25, [0.5, -1.0]));
    assert_eq!(read.input.hands[0], HandInput::default());
}

#[test]
fn an_app_without_the_focus_sends_no_tracking_and_no_input_and_tells_the_host_once() {
    use std::sync::atomic::AtomicU8;
    let (link, inbox) = loopback();
    let link = std::sync::Arc::new(link);
    let feed = std::sync::Arc::new(Feed::default());
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let focus = std::sync::Arc::new(AtomicU8::new(0));
    let sender = {
        let (link, feed, stop, focus) = (link.clone(), feed.clone(), stop.clone(), focus.clone());
        let hello = FrameReader::default().read(&frame(), 1).views.unwrap();
        let now = move || [Focus::Focused, Focus::Visible, Focus::Hidden][usize::from(focus.load(Ordering::Relaxed))];
        thread::spawn(move || send_loop(&link, &feed, true, 120.0, hello, &now, &stop))
    };
    let next = |what: &str| inbox.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("no {what}"));
    let mut reader = FrameReader::default();
    let mut xr = frame();
    xr.right_controller.primary = Button { pressed: true, touched: true };
    feed.push(reader.read(&xr, 100), None);
    assert!(matches!(next("tracking"), Heard::Datagram(ClientDatagram::Tracking(t)) if t.sample_time == 100));
    assert!(matches!(next("input"), Heard::Datagram(ClientDatagram::InputHold(_))));

    // The system's menu takes the focus: the host hears it once, and the frames after it go nowhere
    focus.store(1, Ordering::Relaxed);
    feed.wake();
    loop {
        if let Heard::Control(ClientMsg::Focus(state)) = next("the focus") {
            assert_eq!(state, Focus::Visible);
            break;
        }
    }
    for sample in 200..210 {
        feed.push(reader.read(&xr, sample), None);
        thread::sleep(Duration::from_millis(5));
    }
    // The headset hides the app: one more message, and still nothing else
    focus.store(2, Ordering::Relaxed);
    feed.wake();
    let mut messages = Vec::new();
    let quiet_until = Instant::now() + Duration::from_millis(300);
    while Instant::now() < quiet_until {
        feed.push(reader.read(&xr, 300), None);
        if let Ok(heard) = inbox.recv_timeout(Duration::from_millis(20)) {
            messages.push(heard);
        }
    }
    assert!(
        messages.iter().all(|heard| matches!(heard, Heard::Control(ClientMsg::Focus(Focus::Hidden)) | Heard::Datagram(ClientDatagram::Ping(_)))),
        "only the focus and pings go out while the app is not focused"
    );
    assert_eq!(messages.iter().filter(|heard| matches!(heard, Heard::Control(ClientMsg::Focus(_)))).count(), 1);

    // The focus returns: the host hears it, and the next frame goes out
    focus.store(0, Ordering::Relaxed);
    feed.wake();
    let mut saw = (false, false);
    while saw != (true, true) {
        feed.push(reader.read(&xr, 400), None);
        match inbox.recv_timeout(Duration::from_millis(50)) {
            Ok(Heard::Control(ClientMsg::Focus(state))) => {
                assert_eq!(state, Focus::Focused);
                saw.0 = true;
            }
            Ok(Heard::Datagram(ClientDatagram::Tracking(t))) if t.sample_time == 400 => saw.1 = true,
            _ => {}
        }
    }
    stop.store(true, Ordering::Relaxed);
    sender.join().unwrap();
}

#[test]
fn a_wake_ends_the_senders_wait_at_once() {
    let feed = std::sync::Arc::new(Feed::default());
    let waker = {
        let feed = feed.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            feed.wake();
        })
    };
    let mut tracked = Box::new(TrackedFrame::new());
    let started = Instant::now();
    let wake = feed.wait(Duration::from_secs(10), &mut tracked);
    assert!(started.elapsed() < Duration::from_secs(5), "the wait ran to its timeout");
    assert!(wake.frame.is_none() && wake.recenters.is_empty());
    waker.join().unwrap();
    // The poke is used up: the next wait runs to its timeout
    let started = Instant::now();
    feed.wait(Duration::from_millis(100), &mut tracked);
    assert!(started.elapsed() >= Duration::from_millis(90));
}

#[test]
fn a_hand_pointer_counts_for_a_moment_after_the_last_frame_that_had_one() {
    let feed = Feed::default();
    assert!(!feed.hand_points());
    let mut read = FrameReader::default().read(&frame(), 1);
    assert!(!read.hand_pointer);
    read.hand_pointer = true;
    feed.push(read.clone(), None);
    assert!(feed.hand_points());
    read.hand_pointer = false;
    feed.push(read, None);
    assert!(feed.hand_points(), "a hand that the cameras lose for a moment keeps the answer");
}

#[test]
fn a_hand_that_the_cameras_track_is_no_controller() {
    let mut xr = frame();
    let pointing = |profile| Controller {
        profile: Some(profile),
        aim: Some(TrackedPose { pose: pose_at(0.2, 1.1, -0.4), linear_velocity: None, angular_velocity: None }),
        grip: Some(TrackedPose { pose: pose_at(0.2, 1.1, -0.3), linear_velocity: None, angular_velocity: None }),
        trigger: Trigger { value: 0.9, pressed: true, touched: true },
        squeeze: Squeeze { value: 0.8, pressed: true },
        ..Controller::default()
    };
    // The left hand holds a Touch controller. The right hand is a hand that the cameras track, and its pinch
    // is the trigger of the hand interaction profile.
    xr.left_controller = pointing(InteractionProfile::MetaTouchPlus);
    xr.right_controller = pointing(InteractionProfile::ExtHand);
    let read = FrameReader::default().read(&xr, 1).frame.unwrap();
    assert!(read.left_grip.is_some() && read.left_aim.is_some());
    assert_eq!(read.input.hands[0].trigger, 0.9);
    assert!(read.right_grip.is_none() && read.right_aim.is_none());
    assert_eq!(read.input.hands[1], HandInput::default());
    // Microsoft's hand interaction is a hand too
    xr.right_controller = pointing(InteractionProfile::MicrosoftHand);
    assert!(FrameReader::default().read(&xr, 1).frame.unwrap().right_grip.is_none());
}

#[test]
fn a_recenter_keeps_its_distance_from_the_frames_clock() {
    let mut xr = frame();
    xr.recenter = Some(XrRecenter {
        change_time: xr.now + Duration::from_millis(20),
        pose_in_previous_space: Some(pose_at(0.5, 0.0, 0.25)),
    });
    let mut reader = FrameReader::default();
    let read = reader.read(&xr, 9_000_000_000);
    let recenter = read.recenter.unwrap();
    assert_eq!(recenter.change_time, 9_020_000_000);
    assert_eq!(recenter.origin.unwrap().position, [0.5, 0.0, 0.25]);
    // The velocity restarts, since the two spaces differ
    assert_eq!(reader.read(&frame(), 9_010_000_000).frame.unwrap().head.linear_velocity, [0.0; 3]);
}

#[test]
fn the_feed_wakes_the_sender_at_each_push_and_keeps_every_recenter() {
    let feed = Feed::default();
    let mut tracked = Box::new(TrackedFrame::new());
    assert!(feed.wait(Duration::from_millis(1), &mut tracked).frame.is_none());
    let mut reader = FrameReader::default();
    // Frames that come while no sender runs replace each other, and no sender is late. The frame of
    // 2 is still there when the sender starts, and the frame of 10 replaces it with no sender late.
    feed.push(reader.read(&frame(), 1), None);
    feed.push(reader.read(&frame(), 2), None);
    assert_eq!(feed.replaced(), Replaced::default());
    let _sending = feed.sending();
    feed.push(reader.read(&frame(), 10), None);
    let mut xr = frame();
    xr.recenter = Some(XrRecenter { change_time: xr.now, pose_in_previous_space: None });
    feed.push(reader.read(&xr, 20), None);
    feed.push(reader.read(&xr, 30), None);
    let wake = feed.wait(Duration::from_millis(1), &mut tracked);
    // Only the newest frame is left. Both recenters are kept
    assert_eq!(wake.frame.unwrap().frame.sample_time, 30);
    assert_eq!(wake.recenters.len(), 2);
    assert!(wake.views.is_some());
    assert!(feed.is_live());
    assert!(feed.wait(Duration::from_millis(1), &mut tracked).frame.is_none());
    // The counters say how late the sender took the frames: two of three frames were replaced in a
    // row. A frame that the sender takes in time starts the count of a run again.
    assert_eq!(feed.replaced(), Replaced { frames: 3, replaced: 2, longest_run: 2 });
    for at in [40, 50] {
        feed.push(reader.read(&frame(), at), None);
    }
    feed.wait(Duration::ZERO, &mut tracked);
    assert_eq!(feed.replaced(), Replaced { frames: 5, replaced: 3, longest_run: 2 });
}

#[test]
fn views_differ_when_the_eyes_move_apart() {
    let views = placeholder_views();
    assert!(!views_differ(&views, &views));
    let mut wider = views;
    wider.eye_pose[1].position[0] += 0.002;
    assert!(views_differ(&views, &wider));
    let mut rounded = views;
    rounded.eye_pose[1].position[0] += 0.0001;
    assert!(!views_differ(&views, &rounded));
}

/// A host and a client on loopback with the media over TCP. The host's messages go to a channel.
fn loopback() -> (ClientLink, mpsc::Receiver<Heard>) {
    let listener = HostListener::bind("127.0.0.1:0", Identity::from_seed([4; 32])).unwrap();
    let addr = listener.local_addr().unwrap();
    let (heard, inbox) = mpsc::channel();
    thread::spawn(move || {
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
        let host = pending.accept(stream, MediaMode::Tcp, 60_000).unwrap();
        host.duplex.read_tcp(|incoming| match incoming {
            Incoming::Control(message) => drop(heard.send(Heard::Control(message))),
            Incoming::Datagram(datagram) => drop(heard.send(Heard::Datagram(datagram))),
            Incoming::Media(_) => {}
        });
    });
    let identity = Identity::from_seed([3; 32]);
    let caps = ClientCaps {
        name: "test".into(),
        eye_size: [1680, 1760],
        views: placeholder_views(),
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
    (ClientLink::connect(addr, &caps, &identity, None, Duration::from_secs(10)).unwrap(), inbox)
}

enum Heard {
    Control(ClientMsg),
    Datagram(ClientDatagram),
}

#[test]
fn a_hand_that_the_app_holds_back_travels_in_the_datagram_of_its_input() {
    let (link, inbox) = loopback();
    let link = std::sync::Arc::new(link);
    let feed = std::sync::Arc::new(Feed::default());
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let sender = {
        let (link, feed, stop) = (link.clone(), feed.clone(), stop.clone());
        let hello = FrameReader::default().read(&frame(), 1).views.unwrap();
        thread::spawn(move || send_loop(&link, &feed, true, 120.0, hello, &|| Focus::Focused, &stop))
    };
    let mut reader = FrameReader::default();
    // The right trigger is pulled and a panel holds the right hand
    let mut xr = frame();
    xr.right_controller.trigger = Trigger { value: 0.9, pressed: true, touched: true };
    let mut read = reader.read(&xr, 100);
    read.frame.as_mut().unwrap().held = [false, true];
    feed.push(read, None);
    let held = loop {
        if let Heard::Datagram(ClientDatagram::InputHold(hold)) = inbox.recv_timeout(Duration::from_secs(10)).expect("no input") {
            break hold;
        }
    };
    // The input is the real one: the host does the holding back
    assert_eq!(held.held, [false, true]);
    assert!(held.input.hands[1].trigger > 0.8);
    stop.store(true, Ordering::Relaxed);
    feed.wake();
    sender.join().unwrap();
}

#[test]
fn the_sender_sends_each_frame_the_input_when_it_changes_and_every_recenter() {
    let (link, inbox) = loopback();
    let link = std::sync::Arc::new(link);
    let feed = std::sync::Arc::new(Feed::default());
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let sender = {
        let (link, feed, stop) = (link.clone(), feed.clone(), stop.clone());
        let hello = FrameReader::default().read(&frame(), 1).views.unwrap();
        thread::spawn(move || send_loop(&link, &feed, true, 120.0, hello, &|| Focus::Focused, &stop))
    };
    let next = |what: &str| inbox.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("no {what}"));
    let mut reader = FrameReader::default();

    // The first frame carries a pressed button: tracking, then the input
    let mut xr = frame();
    xr.right_controller.primary = Button { pressed: true, touched: true };
    feed.push(reader.read(&xr, 100), None);
    let Heard::Datagram(ClientDatagram::Tracking(tracking)) = next("tracking") else { panic!("not tracking") };
    assert_eq!((tracking.sample_time, tracking.head.pose.position), (100, [0.0, 1.6, 0.0]));
    let Heard::Datagram(ClientDatagram::InputHold(InputHold { input, held })) = next("input") else { panic!("not input") };
    assert_eq!(input.hands[1].buttons, bit::PRIMARY);
    // No panel holds a hand back in this frame
    assert_eq!(held, [false, false]);

    // The same input again sends tracking only: the next message is the next sample
    feed.push(reader.read(&xr, 200), None);
    let Heard::Datagram(ClientDatagram::Tracking(tracking)) = next("tracking") else { panic!("not tracking") };
    assert_eq!(tracking.sample_time, 200);

    // A recenter goes over the control path, with the frame that follows it
    let mut xr = frame();
    xr.recenter = Some(XrRecenter { change_time: xr.now + Duration::from_millis(5), pose_in_previous_space: None });
    feed.push(reader.read(&xr, 300), None);
    let mut saw = (false, false);
    while saw != (true, true) {
        match next("recenter") {
            Heard::Control(ClientMsg::Recenter(recenter)) => {
                assert_eq!(recenter.change_time, 300 + 5_000_000);
                saw.0 = true;
            }
            Heard::Datagram(ClientDatagram::Tracking(tracking)) if tracking.sample_time == 300 => saw.1 = true,
            _ => {}
        }
    }

    // The floor goes once. It goes again when it moves by more than a centimeter
    let mut xr = frame();
    xr.stage_pose = Some(pose_at(0.0, -1.6, 0.0));
    feed.push(reader.read(&xr, 350), None);
    loop {
        if let Heard::Control(ClientMsg::Floor(height)) = next("floor") {
            assert_eq!(height, -1.6);
            break;
        }
    }
    xr.stage_pose = Some(pose_at(0.0, -1.605, 0.0));
    feed.push(reader.read(&xr, 360), None);
    xr.stage_pose = Some(pose_at(0.0, -1.5, 0.0));
    feed.push(reader.read(&xr, 370), None);
    loop {
        if let Heard::Control(ClientMsg::Floor(height)) = next("floor again") {
            assert_eq!(height, -1.5, "the move of half a centimeter did not go out");
            break;
        }
    }

    // A change of the distance between the eyes goes to the host as new views
    let mut xr = frame();
    xr.right_eye = Some(eye(0.04));
    feed.push(reader.read(&xr, 400), None);
    loop {
        if let Heard::Control(ClientMsg::Views(views)) = next("views") {
            assert_eq!(views.eye_pose[1].position[0], 0.04);
            break;
        }
    }
    assert_eq!(feed.host_views().unwrap().eye_pose[1].position[0], 0.04);

    stop.store(true, Ordering::Relaxed);
    sender.join().unwrap();
}

#[test]
fn a_window_without_a_headset_sends_placeholder_frames_on_its_own() {
    let (link, inbox) = loopback();
    let link = std::sync::Arc::new(link);
    let feed = std::sync::Arc::new(Feed::default());
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let sender = {
        let (link, feed, stop) = (link.clone(), feed.clone(), stop.clone());
        thread::spawn(move || send_loop(&link, &feed, false, 120.0, placeholder_views(), &|| Focus::Focused, &stop))
    };
    let mut heard = 0;
    while heard < 3 {
        if let Heard::Datagram(ClientDatagram::Tracking(tracking)) = inbox.recv_timeout(Duration::from_secs(10)).unwrap() {
            assert_eq!(tracking.head.pose.position, [0.0, 1.6, 0.0]);
            // Both hands have a grip pose and no aim pose
            assert!(tracking.left_grip.is_some() && tracking.right_grip.is_some());
            assert!(tracking.left_aim.is_none() && tracking.right_aim.is_none());
            heard += 1;
        }
    }
    stop.store(true, Ordering::Relaxed);
    sender.join().unwrap();
}

#[test]
fn the_feed_gives_the_newest_frame_once_with_its_own_tracked_data() {
    let feed = Feed::default();
    let mut reader = FrameReader::default();
    let mut scratch = Box::new(TrackedFrame::new());
    let mut taken = Box::new(TrackedFrame::new());
    assert!(feed.wait(Duration::ZERO, &mut taken).frame.is_none(), "nothing came yet");
    // The newer frame replaces the older one together with its data. It goes once
    for at in [7, 8] {
        scratch.sample_time = at;
        feed.push(reader.read(&frame(), at), Some(&mut scratch));
    }
    let fed = feed.wait(Duration::ZERO, &mut taken).frame.unwrap();
    assert_eq!((fed.frame.sample_time, fed.tracked, taken.sample_time), (8, true, 8));
    assert!(feed.wait(Duration::ZERO, &mut taken).frame.is_none());
    // A newer frame without data takes the place of a frame with data: no data goes with it
    scratch.sample_time = 9;
    feed.push(reader.read(&frame(), 9), Some(&mut scratch));
    feed.push(reader.read(&frame(), 10), None);
    let fed = feed.wait(Duration::ZERO, &mut taken).frame.unwrap();
    assert_eq!((fed.frame.sample_time, fed.tracked), (10, false));
    // The wish and the offer keep only the bits that this version knows
    feed.set_wish(Features(0xff));
    assert_eq!(feed.wish(), Features::ALL);
    feed.set_offer(Features::HANDS);
    assert_eq!(feed.offer(), Features::HANDS);
}

fn tracked_right_hand(xr: &mut XrFrame, x: f32) {
    let mut hand = cranpose_xr::HandState { tracking_state: cranpose_xr::TrackingState::Tracking, ..Default::default() };
    for (i, joint) in hand.joints.iter_mut().enumerate() {
        *joint = cranpose_xr::HandJoint { pose: pose_at(x + 0.005 * i as f32, 1.2, -0.4), radius: 0.01, valid: true, tracked: true };
    }
    xr.right_hand = hand;
}

/// Everything that the host hears for about a third of a second
fn heard_for_a_moment(inbox: &mpsc::Receiver<Heard>) -> Vec<Heard> {
    let mut all = Vec::new();
    while let Ok(heard) = inbox.recv_timeout(Duration::from_millis(400)) {
        all.push(heard);
    }
    all
}

fn datagrams(heard: &[Heard]) -> Vec<&ClientDatagram> {
    heard.iter().filter_map(|h| if let Heard::Datagram(d) = h { Some(d) } else { None }).collect()
}

#[test]
fn the_sender_offers_what_the_headset_has_and_sends_only_what_the_host_wished() {
    let (link, inbox) = loopback();
    let link = std::sync::Arc::new(link);
    let feed = std::sync::Arc::new(Feed::default());
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let sender = {
        let (link, feed, stop) = (link.clone(), feed.clone(), stop.clone());
        let hello = FrameReader::default().read(&frame(), 1).views.unwrap();
        thread::spawn(move || send_loop(&link, &feed, true, 120.0, hello, &|| Focus::Focused, &stop))
    };
    let mut reader = FrameReader::default();
    // A headset frame with its tracked data, as the frame loop hands it over
    let mut push = |xr: &XrFrame, at: Nanos, offer: Features| {
        let read = reader.read(xr, at);
        let tracked = reader.read_tracked(xr, &read, &feed);
        // The test's capabilities cannot be Active: Cranpose builds them from a runtime
        feed.set_offer(offer);
        feed.push(read, tracked);
    };
    let offered = Features::HANDS.union(Features::BODY).union(Features::FACE);

    // The host wished nothing: the offer goes once, and no tracking datagram besides the head's
    let mut xr = frame();
    tracked_right_hand(&mut xr, 0.25);
    push(&xr, 100, offered);
    let heard = heard_for_a_moment(&inbox);
    let offers: Vec<Features> = heard.iter().filter_map(|h| if let Heard::Control(ClientMsg::TrackingOffer(f)) = h { Some(*f) } else { None }).collect();
    assert_eq!(offers, [offered]);
    assert!(datagrams(&heard).iter().all(|d| matches!(d, ClientDatagram::Tracking(_) | ClientDatagram::InputHold(_))), "nothing was wished");

    // The same offer again goes no more. The host wishes the hands: the right one arrives with its joints.
    feed.set_wish(Features::HANDS);
    push(&xr, 200, offered);
    let heard = heard_for_a_moment(&inbox);
    assert!(!heard.iter().any(|h| matches!(h, Heard::Control(ClientMsg::TrackingOffer(_)))));
    let hands: Vec<&Hands> = datagrams(&heard).into_iter().filter_map(|d| if let ClientDatagram::Hands(h) = d { Some(h) } else { None }).collect();
    assert_eq!(hands.len(), 1);
    assert_eq!(hands[0].sample_time, 200);
    assert!(hands[0].left.is_none());
    let joints = hands[0].right.as_ref().unwrap().joints().unwrap();
    assert!((joints[HAND_WRIST].pose.position[0] - (0.25 + 0.005)).abs() < 2e-4 && (joints[25].pose.position[0] - (0.25 + 0.125)).abs() < 2e-4);
    assert_eq!(hands[0].right.as_ref().unwrap().root.pose.position, [0.25 + 0.005, 1.2, -0.4]);

    // A lost hand goes once, as no hand at all. Then the sender sends no hands.
    let lost = frame();
    push(&lost, 300, offered);
    push(&lost, 400, offered);
    let heard = heard_for_a_moment(&inbox);
    let hands: Vec<&Hands> = datagrams(&heard).into_iter().filter_map(|d| if let ClientDatagram::Hands(h) = d { Some(h) } else { None }).collect();
    assert_eq!(hands.len(), 1, "the loss goes once");
    assert!(hands[0].left.is_none() && hands[0].right.is_none());

    // The host wishes the full body and the face. The face is valid, the body has 84 joints.
    feed.set_wish(Features::FULL_BODY.union(Features::FACE));
    let mut xr = frame();
    xr.body.active = true;
    xr.body.joint_count = 84;
    xr.body.confidence = 0.5;
    for (i, joint) in xr.body.joints.iter_mut().enumerate() {
        *joint = cranpose_xr::BodyJoint { pose: pose_at(0.0, 0.02 * i as f32, 0.0), valid: true, tracked: true };
    }
    xr.meta_face.is_valid = true;
    xr.meta_face.weights[3] = 1.0;
    push(&xr, 500, offered);
    let heard = heard_for_a_moment(&inbox);
    let sent = datagrams(&heard);
    let body = sent.iter().find_map(|d| if let ClientDatagram::Body(b) = d { Some(b) } else { None }).expect("a body");
    assert_eq!((body.set, body.sample_time, body.confidence), (cranvr_proto::tracking::BodySet::Full, 500, 0.5));
    assert!((body.joints().unwrap()[83].pose.position[1] - 0.02 * 83.0).abs() < 2e-4);
    let face = sent.iter().find_map(|d| if let ClientDatagram::Face(f) = d { Some(f) } else { None }).expect("a face");
    assert_eq!(face.weights().unwrap()[3], 1.0);
    assert!(!sent.iter().any(|d| matches!(d, ClientDatagram::Hands(_) | ClientDatagram::Eyes(_))), "the hands and the eyes were not wished");
    assert_eq!(face.flags, cranvr_proto::tracking::face::VALID, "no source was named");

    // The headset learns that its face comes from the microphone, as a Quest 3's does. The offer
    // goes again with the source, and each sample says it too.
    xr.meta_face.data_source = Some(cranpose_xr::FaceDataSource::Audio);
    let with_source = offered.union(Features::FACE_AUDIO);
    push(&xr, 550, with_source);
    let heard = heard_for_a_moment(&inbox);
    let offers: Vec<Features> = heard.iter().filter_map(|h| if let Heard::Control(ClientMsg::TrackingOffer(f)) = h { Some(*f) } else { None }).collect();
    assert_eq!(offers, [with_source]);
    assert!(with_source.offers_face_audio() && !with_source.offers_face_visual());
    let face = datagrams(&heard).into_iter().find_map(|d| if let ClientDatagram::Face(f) = d { Some(f.clone()) } else { None }).expect("a face");
    assert_eq!(face.flags, cranvr_proto::tracking::face::VALID | cranvr_proto::tracking::face::FROM_AUDIO);

    // The host wishes the eyes only
    feed.set_wish(Features::EYES);
    let mut xr = frame();
    xr.eyes.gaze = Some(XrPose { position: [0.0, 1.6, 0.0], orientation: [0.0, 0.0, 0.0, 1.0] });
    push(&xr, 600, Features::EYES);
    let heard = heard_for_a_moment(&inbox);
    assert!(heard.iter().any(|h| matches!(h, Heard::Control(ClientMsg::TrackingOffer(f)) if *f == Features::EYES)), "a changed offer goes again");
    assert!(datagrams(&heard).iter().any(|d| matches!(d, ClientDatagram::Eyes(e) if e.sample_time == 600 && e.gaze.is_some())));

    stop.store(true, Ordering::Relaxed);
    sender.join().unwrap();
}

/// A sender over a loopback link that stands at its focus check, right after its wait for a frame,
/// until the test lets it go on. The test lands frames at that exact point.
struct StandingSender {
    feed: std::sync::Arc<Feed>,
    inbox: mpsc::Receiver<Heard>,
    standing: mpsc::Receiver<()>,
    go: Option<mpsc::SyncSender<()>>,
    stop: std::sync::Arc<AtomicBool>,
    sender: Option<thread::JoinHandle<()>>,
}

impl StandingSender {
    fn start(wish: Features) -> Self {
        let (link, inbox) = loopback();
        let link = std::sync::Arc::new(link);
        let feed = std::sync::Arc::new(Feed::default());
        feed.set_wish(wish);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let (stands, standing) = mpsc::channel::<()>();
        let (go, gate) = mpsc::sync_channel::<()>(0);
        let sender = {
            let (feed, stop) = (feed.clone(), stop.clone());
            let hello = FrameReader::default().read(&frame(), 1).views.unwrap();
            thread::spawn(move || {
                let focus = || {
                    stands.send(()).ok();
                    gate.recv().ok();
                    Focus::Focused
                };
                send_loop(&link, &feed, true, 120.0, hello, &focus, &stop)
            })
        };
        Self { feed, inbox, standing, go: Some(go), stop, sender: Some(sender) }
    }

    /// Waits until the sender stands at its focus check
    fn stands(&self) {
        self.standing.recv().unwrap();
    }

    /// Lets the sender go on to its next focus check
    fn step(&self) {
        self.go.as_ref().unwrap().send(()).unwrap();
    }

    /// Lets the sender run freely and returns all that the host heard
    fn finish(mut self) -> Vec<Heard> {
        drop(self.go.take());
        let heard = heard_for_a_moment(&self.inbox);
        self.stop.store(true, Ordering::Relaxed);
        self.sender.take().unwrap().join().unwrap();
        heard
    }
}

#[test]
fn frames_that_land_while_the_sender_works_keep_their_hands_and_the_loss_reaches_the_host() {
    let sender = StandingSender::start(Features::HANDS);
    let mut reader = FrameReader::default();
    let mut push = |xr: &XrFrame, at: Nanos| {
        let read = reader.read(xr, at);
        let tracked = reader.read_tracked(xr, &read, &sender.feed);
        sender.feed.push(read, tracked);
    };
    // The sender stands after a wait that found no frame. It takes the frame of 200 at its next wait.
    sender.stands();
    let mut held = frame();
    tracked_right_hand(&mut held, 0.25);
    push(&held, 200);
    sender.step();
    sender.stands();
    // The sender holds the frame of 200. The hand goes at 300. The frame of 400 replaces that of 300.
    push(&frame(), 300);
    push(&frame(), 400);
    let heard = sender.finish();
    let sent = datagrams(&heard);
    let poses: Vec<Nanos> = sent.iter().filter_map(|d| if let ClientDatagram::Tracking(t) = d { Some(t.sample_time) } else { None }).collect();
    assert_eq!(poses, [200, 400], "the newest frame wins for the poses");
    let hands: Vec<(Nanos, bool)> = sent.iter().filter_map(|d| if let ClientDatagram::Hands(h) = d { Some((h.sample_time, h.right.is_some())) } else { None }).collect();
    assert_eq!(hands, [(200, true), (400, false)], "the hand of 200 goes with its frame. The loss goes with the newest frame");
}

/// A frame in which the right controller's A is down or up
fn with_a(down: bool) -> XrFrame {
    let mut xr = frame();
    xr.right_controller.primary = Button { pressed: down, touched: down };
    xr
}

#[test]
fn a_press_and_its_release_in_frames_that_the_sender_missed_reach_the_host() {
    let sender = StandingSender::start(Features::NONE);
    let mut reader = FrameReader::default();
    sender.stands();
    sender.feed.push(reader.read(&with_a(false), 200), None);
    sender.step();
    sender.stands();
    // The sender holds the frame of 200. A goes down at 300 and up at 400, and the frame of 400
    // replaces that of 300.
    sender.feed.push(reader.read(&with_a(true), 300), None);
    sender.feed.push(reader.read(&with_a(false), 400), None);
    let heard = sender.finish();
    let inputs: Vec<(Nanos, u32, u8, u8)> = datagrams(&heard)
        .iter()
        .filter_map(|d| match d {
            ClientDatagram::InputHold(h) => {
                let right = h.input.hands[1];
                Some((h.input.sample_time, right.buttons & bit::PRIMARY, right.edges.buttons[0], right.edges.touches[0]))
            }
            _ => None,
        })
        .collect();
    // The newest frame wins for the state: A is up. Its counts say that A went down and up again
    // since the frame of 200, as did the touch of A.
    assert_eq!(inputs, [(200, 0, 0, 0), (400, 0, 2, 2)]);
}

#[test]
fn a_hand_that_the_app_holds_back_counts_no_edges() {
    let feed = Feed::default();
    let mut reader = FrameReader::default();
    let mut taken = Box::new(TrackedFrame::new());
    let mut push = |xr: &XrFrame, at: Nanos, held: bool| {
        let mut read = reader.read(xr, at);
        read.frame.as_mut().unwrap().held = [false, held];
        feed.push(read, None);
    };
    // A press and a release of A on a panel of the app, then the ray leaves the panel
    push(&with_a(false), 100, true);
    push(&with_a(true), 200, true);
    push(&with_a(false), 300, true);
    push(&with_a(false), 400, false);
    let input = feed.wait(Duration::ZERO, &mut taken).frame.unwrap().frame.input.hands[1];
    assert_eq!(input.edges, Edges::default(), "the panel's press is not the game's");
    // A press after the hold counts
    push(&with_a(true), 500, false);
    let input = feed.wait(Duration::ZERO, &mut taken).frame.unwrap().frame.input.hands[1];
    assert_eq!((input.edges.buttons[0], input.edges.touches[0]), (1, 1));
    // A press that begins on a panel and ends after the ray left it counts only its release. The
    // count is odd while A is up as before, which the host takes for no press of the game.
    push(&with_a(false), 600, false);
    push(&with_a(true), 700, true);
    push(&with_a(false), 800, false);
    let input = feed.wait(Duration::ZERO, &mut taken).frame.unwrap().frame.input.hands[1];
    assert_eq!(input.edges.buttons[0], 3);
}

#[test]
fn a_face_of_android_xr_reaches_the_host_as_the_70_weights_of_meta() {
    use cranpose_xr::{FaceBlendShapeType, FaceConfidenceRegion, FaceExpression, FaceState, FaceTrackingProvider};
    let (link, inbox) = loopback();
    let mut xr = frame();
    xr.face = FaceState { tracking_state: cranpose_xr::TrackingState::Tracking, is_valid: true, ..FaceState::default() };
    xr.face.blend_shapes[FaceBlendShapeType::JawDrop.index()] = 0.5;
    xr.face.blend_shapes[FaceBlendShapeType::TongueOut.index()] = 1.0;
    // Android XR has tongue shapes that Meta lacks: they reach no slot
    xr.face.blend_shapes[FaceBlendShapeType::TongueLeft.index()] = 1.0;
    xr.face.confidence_regions[FaceConfidenceRegion::Lower.index()] = 0.25;
    xr.face.confidence_regions[FaceConfidenceRegion::LeftUpper.index()] = 0.5;
    xr.face.confidence_regions[FaceConfidenceRegion::RightUpper.index()] = 1.0;
    let mut reader = TrackedReader::default();
    let tracked = reader.read_face_of(&xr, 10, 20, Features::FACE, Some(FaceTrackingProvider::Android)).clone();
    assert!(send_tracked(&link, &tracked, Features::FACE, &mut Outgoing::default()));
    let heard = heard_for_a_moment(&inbox);
    let sent = datagrams(&heard);
    let face = sent.iter().find_map(|d| if let ClientDatagram::Face(f) = d { Some(f) } else { None }).expect("a face datagram");
    assert_eq!((face.sample_time, face.display_time), (10, 20));
    assert_eq!(face.flags, cranvr_proto::tracking::face::VALID | cranvr_proto::tracking::face::EYES_FOLLOWING_VALID);
    let weights = face.weights().unwrap();
    // A weight crosses the wire as a byte: within half a step of 1/255
    assert!((weights[FaceExpression::JawDrop.index()] - 0.5).abs() < 0.003);
    assert_eq!(weights[FaceExpression::TongueOut.index()], 1.0);
    assert_eq!(weights.iter().filter(|w| **w > 0.0).count(), 2, "nothing else is set");
    let confidences = face.confidences();
    assert!((confidences[0] - 0.25).abs() < 0.003 && (confidences[1] - 0.75).abs() < 0.003, "{confidences:?}");
}

#[test]
fn a_frame_with_no_wish_reads_nothing_from_the_tracking() {
    // The reader returns before it copies a joint: the frame goes to the feed with no tracked data
    let feed = Feed::default();
    let mut reader = FrameReader::default();
    let mut xr = frame();
    tracked_right_hand(&mut xr, 0.25);
    let read = reader.read(&xr, 100);
    assert!(reader.read_tracked(&xr, &read, &feed).is_none());
    // A frame without a tracked head has no sample to pair the data with
    feed.set_wish(Features::HANDS);
    let mut headless = frame();
    headless.device_pose = None;
    headless.left_eye = None;
    let read = reader.read(&headless, 200);
    assert!(reader.read_tracked(&headless, &read, &feed).is_none());
    // With a wish and a head, the hand comes with the frame's sample time
    let read = reader.read(&xr, 300);
    let tracked = reader.read_tracked(&xr, &read, &feed).unwrap();
    assert_eq!(tracked.sample_time, 300);
    assert!(tracked.hands[1].tracked && !tracked.hands[0].tracked);
}

#[test]
fn the_grid_starts_at_the_headsets_display_time() {
    let feed = Feed::default();
    feed.push(FrameReader::default().read(&frame(), 1_000_000_000), None);
    let origin = 1_017_000_000;
    assert_eq!(feed.display_time_after(origin - 5, 8_000_000), origin);
    assert_eq!(feed.display_time_after(origin + 1, 8_000_000), origin + 8_000_000);
}
