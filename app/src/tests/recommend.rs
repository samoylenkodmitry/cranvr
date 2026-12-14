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
            score("eac_high", "eac", "high", 1680, true, 363.0, 0.2),
            score("eac_medium", "eac", "medium", 1680, true, 455.0, 0.4),
            score("hevc_high_8", "hevc", "high", 1680, false, 513.0, 2.7),
            score("hevc_high_10", "hevc", "high", 1680, true, 503.0, 2.5),
            score("hevc_medium_10", "hevc", "medium", 1680, true, 390.0, 3.0),
            score("hevc_panel_medium_10", "hevc", "medium", 2064, true, 277.0, 4.3),
            score("hevc_low_8", "hevc", "low", 1680, false, 263.0, 4.8),
            score("hevc_off_8", "hevc", "off", 1680, false, 155.0, 10.5),
            score("hevc_off_10", "hevc", "off", 1680, true, 155.0, 10.4),
        ],
    }
}

fn contended_fast_mac_report() -> BenchmarkReport {
    // Simulates running the benchmark from inside VR while a 120 Hz stream + desktop capture run.
    BenchmarkReport {
        gpu: "Apple M5".into(),
        profiles: vec![
            score("eac_high", "eac", "high", 1680, true, 200.0, 0.3),
            score("eac_medium", "eac", "medium", 1680, true, 240.0, 0.5),
            score("hevc_high_8", "hevc", "high", 1680, false, 280.0, 2.9),
            score("hevc_high_10", "hevc", "high", 1680, true, 270.0, 2.7),
            score("hevc_medium_10", "hevc", "medium", 1680, true, 220.0, 3.4),
            score("hevc_panel_medium_10", "hevc", "medium", 2064, true, 165.0, 4.5),
            score("hevc_low_8", "hevc", "low", 1680, false, 160.0, 5.1),
            score("hevc_off_8", "hevc", "off", 1680, false, 110.0, 10.8),
            score("hevc_off_10", "hevc", "off", 1680, true, 110.0, 10.7),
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
            score("hevc_panel_medium_10", "hevc", "medium", 2064, true, 65.0, 10.5),
            score("hevc_low_8", "hevc", "low", 1680, false, 80.0, 9.5),
            score("hevc_off_8", "hevc", "off", 1680, false, 65.0, 11.0),
            score("hevc_off_10", "hevc", "off", 1680, true, 60.0, 12.2),
        ],
    }
}

fn usb3_link() -> LinkSnapshot {
    LinkSnapshot {
        connected: true,
        path: Some(StreamPath::Usb),
        link_kbps: Some(5_000_000),
        supports_eac: true,
        supports_foveation: true,
        refresh_rates: vec![72, 80, 90, 120],
        eye: Some((1680, 1760)),
        stream_fps: Some(120.0),
        rtt_ms: Some(0.6),
        network_ms: Some(2.9),
        decode_ms: Some(0.5),
        loss_pct: Some(0.0),
        ..Default::default()
    }
}

#[test]
fn fast_mac_over_usb3_offers_extra_reaction_and_extra_clarity_presets() {
    let rec = choose(&fast_mac_report(), &usb3_link());
    assert_eq!(rec.reaction.settings.fps, 120);
    assert_eq!(rec.reaction.settings.stream_codec, StreamCodec::Auto);
    assert_eq!(rec.reaction.settings.foveation_level, FoveationLevel::High);
    assert!((rec.reaction.settings.game_scale - 1.0).abs() < 0.01);
    assert_eq!(rec.reaction.settings.game_msaa_limit, 2);
    assert!(rec.reaction.summary.contains("Direct GPU") && rec.reaction.summary.contains("100%"), "{}", rec.reaction.summary);

    assert_eq!(rec.clarity.settings.fps, 120);
    assert_eq!(rec.clarity.settings.stream_codec, StreamCodec::Hevc);
    assert_eq!(rec.clarity.settings.foveation_level, FoveationLevel::Medium);
    assert_eq!(rec.clarity.settings.mbps, 300);
    assert!(rec.clarity.settings.ten_bit);
    assert!((rec.clarity.settings.game_scale - 1.25).abs() < 0.01);
    assert_eq!(rec.clarity.settings.game_msaa_limit, 2);
    assert!(rec.clarity.summary.contains("HEVC 300 Mbps 10-bit") && rec.clarity.summary.contains("125% panel"), "{}", rec.clarity.summary);
    assert!(rec.measurements.contains("5.0 Gbps"), "{}", rec.measurements);
    assert!(rec.measurements.contains("Full 1680 px with foveation off"), "{}", rec.measurements);
}

#[test]
fn benchmark_run_from_vr_while_streaming_still_recognizes_fast_mac() {
    let rec = choose(&contended_fast_mac_report(), &usb3_link());
    assert_eq!(rec.reaction.settings.fps, 120);
    assert!((rec.reaction.settings.game_scale - 1.0).abs() < 0.01);
    assert_eq!(rec.clarity.settings.fps, 120);
    assert_eq!(rec.clarity.settings.stream_codec, StreamCodec::Hevc);
    assert_eq!(rec.clarity.settings.foveation_level, FoveationLevel::Medium);
    assert!((rec.clarity.settings.game_scale - 1.25).abs() < 0.01);
    assert_eq!(rec.clarity.settings.game_msaa_limit, 2);
}

