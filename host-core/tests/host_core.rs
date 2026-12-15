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
