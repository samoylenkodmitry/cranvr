use super::*;
use std::{sync::Mutex, time::Duration};

static LOCK: Mutex<()> = Mutex::new(());

#[test]
fn gaps_report_rate_and_spread() {
    let _guard = LOCK.lock().unwrap();
    reset();
    let start = Instant::now();
    // nine gaps of 3 ms and one of 20 ms over one second
    for i in 0..10u64 {
        record_at(start + Duration::from_millis(3 * i));
    }
    record_at(start + Duration::from_millis(47));
    let report = take(1.0);
    assert_eq!(report["hz"], 10.0);
    assert!((report["p50"].as_f64().unwrap() - 3.0).abs() < 0.01);
    assert!((report["max"].as_f64().unwrap() - 20.0).abs() < 0.01);
    // the report empties the list
    assert_eq!(take(1.0), Value::Null);
}

#[test]
fn pause_and_reset_prevent_synthetic_long_gaps() {
    let _guard = LOCK.lock().unwrap();
    reset();
    let start = Instant::now();
    record_at(start);
    record_at(start + Duration::from_millis(8));
    // Focus pause drops only the previous packet timestamp so earlier gaps remain.
    pause();
    record_at(start + Duration::from_secs(60));
    record_at(start + Duration::from_secs(60) + Duration::from_millis(9));
    let report = take(1.0);
    assert_eq!(report["hz"], 2.0);
    assert!((report["max"].as_f64().unwrap() - 9.0).abs() < 0.01);

    // Headset disconnect discards both timestamp and leftover samples.
    record_at(start + Duration::from_secs(61));
    record_at(start + Duration::from_secs(61) + Duration::from_millis(8));
    reset();
    assert_eq!(take(1.0), Value::Null);
}
