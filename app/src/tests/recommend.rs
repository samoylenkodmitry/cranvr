use super::*;

fn score(id: &str, codec: &str, fov: &str, eye_w: u32, ten_bit: bool, max_fps: f64, encode_ms: f64) -> ProfileScore {
    ProfileScore {
        id: id.into(),
        codec: codec.into(),
        foveation: fov.into(),
        eye_width: eye_w,
        eye_height: 1760,
        encoded_width: eye_w,
        encoded_height: 928,
        ten_bit,
        slices: if codec == "eac" { 1 } else { 2 },
        render_ms: 1.5,
        gpu_ms: 1.2,
        encode_ms,
        encode_p95_ms: encode_ms + 0.25,
        max_fps,
        avg_kb: if codec == "eac" { 820.0 } else { 180.0 },
    }
}

fn fast_mac_report() -> BenchmarkReport {
    BenchmarkReport {
        gpu: "Apple M5".into(),
        profiles: vec![
            score("eac_high", "eac", "high", 1680, true, 348.0, 0.2),
            score("eac_medium", "eac", "medium", 1680, true, 430.0, 0.5),
            score("hevc_high_8", "hevc", "high", 1680, false, 530.0, 2.5),
            score("hevc_high_10", "hevc", "high", 1680, true, 501.0, 2.3),
            score("hevc_medium_10", "hevc", "medium", 1680, true, 381.0, 3.3),
            score("hevc_low_8", "hevc", "low", 1680, false, 258.0, 5.0),
            score("hevc_off_8", "hevc", "off", 1680, false, 155.0, 6.6),
            score("hevc_off_10", "hevc", "off", 1680, true, 154.0, 6.8),
        ],
    }
}

fn entry_mac_report() -> BenchmarkReport {
    BenchmarkReport {
        gpu: "Apple M1".into(),
        profiles: vec![
            score("eac_high", "eac", "high", 1680, true, 145.0, 0.8),
            score("eac_medium", "eac", "medium", 1680, true, 118.0, 1.4),
            score("hevc_high_8", "hevc", "high", 1680, false, 160.0, 4.4),
            score("hevc_high_10", "hevc", "high", 1680, true, 120.0, 6.8),
            score("hevc_medium_10", "hevc", "medium", 1680, true, 95.0, 8.2),
            score("hevc_low_8", "hevc", "low", 1680, false, 80.0, 9.5),
            score("hevc_off_8", "hevc", "off", 1680, false, 65.0, 11.0),
            score("hevc_off_10", "hevc", "off", 1680, true, 60.0, 12.2),
        ],
    }
}

#[test]
fn fast_mac_over_usb3_recommends_120hz_auto_eac_high_and_notes_unfoveated_headroom() {
    let link = LinkSnapshot {
        connected: true,
        path: Some(StreamPath::Usb),
        link_kbps: Some(5_000_000),
        supports_eac: true,
        supports_foveation: true,
        refresh_rates: vec![72, 90, 120],
        eye: Some((1680, 1760)),
        rtt_ms: Some(0.6),
        network_ms: Some(2.9),
        decode_ms: Some(0.5),
        loss_pct: Some(0.0),
        ..Default::default()
    };
    let rec = choose(&fast_mac_report(), &link);
    assert_eq!(rec.settings.fps, 120);
    assert_eq!(rec.settings.stream_codec, StreamCodec::Auto);
    assert_eq!(rec.settings.foveation_level, FoveationLevel::High);
    assert_eq!(rec.settings.mbps, 250);
    assert!(rec.settings.ten_bit);
    assert!((rec.settings.game_scale - 0.85).abs() < 0.01);
    assert!(rec.summary.contains("Direct GPU on USB 3"), "{}", rec.summary);
    assert!(rec.measurements.contains("5.0 Gbps"), "{}", rec.measurements);
    assert!(rec.measurements.contains("Full 1680 px without foveation"), "{}", rec.measurements);
}

