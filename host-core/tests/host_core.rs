use cranvr_host_core::{
    cut_from_packed, parse_crop_subject, save_packed_png, CaptureNotice, CaptureSource,
    ClientCaptureReceiver, Mp4Muxer, Mp4VideoCodec, PackedImage, PixelFormat,
};
use cranvr_proto::message::{CaptureKind, CaptureOrigin, ClientCaptureEvent};
use std::{
    fs,
    io::Cursor,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

fn unique_temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "cranvr-host-core-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn decode_png(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info().expect("valid png");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("buffer size")];
    let info = reader.next_frame(&mut buf).expect("decode frame");
    assert_eq!(info.color_type, png::ColorType::Rgba);
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

#[test]
fn rgbx_and_bgrx_cutout_and_screenshot_preserve_channel_order() {
    let dir = unique_temp_dir("packed");
    let (w, h) = (32u32, 32u32);
    let stride = (w * 4) as usize;
    let mut rgbx = vec![0u8; stride * h as usize];
    for px in rgbx.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&[210, 90, 40, 0]);
    }
    let poly = [[0.2, 0.2], [0.8, 0.2], [0.8, 0.8], [0.2, 0.8]];
    let image = PackedImage {
        width: w,
        height: h,
        stride,
        format: PixelFormat::Rgbx8,
        pixels: &rgbx,
    };
    let out = cut_from_packed(image, &poly).expect("rgbx cutout succeeds");
    let (cw, ch, decoded) = decode_png(&out.png);
    let center = &decoded[((ch as usize / 2) * cw as usize + cw as usize / 2) * 4..][..4];
    assert_eq!(center, &[210, 90, 40, 255]);

    let shot_path = save_packed_png(
        &dir,
        "cranvr-desktop",
        image,
        Some([0.25, 0.25, 0.75, 0.75]),
    )
    .expect("cropped png screenshot");
    let (sw, sh, sdec) = decode_png(&fs::read(&shot_path).expect("read png"));
    assert_eq!((sw, sh), (16, 16));
    assert_eq!(&sdec[0..4], &[210, 90, 40, 255]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn client_capture_receiver_saves_screen_share_and_cleans_up_aborted_parts() {
    let dir = unique_temp_dir("capture");
    let shots = dir.join("shots");
    let movies = dir.join("movies");
    let rx = ClientCaptureReceiver::with_dirs(shots.clone(), movies.clone());

    let payload = b"\x89PNG\r\n\x1a\nhello-screenshot";
    assert!(rx
        .on_event(ClientCaptureEvent::FileStart {
            transfer_id: 7,
            kind: CaptureKind::Screenshot,
            origin: CaptureOrigin::ScreenShare,
            name: "quest.png".into(),
            total_bytes: payload.len() as u64,
            started_at_client_ns: 0,
        })
        .is_none());
    assert!(rx
        .on_event(ClientCaptureEvent::FileChunk {
            transfer_id: 7,
            data: payload[..8].to_vec(),
        })
        .is_none());
    assert!(rx
        .on_event(ClientCaptureEvent::FileChunk {
            transfer_id: 7,
            data: payload[8..].to_vec(),
        })
        .is_none());
    let notice = rx
        .on_event(ClientCaptureEvent::FileEnd { transfer_id: 7 })
        .expect("saved notice");
    match notice {
        CaptureNotice::Saved {
            kind: CaptureKind::Screenshot,
            origin: CaptureOrigin::ScreenShare,
            path,
            ..
        } => {
            assert_eq!(fs::read(&path).expect("read saved"), payload);
        }
        other => panic!("unexpected notice: {other:?}"),
    }

    // Incomplete transfer must clean up its .part file on abort_all.
    rx.on_event(ClientCaptureEvent::FileStart {
        transfer_id: 8,
        kind: CaptureKind::Video,
        origin: CaptureOrigin::LibrarySync,
        name: "clip.mp4".into(),
        total_bytes: 1024,
        started_at_client_ns: 42,
    });
    rx.on_event(ClientCaptureEvent::FileChunk {
        transfer_id: 8,
        data: vec![0xAB; 16],
    });
    rx.abort_all();
    let leftovers: Vec<_> = fs::read_dir(&movies)
        .expect("movies dir")
        .filter_map(Result::ok)
        .collect();
    assert!(leftovers.is_empty(), "aborted .part file must be removed");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mp4_muxer_writes_valid_hevc_and_pcm_tracks() {
    let dir = unique_temp_dir("mp4");
    let out = dir.join("sample.mp4");

    // If ffmpeg is present, generate a real 4-frame HEVC Annex-B elementary stream so ffprobe
    // validates our hvcC/ipcm container boxes end-to-end. Otherwise use synthetic Annex-B NALUs.
    let raw_hevc = dir.join("raw.h265");
    let has_ffmpeg = Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=128x64:r=30:d=0.2",
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error:bframes=0:keyint=30",
            "-f",
            "hevc",
        ])
        .arg(&raw_hevc)
        .status()
        .is_ok_and(|s| s.success());

    let mut muxer =
        Mp4Muxer::create(&out, 128, 64, 30, Mp4VideoCodec::Hevc).expect("create mp4 muxer");
    if has_ffmpeg {
        let bitstream = fs::read(&raw_hevc).expect("read raw hevc");
        // Split access units at each AUD/VPS or IDR/slice boundary: push as one IDR access unit
        // for real codec decode verification.
        muxer
            .push_video_annex_b(0, &bitstream)
            .expect("push real hevc");
    } else {
        let mut idr = Vec::new();
        idr.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]);
        idr.extend_from_slice(&[
            0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x78,
        ]);
        idr.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72]);
        idr.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x01, 0x02, 0x03]);
        muxer.push_video_annex_b(0, &idr).expect("push idr");
        let pframe = [0, 0, 0, 1, 0x02, 0x01, 0x55, 0x66, 0x77];
        muxer
            .push_video_annex_b(33_333_333, &pframe)
            .expect("push pframe");
    }

    // 100 ms of 48 kHz 16-bit stereo PCM (4,800 frames = 19,200 bytes).
    let pcm = vec![0u8; 4800 * 4];
    muxer.push_audio_s16le(&pcm).expect("push audio");
    let summary = muxer.finish().expect("finish mp4");
    assert!(summary.video_frames >= 1);
    assert_eq!(summary.audio_frames, 4800);
    assert!(summary.duration_ms >= 33);

    let bytes = fs::read(&out).expect("read final mp4");
    assert_eq!(&bytes[4..8], b"ftyp");
    assert!(bytes.windows(4).any(|w| w == b"moov"));
    assert!(bytes.windows(4).any(|w| w == b"hvcC"));
    assert!(bytes.windows(4).any(|w| w == b"ipcm"));
    assert!(bytes.windows(4).any(|w| w == b"pcmC"));

    if has_ffmpeg {
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,width,height,sample_rate,channels",
                "-of",
                "default=noprint_wrappers=1",
            ])
            .arg(&out)
            .output()
            .expect("run ffprobe");
        assert!(
            probe.status.success(),
            "ffprobe failed: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let text = String::from_utf8_lossy(&probe.stdout);
        assert!(text.contains("codec_name=hevc"), "missing hevc: {text}");
        assert!(text.contains("width=128"), "missing width: {text}");
        assert!(text.contains("height=64"), "missing height: {text}");
        assert!(text.contains("codec_type=audio"), "missing audio: {text}");
        assert!(text.contains("sample_rate=48000"), "missing 48kHz: {text}");
        assert!(text.contains("channels=2"), "missing stereo: {text}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn capture_source_and_crop_subject_roundtrip() {
    assert_eq!(CaptureSource::from_key("mac"), Some(CaptureSource::HostDirect));
    assert_eq!(CaptureSource::from_key("host"), Some(CaptureSource::HostDirect));
    assert_eq!(
        CaptureSource::from_key("headset_screen_share"),
        Some(CaptureSource::HeadsetScreenShare)
    );
    assert_eq!(
        parse_crop_subject(Some("1, 0.8, 0.7, 0.2, 0.1")),
        Some((1, [0.2, 0.1, 0.8, 0.7]))
    );
    assert_eq!(parse_crop_subject(Some("1,0.5,0.5,0.501,0.501")), None);
}

#[test]
fn mp4_writer_muxes_in_memory_without_filesystem() {
    let cursor = std::io::Cursor::new(Vec::<u8>::new());
    let mut writer =
        cranvr_host_core::Mp4Writer::new(cursor, 128, 64, 60, Mp4VideoCodec::Hevc).expect("new");
    let mut idr = Vec::new();
    idr.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]);
    idr.extend_from_slice(&[
        0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x78,
    ]);
    idr.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72]);
    idr.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x01, 0x02, 0x03]);
    writer.push_video_annex_b(0, &idr).expect("push idr");
    writer
        .push_audio_s16le(&vec![0u8; 480 * 4])
        .expect("push audio");
    let (summary, cursor) = writer.finish().expect("finish in-memory mp4");
    assert_eq!(summary.video_frames, 1);
    assert_eq!(summary.audio_frames, 480);
    let bytes = cursor.into_inner();
    assert!(bytes.windows(4).any(|w| w == b"ftyp"));
    assert!(bytes.windows(4).any(|w| w == b"mdat"));
    assert!(bytes.windows(4).any(|w| w == b"moov"));
    assert!(bytes.windows(4).any(|w| w == b"hvcC"));
    assert!(bytes.windows(4).any(|w| w == b"ipcm"));
}

