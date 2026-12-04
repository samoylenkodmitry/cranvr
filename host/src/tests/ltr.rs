use super::*;

#[test]
fn ltr_mode_enables_for_foveated_udp_and_explicit_strict_rate_only() {
    // Quest 3 default foveated (992x928 per eye -> 1984x928 = 1.84 MP) over UDP enables LTR
    assert_eq!(eye_stream_ltr_mode(false, true, 992, 928), (true, true));
    // High foveated (1216x1152 per eye -> 2432x1152 = 2.80 MP) over UDP enables LTR
    assert_eq!(eye_stream_ltr_mode(false, true, 1216, 1152), (true, true));
    // Unfoveated Quest 3 (1680x1760 per eye -> 5.91 MP) over UDP stays on 2-frame overlap unless --strict-rate
    assert_eq!(eye_stream_ltr_mode(false, true, 1680, 1760), (false, false));
    // TCP cable never loses packets: keeps strict_rate off unless requested
    assert_eq!(eye_stream_ltr_mode(false, false, 992, 928), (false, false));
    // Explicit --strict-rate always enables LTR
    assert_eq!(eye_stream_ltr_mode(true, false, 1680, 1760), (true, true));
}

#[test]
fn tracker_uses_ltr_refresh_after_confirmation_and_falls_back_to_idr_on_repeat_loss() {
    let mut tracker = LtrTracker::default();
    let t0 = Instant::now();

    // Before any LTR frame is confirmed, recovery must request a full IDR
    assert_eq!(tracker.request_recovery(t0), Recovery::Idr);

    // Send frames 0..3 and confirm frame 1 via FrameTiming
    tracker.note_sent(0, 100, t0);
    tracker.note_sent(1, 101, t0 + Duration::from_millis(8));
    tracker.note_sent(2, 102, t0 + Duration::from_millis(16));
    tracker.on_frame_confirmed(1);
    assert_eq!(tracker.take_acknowledged(), vec![101]);
    assert!(tracker.take_acknowledged().is_empty());

    // First packet loss uses LTR refresh instead of IDR
    let loss_at = t0 + Duration::from_millis(40);
    assert_eq!(tracker.request_recovery(loss_at), Recovery::LtrRefresh);

    // A second recovery request within 500 ms before a post-refresh frame is confirmed falls back to IDR
    assert_eq!(tracker.request_recovery(loss_at + Duration::from_millis(120)), Recovery::Idr);

    // After a fresh post-IDR confirmation, LTR refresh works again and clears guard once post-refresh confirms
    let t2 = loss_at + Duration::from_millis(200);
    tracker.note_sent(10, 200, t2);
    tracker.on_frame_confirmed(10);
    assert_eq!(tracker.request_recovery(t2 + Duration::from_millis(20)), Recovery::LtrRefresh);
    tracker.note_sent(11, 201, t2 + Duration::from_millis(25));
    tracker.on_frame_confirmed(11);
    // Because post-refresh frame 11 was confirmed, a new loss 100 ms later uses LTR again!
    assert_eq!(tracker.request_recovery(t2 + Duration::from_millis(125)), Recovery::LtrRefresh);

    assert_eq!(tracker.take_counts(), (3, 2));
}
