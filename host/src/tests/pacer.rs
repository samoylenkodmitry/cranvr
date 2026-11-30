use super::Pacer;
use std::time::{Duration, Instant};

// Poses faster than the refresh rate must not raise the frame rate past the refresh rate.
#[test]
fn poses_faster_than_the_refresh_rate_keep_the_frame_rate() {
    let fps = 100.0;
    let start = Instant::now();
    for poses_per_refresh in [3u32, 10] {
        let mut pacer = Pacer::new_at(fps, start);
        let mut frames = 0;
        let steps = 50 * poses_per_refresh;
        for step in 0..=steps {
            let now = start + Duration::from_secs_f64(f64::from(step) / (f64::from(fps) * f64::from(poses_per_refresh)));
            if pacer.ready_at(now) {
                pacer.spend_at(now);
                frames += 1;
            }
        }
        // 50 refreshes in half a second, and the first frame from the starting budget
        assert_eq!(frames, 51, "{frames} frames at {poses_per_refresh}x poses");
    }
}

// One pose per refresh arriving a few milliseconds early or late keeps every frame with a lower ready share.
#[test]
fn a_jittery_pose_per_refresh_keeps_every_frame_with_a_lower_ready_share() {
    let fps = 100.0;
    let start = Instant::now();
    let mut pacer = Pacer::new_at(fps, start).with_ready(0.5);
    let mut frames = 0;
    let jitter_ms = [0i64, -3, 2, -4, 3, -2, 4, -1, 1, 0];
    for refresh in 0..50u64 {
        let nominal_ms = refresh * 10;
        let at_ms = (nominal_ms as i64 + jitter_ms[refresh as usize % jitter_ms.len()]).max(0) as u64;
        let now = start + Duration::from_millis(at_ms);
        if pacer.ready_at(now) {
            pacer.spend_at(now);
            frames += 1;
        }
    }
    assert_eq!(frames, 50, "{frames} frames");
}

#[test]
fn changing_the_refresh_rate_paces_at_the_new_rate() {
    let start = Instant::now();
    let mut pacer = Pacer::new_at(120.0, start);
    assert!(pacer.ready_at(start));
    pacer.spend_at(start);
    // One 120 Hz period refills a full frame before the switch to 60 Hz
    let switch = start + Duration::from_secs_f64(1.0 / 120.0);
    pacer.set_fps_at(60.0, switch);
    assert!(pacer.ready_at(switch));
    pacer.spend_at(switch);
    let mut frames = 0;
    for ms in 1..=500u64 {
        let now = switch + Duration::from_millis(ms);
        if pacer.ready_at(now) {
            pacer.spend_at(now);
            frames += 1;
        }
    }
    // 60 Hz over half a second is 30 frames
    assert_eq!(frames, 30, "{frames} frames");
}
