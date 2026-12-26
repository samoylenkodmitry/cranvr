use cranvr_vt::adaptive_qp::AdaptiveQp;
use std::time::{Duration, Instant};

#[test]
fn adaptive_qp_drops_cap_under_sustained_video_and_restores_when_calm() {
    let t0 = Instant::now();
    // 8 Mbps = 1_000_000 bytes/sec budget.
    let mut qp = AdaptiveQp::new(8_000_000);
    assert!(qp.is_capped());

    // Keyframes never trip the cap on their own.
    qp.record_frame(4_000_000, true, t0);
    assert!(!qp.evaluate(t0));
    assert!(qp.is_capped());

    // Non-IDR traffic exceeding 2.5x budget drops the cap immediately.
    qp.record_frame(2_600_000, false, t0 + Duration::from_millis(100));
    assert!(qp.evaluate(t0 + Duration::from_millis(100)));
    assert!(!qp.is_capped());

    // Cooldown prevents immediate thrashing within 1s even when traffic stops.
    assert!(!qp.evaluate(t0 + Duration::from_millis(500)));
    assert!(!qp.is_capped());

    // Once the 1s window drains and cooldown passes, the cap turns back on.
    assert!(qp.evaluate(t0 + Duration::from_millis(1200)));
    assert!(qp.is_capped());
}