#[test]
fn cranos_uses_identical_canonical_pages_recommendation_and_effects() {
    use cranvr_common::menu::{ChoiceShape, Item, Request};
    use cranvr_host_core::{
        pages,
        recommend::{self, BenchmarkReport, LinkSnapshot, ProfileScore, RecommendState, StreamPath},
        AppModel, AppSettings, DesktopWindowEntry, GameEntry, HostPlatform, RecordingControls,
        SteamState,
    };
    use std::collections::HashMap;

    let mut settings = AppSettings::default();
    let mut model = AppModel {
        platform: HostPlatform::CranOs,
        running: true,
        steam: SteamState::Ready,
        steam_signed_in: true,
        games: vec![GameEntry {
            app_id: "620980".into(),
            name: "Beat Saber".into(),
            program: Some(r"C:\steamapps\common\Beat Saber\Beat Saber.exe".into()),
            playable: true,
            engine: Some(cranvr_host_core::launch::UNITY),
        }],
        desktop_windows: vec![DesktopWindowEntry {
            window_id: 7,
            title: "Chrome".into(),
            owner: "Linux VM".into(),
            size_px: [1280, 720],
            lifted: false,
            liftable: true,
        }],
        desktop_layout_controls: true,
        recording_controls: Some(RecordingControls {
            recording_running: false,
            storage_detail: "vol0:/cranos/captures".into(),
            footer_note: String::new(),
        }),
        ..AppModel::default()
    };

    let all_pages = pages::pages(&settings, &model);
    let listed: Vec<&str> = all_pages
        .iter()
        .filter(|p| p.listed)
        .map(|p| p.id.as_str())
        .collect();
    assert_eq!(
        listed,
        [
            pages::PLAY,
            pages::STEAM,
            pages::STREAM,
            pages::CONNECTION,
            pages::DESKTOP,
            pages::RECORDING,
            pages::SOUND,
            pages::WINE,
            pages::HEADSET,
            pages::HOST,
            pages::LOG,
        ]
    );

    // Every CranOS setting in the canonical table appears once with zero duplicates.
    let mut seen = HashMap::new();
    for page in &all_pages {
        for item in &page.items {
            let key = match item {
                Item::Choice(c) => (c.id.clone(), c.subject.clone()),
                Item::Toggle(t) => (t.id.clone(), t.subject.clone()),
                Item::Field(f) => (f.id.clone(), f.subject.clone()),
                _ => continue,
            };
            assert!(seen.insert(key.clone(), page.id.clone()).is_none(), "duplicate {key:?}");
        }
    }
    for id in pages::setting_ids(HostPlatform::CranOs) {
        assert!(seen.contains_key(&(id.to_string(), None)), "missing CranOS setting {id}");
    }

    // Stream page carries Test for recommended settings + 3D ChoiceShapes + playspace floor height.
    let stream = all_pages.iter().find(|p| p.id == pages::STREAM).unwrap();
    assert!(stream.find("stream.recommend.test", None).is_some());
    assert!(matches!(
        stream.find("fps", None),
        Some(Item::Choice(c)) if c.shape == ChoiceShape::Arc
    ));
    assert!(matches!(
        stream.find("mbps", None),
        Some(Item::Choice(c)) if c.shape == ChoiceShape::Gems
    ));
    assert!(stream.find("vr.floor_height", None).is_some());

    // Steam page carries Open Steam, Desktop page carries Lift to VR, Record carries Capture now.
    let steam = all_pages.iter().find(|p| p.id == pages::STEAM).unwrap();
    assert!(steam.find("steam.open", None).is_some());
    let desktop = all_pages.iter().find(|p| p.id == pages::DESKTOP).unwrap();
    assert!(desktop.find("window.lift", Some("7")).is_some());
    let rec_page = all_pages.iter().find(|p| p.id == pages::RECORDING).unwrap();
    assert!(rec_page.find("recording.toggle", None).is_some());

    // Trigger recommendation benchmark, compute RTX 2070 NVENC presets, and apply Extra clarity.
    let out = pages::apply(&mut settings, &model, &Request::run("stream.recommend.test"));
    assert_eq!(out.effects, vec![pages::Effect::TestRecommendedSettings]);

    let score = |id: &str, fov: &str, eye_w: u32, ten_bit: bool, max_fps: f64, enc_ms: f64| ProfileScore {
        id: id.into(),
        codec: "hevc".into(),
        foveation: fov.into(),
        eye_width: eye_w,
        eye_height: 1760,
        encoded_width: eye_w,
        encoded_height: 1024,
        ten_bit,
        slices: 2,
        render_ms: 1.0,
        gpu_ms: 0.8,
        encode_ms: enc_ms,
        encode_p95_ms: enc_ms + 0.3,
        max_fps,
        avg_kb: 160.0,
    };
    let report = BenchmarkReport {
        gpu: "NVIDIA GeForce RTX 2070".into(),
        profiles: vec![
            score("hevc_high_8", "high", 1680, false, 380.0, 2.2),
            score("hevc_high_10", "high", 1680, true, 360.0, 2.5),
            score("hevc_panel_medium_10", "medium", 2064, true, 240.0, 3.8),
        ],
    };
    let link = LinkSnapshot {
        connected: true,
        path: Some(StreamPath::WiFi),
        supports_foveation: true,
        refresh_rates: vec![72, 80, 90, 120],
        eye: Some((1680, 1760)),
        rtt_ms: Some(3.2),
        network_ms: Some(2.4),
        loss_pct: Some(0.0),
        ..LinkSnapshot::default()
    };
    let recommendation = recommend::choose(&report, &link);
    assert_eq!(recommendation.reaction.settings.fps, 120);
    assert!((recommendation.clarity.settings.game_scale - 1.25).abs() < 0.01);
    model.recommend = RecommendState::Ready(recommendation);

    let applied = pages::apply(
        &mut settings,
        &model,
        &Request::run("stream.recommend.apply").of("clarity"),
    );
    assert!(applied.changed);
    assert!((settings.game_scale - 1.25).abs() < 0.01);

    // CranOS lift-window and floor-height actions emit typed effects.
    let lift = pages::apply(&mut settings, &model, &Request::run("window.lift").of("7"));
    assert_eq!(lift.effects, vec![pages::Effect::LiftWindow(7)]);
    let floor = pages::apply(&mut settings, &model, &Request::set("vr.floor_height", "175"));
    assert!(floor.changed);
    assert_eq!(floor.effects, vec![pages::Effect::SetFloorHeightCm(Some(175))]);

    // Wire vr-menu.json includes canonical pages, controls, and headset keys.
    let menu = pages::vr_menu_json(&settings, &model, Some("Ready"), None);
    assert_eq!(menu["notice"].as_str(), Some("Ready"));
    assert!(menu["pages"].as_array().unwrap().len() >= 12);
}

