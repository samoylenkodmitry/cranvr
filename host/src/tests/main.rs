use super::*;

#[test]
fn a_stream_that_gets_no_pose_waits_and_other_stops_do_not() {
    assert!(waits_for_pose(875, 0, 0, 0), "a headset on a desk in a dark room");
    assert!(!waits_for_pose(0, 0, 0, 0), "a loop that counted nothing is stuck");
    assert!(!waits_for_pose(875, 3, 0, 0), "no free buffer");
    assert!(!waits_for_pose(875, 0, 2, 0), "a busy encoder");
    assert!(!waits_for_pose(875, 0, 0, 1), "unknown images");
}

/// A headset whose send waits while its gate is shut, as a TCP write behind a slow link does. It
/// keeps the sample and the key flag of each frame that it sent.
#[derive(Default)]
struct SlowHeadset {
    shut: Mutex<bool>,
    changed: std::sync::Condvar,
    /// The sample of the frame whose send waits at the gate
    waiting: Mutex<Option<u64>>,
    sent: Mutex<Vec<(u64, bool)>>,
}

impl SlowHeadset {
    fn set_shut(&self, shut: bool) {
        *self.shut.lock().unwrap() = shut;
        self.changed.notify_all();
    }

    /// Waits until `done` holds for the frames sent so far
    fn wait_until(&self, done: impl Fn(&[(u64, bool)], Option<u64>) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(&self.sent.lock().unwrap(), *self.waiting.lock().unwrap()) {
            assert!(Instant::now() < deadline, "the send thread did not get there in 5 s");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Headset for SlowHeadset {
    fn until_next_vsync(&self) -> Option<Duration> {
        None
    }
    fn motion(&self, _device: Device, _sample_ns: u64) -> Option<pose::DeviceMotion> {
        None
    }
    fn set_decoder_config(&self, _config: Vec<u8>) {}
    fn send_frame(&self, frame: OutFrame) {
        let mut shut = self.shut.lock().unwrap();
        *self.waiting.lock().unwrap() = Some(frame.sample_ns);
        while *shut {
            shut = self.changed.wait(shut).unwrap();
        }
        *self.waiting.lock().unwrap() = None;
        self.sent.lock().unwrap().push((frame.sample_ns, frame.idr));
    }
    fn frame_submitted(&self, _sample_ns: u64) {}
    fn take_link_window(&self) -> Option<headset::LinkWindow> {
        None
    }
    fn link_is_cable(&self) -> Option<bool> {
        None
    }
    fn send_haptics(&self, _haptic: runtime_link::Haptic) {}
    fn take_stats(&self) -> Option<serde_json::Value> {
        None
    }
}

/// The encoder's side: frames numbered one by one, a key frame first and when the queue asked for one
struct FakeEncoder {
    next: u64,
    force_idr: AtomicBool,
}

impl FakeEncoder {
    fn encode(&mut self, queue: &SendQueue<EncodedSlice>) {
        let is_idr = self.force_idr.swap(false, Ordering::Relaxed);
        let frame = EncodedFrame {
            timestamp_ns: self.next,
            is_idr,
            is_ltr_refresh: false,
            ltr_token: None,
            config_nals: None,
            data: vec![0; 1000],
            encode_time: Duration::ZERO,
        };
        self.next += 1;
        queue_frame(queue, &self.force_idr, frame);
    }
}

#[test]
fn a_blocked_send_costs_frames_and_the_stream_goes_on_from_a_key_frame() {
    let (queue, headset, notes) = (Arc::new(SendQueue::new(SEND_QUEUE_DEPTH)), Arc::new(SlowHeadset::default()), Arc::new(Mutex::new(VecDeque::new())));
    let sender = {
        let (queue, headset, notes) = (Arc::clone(&queue), Arc::clone(&headset), Arc::clone(&notes));
        thread::spawn(move || send_frames(&queue, &*headset, &notes))
    };
    let mut encoder = FakeEncoder { next: 1, force_idr: AtomicBool::new(true) };
    // A steady link sends every frame
    for n in 1..=20 {
        encoder.encode(&queue);
        headset.wait_until(|sent, _| sent.len() == n);
    }
    assert_eq!(queue.take_counts().dropped, 0);
    // The send blocks on frame 21, and a second of frames comes behind it
    headset.set_shut(true);
    encoder.encode(&queue);
    headset.wait_until(|_, waiting| waiting == Some(21));
    for _ in 0..120 {
        encoder.encode(&queue);
    }
    let counts = queue.take_counts();
    assert!(counts.most <= SEND_QUEUE_DEPTH, "{} frames waited", counts.most);
    assert!(counts.dropped as usize >= 120 - SEND_QUEUE_DEPTH, "{} frames dropped", counts.dropped);
    // The send runs again: the frames that waited go out, then each new frame
    headset.set_shut(false);
    headset.wait_until(|_, waiting| waiting.is_none() && queue.waiting() == 0);
    for _ in 0..20 {
        encoder.encode(&queue);
        let newest = encoder.next - 1;
        headset.wait_until(|sent, _| sent.last().is_some_and(|(sample, _)| *sample == newest));
    }
    queue.close();
    sender.join().unwrap();
    // The headset could decode each frame: a frame that is not a key frame came right after the frame before it
    let sent = headset.sent.lock().unwrap();
    for pair in sent.windows(2) {
        let ((before, _), (after, key)) = (pair[0], pair[1]);
        assert!(key || after == before + 1, "frame {after} came after {before}: its reference is gone");
    }
    // Behind the block: a key frame and at most the depth of frames from the time of the block
    let after_block: Vec<_> = sent.iter().filter(|(sample, _)| *sample > 21).collect();
    assert!(after_block[0].1, "the first frame after the block is {:?}", after_block[0]);
    let from_the_block = after_block.iter().filter(|(sample, _)| *sample <= 141).count();
    assert!(from_the_block <= SEND_QUEUE_DEPTH, "{from_the_block} frames from the time of the block went out late");
    assert_eq!(sent.iter().filter(|(sample, _)| *sample > 141).count(), 20, "every frame after the block went out");
}

#[test]
fn a_stalled_game_gives_the_desktop_back() {
    let base = Instant::now();
    let now = base + Duration::from_secs(120);
    let ago = |s: u64| now - Duration::from_secs(s);
    let game = |since: u64, last: Option<u64>| Game { connected: true, since: Some(ago(since)), last_frame: last.map(ago), ..Default::default() };
    // loading, running, a frame now
    assert!(game(10, None).hides_desktop_at(false, now));
    assert!(game(60, Some(1)).hides_desktop_at(false, now));
    assert!(game(60, Some(30)).hides_desktop_at(true, now));
    // stalled after frames, or no frame long after it connected
    assert!(!game(60, Some(5)).hides_desktop_at(false, now));
    assert!(!game(120, None).hides_desktop_at(false, now));
    assert!(!Game::default().hides_desktop_at(false, now));
}

#[test]
fn a_game_that_stalls_holds_the_headsets_picture_until_it_gives_the_desktop_back() {
    let base = Instant::now();
    let now = base + Duration::from_secs(10);
    let ago = |ms: u64| now - Duration::from_millis(ms);
    let game = |connected: bool, last: Option<u64>| Game { connected, last_frame: last.map(ago), ..Default::default() };
    // A frame came lately: the game runs
    assert!(game(true, Some(100)).active_at(now) && game(true, Some(100)).holds_picture_at(now));
    // No frame for a second, as while a level loads: the stats do not count it as running,
    // and the headset keeps the last picture, with no scene of the host's own
    assert!(!game(true, Some(1000)).active_at(now));
    assert!(game(true, Some(1000)).holds_picture_at(now));
    // The picture and the hidden desktop end at the same time
    assert!(!game(true, Some(3500)).holds_picture_at(now));
    assert_eq!(game(true, Some(1000)).hides_desktop_at(false, now), game(true, Some(1000)).holds_picture_at(now));
    assert_eq!(game(true, Some(3500)).hides_desktop_at(false, now), game(true, Some(3500)).holds_picture_at(now));
    // A game that has not sent a frame, or is gone, holds nothing
    assert!(!game(true, None).holds_picture_at(now));
    assert!(!game(false, Some(100)).holds_picture_at(now));
}

#[test]
fn interleaved_two_slice_notes_keep_both_frames_intact() {
    let notes = Mutex::new(VecDeque::new());
    let rects = vec![[0, 0, 992, 928], [992, 0, 992, 928]];
    FrameNote::push(
        &notes,
        FrameNote {
            sample: 100,
            eye_poses: Default::default(),
            rects: rects.clone(),
            plan: None,
            wire_frame: Some(10),
            remaining: 2,
        },
    );
    FrameNote::push(
        &notes,
        FrameNote {
            sample: 101,
            eye_poses: Default::default(),
            rects: rects.clone(),
            plan: None,
            wire_frame: Some(11),
            remaining: 2,
        },
    );

    // Frame 100 slice 0, then frame 101 slice 0 beats frame 100 slice 1, then both slice 1s finish.
    let f100_s0 = FrameNote::take(&notes, 100);
    let f101_s0 = FrameNote::take(&notes, 101);
    let f100_s1 = FrameNote::take(&notes, 100);
    let f101_s1 = FrameNote::take(&notes, 101);

    assert_eq!(f100_s0.wire_frame, Some(10));
    assert_eq!(f100_s1.wire_frame, Some(10));
    assert_eq!(f101_s0.wire_frame, Some(11));
    assert_eq!(f101_s1.wire_frame, Some(11));
    assert_eq!(f100_s1.rects, rects);
    assert_eq!(f101_s1.rects, rects);
    assert!(notes.lock().unwrap().is_empty());
}