#[test]
fn clean_wifi_gets_high_hevc_bitrate_and_lossy_wifi_caps_bitrate() {
    let clean = LinkSnapshot {
        connected: true,
        path: Some(StreamPath::WiFi),
        supports_eac: true,
        supports_foveation: true,
        refresh_rates: vec![72, 90, 120],
        rtt_ms: Some(2.1),
        network_ms: Some(1.8),
        loss_pct: Some(0.0),
        ..Default::default()
    };
    let rec_clean = choose(&fast_mac_report(), &clean);
    assert_eq!(rec_clean.settings.fps, 120);
    assert_eq!(rec_clean.settings.stream_codec, StreamCodec::Auto);
    assert_eq!(rec_clean.settings.mbps, 200);
    assert!(rec_clean.settings.ten_bit);

    let lossy = LinkSnapshot {
        rtt_ms: Some(18.0),
        network_ms: Some(9.5),
        loss_pct: Some(1.8),
        ..clean
    };
    let rec_lossy = choose(&fast_mac_report(), &lossy);
    assert_eq!(rec_lossy.settings.mbps, 50);
    assert!(rec_lossy.measurements.contains("loss 1.8%"), "{}", rec_lossy.measurements);
}

#[test]
fn usb2_cable_reports_speed_and_uses_safe_hevc_bitrate() {
    let usb2 = LinkSnapshot {
        connected: true,
        path: Some(StreamPath::Usb),
        link_kbps: Some(480_000),
        supports_eac: true,
        supports_foveation: true,
        refresh_rates: vec![72, 90, 120],
        rtt_ms: Some(0.9),
        network_ms: Some(2.1),
        ..Default::default()
    };
    let rec = choose(&fast_mac_report(), &usb2);
    assert_eq!(rec.settings.mbps, 150);
    assert!(rec.summary.contains("HEVC 150 Mbps"), "{}", rec.summary);
    assert!(rec.measurements.contains("below 2 Gbps"), "{}", rec.measurements);
}

#[test]
fn slower_mac_steps_down_to_90hz_8bit_and_lower_game_scale() {
    let link = LinkSnapshot {
        connected: true,
        path: Some(StreamPath::WiFi),
        supports_foveation: true,
        refresh_rates: vec![72, 90, 120],
        rtt_ms: Some(3.0),
        network_ms: Some(2.4),
        loss_pct: Some(0.0),
        ..Default::default()
    };
    let rec = choose(&entry_mac_report(), &link);
    assert_eq!(rec.settings.fps, 90);
    assert!(!rec.settings.ten_bit);
    assert!((rec.settings.game_scale - 0.6).abs() < 0.01);
}

#[test]
fn disconnected_headset_gives_balanced_defaults_and_asks_to_connect() {
    let rec = choose(&fast_mac_report(), &LinkSnapshot::default());
    assert_eq!(rec.settings.fps, 120);
    assert_eq!(rec.settings.stream_codec, StreamCodec::Auto);
    assert_eq!(rec.settings.foveation_level, FoveationLevel::High);
    assert_eq!(rec.settings.mbps, 150);
    assert!(rec.measurements.contains("No headset was connected"), "{}", rec.measurements);
}

#[test]
fn apply_to_updates_settings_once_and_then_reports_already_active() {
    let rec = choose(&fast_mac_report(), &LinkSnapshot::default());
    let mut settings = Settings::default();
    assert!(!rec.settings.matches(&settings));
    assert!(rec.settings.apply_to(&mut settings));
    assert!(rec.settings.matches(&settings));
    assert!(!rec.settings.apply_to(&mut settings));
}

#[test]
fn parse_benchmark_output_reads_valid_status_line_and_reports_host_error() {
    let report = fast_mac_report();
    let line = format!("log line\n@cranvr {}\n", serde_json::json!({"type": "benchmark", "ok": true, "report": report}));
    assert_eq!(parse_benchmark_output(&line).unwrap(), report);
    let err_line = "@cranvr {\"type\":\"benchmark\",\"ok\":false,\"message\":\"No Metal device\"}\n";
    assert_eq!(parse_benchmark_output(err_line).unwrap_err(), "No Metal device");
}
