use cranvr_proto::ltr::{LtrTracker, Recovery};

#[test]
fn cumulative_confirmation_acknowledges_earlier_ltr_tokens_and_recovers_with_ltr_refresh() {
    let mut tracker = LtrTracker::new();
    // Before any confirmation, recovery must escalate to IDR.
    assert_eq!(tracker.request_recovery_ns(1_000), Recovery::Idr);

    tracker.note_sent_ns(10, 1001, 2_000);
    tracker.note_sent_ns(20, 1002, 3_000);
    // Cumulative ACK through frame 15 confirms frame 10 even if frame 10's own ACK dropped.
    tracker.on_frames_confirmed_through(15);
    assert_eq!(tracker.take_acknowledged(), vec![1001]);

    // First loss recovers via lightweight LTR refresh.
    assert_eq!(tracker.request_recovery_ns(4_000), Recovery::LtrRefresh);
    // A second loss inside the 500 ms window before post-refresh confirmation escalates to IDR.
    assert_eq!(tracker.request_recovery_ns(100_000_000), Recovery::Idr);
    assert_eq!(tracker.take_counts(), (1, 2));
}
