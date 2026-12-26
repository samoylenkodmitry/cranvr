use cranvr_proto::sequence_gate::VideoSequenceGate;

#[test]
fn sequence_gate_reorders_minor_jitter_and_blocks_orphaned_pframes() {
    let mut gate = VideoSequenceGate::<u32>::new();
    let mut out = Vec::new();

    // P-frames before the first keyframe are ignored.
    assert!(!gate.on_complete(1, false, 1, &mut out));
    assert!(out.is_empty());

    // Keyframe establishes continuity.
    assert!(!gate.on_complete(2, true, 2, &mut out));
    assert_eq!(out, vec![2]);
    out.clear();

    // Frame 4 arriving ahead of frame 3 is buffered and emitted in order once 3 arrives.
    assert!(!gate.on_complete(4, false, 4, &mut out));
    assert!(out.is_empty());
    assert!(!gate.on_complete(3, false, 3, &mut out));
    assert_eq!(out, vec![3, 4]);
    out.clear();

    // Duplicate/stale frame is dropped silently.
    assert!(!gate.on_complete(3, false, 3, &mut out));
    assert!(out.is_empty());

    // Lost incomplete frame suppresses subsequent orphaned P-frames until recovery.
    gate.on_lost_incomplete();
    assert!(gate.is_awaiting_recovery());
    assert!(!gate.on_complete(6, false, 6, &mut out));
    assert!(!gate.on_complete(7, false, 7, &mut out));
    assert!(out.is_empty());

    // Recovery IDR or LTR-refresh clears suppression and resumes normal continuity.
    assert!(!gate.on_complete(8, true, 8, &mut out));
    assert!(!gate.is_awaiting_recovery());
    assert!(!gate.on_complete(9, false, 9, &mut out));
    assert_eq!(out, vec![8, 9]);
}

#[test]
fn sequence_gate_handles_large_gap_and_u32_wraparound() {
    let mut gate = VideoSequenceGate::<u32>::new();
    let mut out = Vec::new();

    // Sequence wraparound across u32::MAX -> 0 works seamlessly.
    assert!(!gate.on_complete(u32::MAX, true, u32::MAX, &mut out));
    assert!(!gate.on_complete(1, false, 1, &mut out));
    assert!(!gate.on_complete(0, false, 0, &mut out));
    assert_eq!(out, vec![u32::MAX, 0, 1]);
    out.clear();

    // Gap beyond reorder window (>2 frames) triggers recovery request and suppresses P-frames.
    assert!(gate.on_complete(5, false, 5, &mut out));
    assert!(gate.is_awaiting_recovery());
    assert!(out.is_empty());
}
