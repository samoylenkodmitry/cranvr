use super::*;

const PERIOD_120: Duration = Duration::from_nanos(8_351_000); // ~119.75 Hz real Quest 3 period
const PERIOD_60: Duration = Duration::from_nanos(16_702_000);

#[test]
fn steady_jittered_and_slow_games_pass_without_drops() {
    let start = Instant::now();
    let mut pacer = GamePacer::new_at(PERIOD_120, start);

    // Steady 119.75 Hz frames with ±1.5 ms render-time jitter all pass with zero drops
    let offsets_ms: [f64; 8] = [0.0, -1.5, 1.5, -1.2, 1.4, -1.5, 1.5, 0.0];
    for (i, &jitter) in offsets_ms.iter().cycle().take(120).enumerate() {
        let secs = (i as f64 * PERIOD_120.as_secs_f64() + jitter * 1e-3).max(0.0);
        let t = start + Duration::from_secs_f64(secs);
        assert!(pacer.ready_at(t), "steady jittered frame {i} dropped unexpectedly");
        pacer.spend_at(t);
    }

    // Slow GPU-bound 60 fps game on a 120 Hz headset passes every frame, even with brief 5 ms bursts
    let base = start + Duration::from_secs(2);
    pacer.reset_at(base);
    let mut now = base;
    for i in 0..60 {
        let gap = if i % 5 == 1 {
            Duration::from_millis(5)
        } else {
            Duration::from_millis(16)
        };
        now += gap;
        assert!(pacer.ready_at(now), "slow game frame {i} dropped unexpectedly");
        pacer.spend_at(now);
    }

    // Jittery 115 fps game with slow-then-fast and 6.25 ms / 11.5 ms render pairs passes
    // without false drops (total rate is below 119.75 Hz).
    let jitter_base = now + Duration::from_secs(1);
    pacer.reset_at(jitter_base);
    let mut t = jitter_base;
    let pairs_us: [u64; 8] = [8_500, 13_500, 4_600, 8_600, 6_250, 11_500, 8_800, 8_400];
    for (i, &gap_us) in pairs_us.iter().cycle().take(120).enumerate() {
        t += Duration::from_micros(gap_us);
        assert!(pacer.ready_at(t), "115 fps jittered frame {i} dropped unexpectedly");
        pacer.spend_at(t);
    }
}

#[test]
fn double_wake_bursts_are_dropped_immediately_without_holding_later_frames() {
    let start = Instant::now();
    let mut pacer = GamePacer::new_at(PERIOD_120, start);

    // Simulate BasaltVR 0028 double-wakes: normal 8.33 ms frames interspersed with 4.17 ms
    // double-wakes (~135 fps offered). Excess frames are dropped immediately and sustained output
    // stays capped to the headset's real 119.75 Hz cadence.
    let mut admitted = 0u32;
    let mut dropped = 0u32;
    let mut now = start;
    let end = start + Duration::from_secs(2);
    let mut frame_id = 0u32;

    while now < end {
        frame_id += 1;
        if pacer.ready_at(now) {
            pacer.spend_at(now);
            admitted += 1;
        } else {
            dropped += 1;
        }
        let gap = if frame_id.is_multiple_of(4) {
            Duration::from_micros(4_170)
        } else {
            Duration::from_micros(8_333)
        };
        now += gap;
    }

    // 2 seconds at 119.75 Hz = 239.5 slots; admitted frames stay strictly within display cadence
    assert!((230..=241).contains(&admitted), "admitted {admitted} frames in 2 s");
    assert!(dropped > 20, "expected excess burst frames to be dropped, got {dropped}");
}

#[test]
fn cadence_switch_adapts_immediately_between_full_and_half_rate() {
    let start = Instant::now();
    let mut pacer = GamePacer::new_at(PERIOD_120, start);

    // First frame admitted at t = 0
    assert!(pacer.ready_at(start));
    pacer.spend_at(start);

    // Headset drops to 60 Hz half cadence: a frame 8.35 ms later (0.50 of 60 Hz period) is dropped
    pacer.set_period_at(PERIOD_60, start);
    assert!(!pacer.ready_at(start + PERIOD_120), "120 Hz frame must be dropped at 60 Hz cadence");
    assert!(pacer.ready_at(start + PERIOD_60));
    pacer.spend_at(start + PERIOD_60);

    // Switching back to 120 Hz restores full cadence immediately
    let resumed = start + PERIOD_60;
    pacer.set_period_at(PERIOD_120, resumed);
    assert!(pacer.ready_at(resumed + PERIOD_120));
}

#[test]
fn slow_frame_recovery_passes_while_post_stall_double_wake_and_smooth_oversend_drop() {
    let start = Instant::now();
    let mut pacer = GamePacer::new_at(PERIOD_120, start);
    assert!(pacer.ready_at(start));
    pacer.spend_at(start);

    // One 15 ms frame followed by 5.5 to 7.0 ms recovery frames (average below 120 Hz over the
    // cycle) must pass without spurious drops.
    let mut t = start;
    for (i, &gap_us) in [15_000u64, 5_500, 6_000, 6_500, 7_000, 10_500].iter().cycle().take(120).enumerate() {
        t += Duration::from_micros(gap_us);
        assert!(pacer.ready_at(t), "recovery frame {i} (gap {gap_us} us) dropped unexpectedly");
        pacer.spend_at(t);
    }

    // Even after a 50 ms stall fills the bucket to CAP, sub-2 ms double-wakes still drop.
    t += Duration::from_millis(50);
    assert!(pacer.ready_at(t));
    pacer.spend_at(t);
    assert!(!pacer.ready_at(t + Duration::from_micros(600)));
    assert!(!pacer.ready_at(t + Duration::from_micros(1_800)));

    // Sustained smooth 135 fps oversend (7.41 ms gap, above MIN_GAP) stays capped to display rate.
    t += Duration::from_secs(1);
    pacer.reset_at(t);
    let end = t + Duration::from_secs(2);
    let mut admitted = 0u32;
    let mut dropped = 0u32;
    while t < end {
        if pacer.ready_at(t) {
            pacer.spend_at(t);
            admitted += 1;
        } else {
            dropped += 1;
        }
        t += Duration::from_micros(7_407);
    }
    assert!((235..=242).contains(&admitted), "admitted {admitted} frames in 2 s");
    assert!(dropped >= 25, "expected smooth oversend drops, got {dropped}");
}
