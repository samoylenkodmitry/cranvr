use super::*;

#[test]
fn benchmark_measures_all_candidate_profiles_and_roundtrips_json() {
    let report = run([960, 960]).expect("metal benchmark");
    assert!(!report.gpu.is_empty());
    let ids: Vec<&str> = report.profiles.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "eac_high",
            "eac_medium",
            "hevc_high_8",
            "hevc_high_10",
            "hevc_medium_10",
            "hevc_low_8",
            "hevc_off_8",
            "hevc_off_10",
            "hevc_panel_medium_10",
        ]
    );
    for profile in &report.profiles {
        assert!(profile.max_fps.is_finite() && profile.max_fps > 0.0, "{profile:?}");
        assert!(profile.render_ms.is_finite() && profile.render_ms > 0.0, "{profile:?}");
        assert!(profile.encode_ms.is_finite() && profile.encode_ms >= 0.0, "{profile:?}");
        assert!(profile.avg_kb.is_finite() && profile.avg_kb > 0.0, "{profile:?}");
    }
    let json = serde_json::to_string(&report).expect("serialize");
    let decoded: Report = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(decoded.gpu, report.gpu);
    assert_eq!(decoded.profiles.len(), report.profiles.len());
    for (got, want) in decoded.profiles.iter().zip(&report.profiles) {
        assert_eq!((&got.id, &got.codec, &got.foveation, got.ten_bit, got.slices), (&want.id, &want.codec, &want.foveation, want.ten_bit, want.slices));
        assert!((got.max_fps - want.max_fps).abs() < 1e-6);
        assert!((got.encode_ms - want.encode_ms).abs() < 1e-6);
    }
}