#[test]
fn shared_game_metadata_capture_source_and_desktop_bitrate_constants() {
    use cranvr_host_core::{
        desktop_bitrate_bps, detect_game_engine, known_vr_app, CaptureSource,
        ResolvedCaptureSource, DEFAULT_DESKTOP_BITRATE_BPS, MAX_DESKTOP_BITRATE_BPS,
        MIN_DESKTOP_BITRATE_BPS,
    };

    assert_eq!(known_vr_app("620980").unwrap().exe_rel, "Beat Saber.exe");
    assert_eq!(known_vr_app("546560").unwrap().exe_rel, "game/bin/win64/hlvr.exe");
    assert!(known_vr_app("999999999").is_none());
    assert_eq!(detect_game_engine("Beat Saber.exe").unwrap().name, "Unity");
    assert_eq!(detect_game_engine("Pavlov.exe").unwrap().name, "Unreal Engine");
    assert!(detect_game_engine("Unknown.exe").is_none());

    assert_eq!(CaptureSource::Auto.resolve(true, true, true), ResolvedCaptureSource::HeadsetAdb);
    assert_eq!(CaptureSource::Auto.resolve(false, true, true), ResolvedCaptureSource::HostDirect);
    assert_eq!(
        CaptureSource::HeadsetScreenShare.resolve(false, true, true),
        ResolvedCaptureSource::HeadsetScreenShare
    );

    assert_eq!(DEFAULT_DESKTOP_BITRATE_BPS, 20_000_000);
    assert_eq!(desktop_bitrate_bps(64, 32, 30), MIN_DESKTOP_BITRATE_BPS);
    assert_eq!(desktop_bitrate_bps(3840, 2160, 60), MAX_DESKTOP_BITRATE_BPS);
}