#[test]
fn clean_wifi_vs_lossy_wifi_adjusts_bitrates_and_clarity_refresh_rate() {
    let clean = LinkSnapshot {
        connected: true,
        path: Some(StreamPath::WiFi),
        supports_eac: true,
        supports_foveation: true,
        refresh_rates: vec![72, 90, 120],
        stream_fps: Some(120.0),
        rtt_ms: Some(2.1),
        network_ms: Some(1.8),
        loss_pct: Some(0.0),
        ..Default::default()
    };
    let rec_clean = choose(&fast_mac_report(), &clean);
    assert_eq!((rec_clean.reaction.settings.fps, rec_clean.reaction.settings.mbps), (120, 150));
    assert_eq!((rec_clean.clarity.settings.fps, rec_clean.clarity.settings.mbps), (120, 250));

    let lossy = LinkSnapshot {
        rtt_ms: Some(18.0),
        network_ms: Some(9.5),
        loss_pct: Some(1.8),
        ..clean
    };
    let rec_lossy = choose(&fast_mac_report(), &lossy);
    assert_eq!((rec_lossy.reaction.settings.fps, rec_lossy.reaction.settings.mbps), (120, 50));
    // Congested Wi-Fi steps clarity down from 120 Hz to 90 Hz so each frame keeps more bits
    assert_eq!((rec_lossy.clarity.settings.fps, rec_lossy.clarity.settings.mbps), (90, 100));
    assert!(rec_lossy.measurements.contains("loss 1.8%"), "{}", rec_lossy.measurements);
}

#[test]
fn usb2_cable_reports_speed_and_uses_safe_hevc_bitrates() {
    let usb2 = LinkSnapshot {
        connected: true,
        path: Some(StreamPath::Usb),
        link_kbps: Some(480_000),
        supports_eac: true,
        supports_foveation: true,
        refresh_rates: vec![72, 90, 120],
        stream_fps: Some(120.0),
        rtt_ms: Some(0.9),
        network_ms: Some(2.1),
        ..Default::default()
    };
    let rec = choose(&fast_mac_report(), &usb2);
    assert_eq!(rec.reaction.settings.mbps, 150);
    assert_eq!(rec.clarity.settings.mbps, 200);
    assert!(rec.measurements.contains("below 2 Gbps"), "{}", rec.measurements);
}

#[test]
fn slower_mac_steps_clarity_to_72hz_higher_scale_and_reaction_to_90hz_lower_scale() {
    let idle_link = LinkSnapshot::default();
    let rec = choose(&entry_mac_report(), &idle_link);
    assert_eq!(rec.reaction.settings.fps, 90);
    assert!(!rec.reaction.settings.ten_bit);
    assert!((rec.reaction.settings.game_scale - 0.7).abs() < 0.01);
    assert_eq!(rec.clarity.settings.fps, 72);
    assert!((rec.clarity.settings.game_scale - 0.85).abs() < 0.01);
    assert_eq!(rec.clarity.settings.game_msaa_limit, 2);
    assert!(rec.measurements.contains("No headset was connected"), "{}", rec.measurements);
}

#[test]
fn apply_to_tracks_host_restart_and_game_scale_changes_independently() {
    let rec = choose(&fast_mac_report(), &usb3_link());
    let mut settings = Settings::default();
    // Applying Extra reaction on EAC changes only game_scale, mbps and 10-bit (no EAC restart)
    let applied_reaction = rec.reaction.settings.apply_to(&mut settings);
    assert!(applied_reaction.changed && !applied_reaction.core_changed && !applied_reaction.stream_eye_changed && applied_reaction.game_scale_changed);
    assert!(applied_reaction.needs_restart(false) && !applied_reaction.needs_restart(true));
    assert!(rec.reaction.settings.matches(&settings));
    assert!(!rec.reaction.settings.apply_to(&mut settings).changed);

    // Switching from Extra reaction (100% EAC High) to Extra clarity (125% HEVC Medium) restarts host
    let applied_clarity = rec.clarity.settings.apply_to(&mut settings);
    assert!(applied_clarity.changed && applied_clarity.core_changed && applied_clarity.stream_eye_changed && applied_clarity.game_scale_changed);
    assert!(applied_clarity.needs_restart(true) && applied_clarity.needs_restart(false));
    assert!(rec.clarity.settings.matches(&settings));
}

#[test]
fn parse_benchmark_output_reads_valid_status_line_and_reports_host_error() {
    let report = fast_mac_report();
    let line = format!("log line\n@cranvr {}\n", serde_json::json!({"type": "benchmark", "ok": true, "report": report}));
    assert_eq!(parse_benchmark_output(&line).unwrap(), report);
    let err_line = "@cranvr {\"type\":\"benchmark\",\"ok\":false,\"message\":\"No Metal device\"}\n";
    assert_eq!(parse_benchmark_output(err_line).unwrap_err(), "No Metal device");
}
