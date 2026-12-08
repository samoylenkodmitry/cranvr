use cranvr_vt::{BitDepth, ChromaLocation, Decoder, EncodeOptions, Encoder, EncoderConfig, KEY_EVERY};
use std::{sync::mpsc, time::{Duration, Instant}};

fn fill_textured(buffer: &mut cranvr_vt::PixelBuffer, shift: usize, tint_cr: u8) {
    let w = buffer.width();
    let h = buffer.height();
    buffer.with_planes_mut(|y, ys, uv, uvs| {
        for row in 0..h {
            let line = &mut y[row * ys..row * ys + w];
            for (x, pixel) in line.iter_mut().enumerate() {
                let cx = (x + shift) / 16;
                let cy = (row + shift / 2) / 16;
                let fine = ((x * 7 + row * 13 + shift * 3) & 63) as u8;
                *pixel = if (cx ^ cy) & 1 == 0 { 60 + fine } else { 150 + fine };
            }
        }
        for row in 0..h / 2 {
            for x in 0..w / 2 {
                uv[row * uvs + x * 2] = 100;
                uv[row * uvs + x * 2 + 1] = tint_cr;
            }
        }
    });
}

#[test]
fn ltr_refresh_recovers_after_dropped_frames_without_idr_spike() {
    let (tx, rx) = mpsc::channel();
    let config = EncoderConfig {
        width: 1024,
        height: 512,
        fps: 120.0,
        bitrate_bps: 30_000_000,
        full_range: true,
        strict_rate: true,
        key_every: Some(KEY_EVERY),
        max_qp: None,
        real_time: true,
        chroma_location: ChromaLocation::Left,
        bit_depth: BitDepth::Eight,
    };
    let encoder = Encoder::with_ltr_output(&config, move |f| {
        tx.send(f).ok();
    })
    .expect("ltr encoder");
    if !encoder.ltr_enabled() {
        // Paravirtualized macOS CI VMs may not expose hardware EnableLTR.
        return;
    }

    let mut acked: Vec<i64> = Vec::new();
    let mut frames = Vec::new();
    for i in 0..18usize {
        let mut buf = encoder.pixel_buffer().expect("pixel buffer");
        let tint = if i >= 15 { 230 } else { 90 };
        fill_textured(&mut buf, i * 2, tint);
        let opts = EncodeOptions {
            force_idr: i == 0,
            force_ltr_refresh: i == 15,
            acknowledged_ltr_tokens: &acked,
        };
        encoder
            .encode_with(&buf, Duration::from_micros(i as u64 * 8_333), 1000 + i as u64, opts)
            .expect("encode_with");
        let frame = rx.recv_timeout(Duration::from_secs(2)).expect("encoded frame");
        if i < 5 {
            if let Some(tok) = frame.ltr_token {
                acked.push(tok);
            }
        }
        frames.push(frame);
    }

    let mut buf = encoder.pixel_buffer().expect("pixel buffer");
    fill_textured(&mut buf, 18 * 2, 230);
    encoder
        .encode_with(&buf, Duration::from_micros(18 * 8_333), 1018, EncodeOptions { force_idr: true, ..Default::default() })
        .expect("forced idr");
    let forced_idr = rx.recv_timeout(Duration::from_secs(2)).expect("forced idr frame");
    eprintln!(
        "LTR refresh frame 15: {} B (is_idr={}) vs forced IDR frame 18: {} B (IDR is {:.2}x larger)",
        frames[15].data.len(),
        frames[15].is_idr,
        forced_idr.data.len(),
        forced_idr.data.len() as f64 / frames[15].data.len().max(1) as f64
    );
    drop(encoder);

    assert!(!acked.is_empty());
    assert!(!frames[15].is_idr);
    assert!(frames[15].is_ltr_refresh, "frame 15 should be marked as an LTR refresh");
    assert!(frames[15].data.len() < forced_idr.data.len(), "LTR refresh must be smaller than forced IDR");

    // Verify decode after dropping frames 5..15, including with parameter sets prepended
    // (exactly as cranvr-client does when meta.key == true).
    let (dtx, drx) = mpsc::channel();
    let config_nals = frames[0].config_nals.as_ref().expect("VPS/SPS/PPS on frame 0");
    let mut decoder = Decoder::new(config_nals, vec![(0.5, 0.5)], dtx).expect("decoder");
    for i in (0..5).chain(15..18) {
        if i == 15 {
            let mut with_ps = Vec::with_capacity(config_nals.len() + frames[i].data.len());
            with_ps.extend_from_slice(config_nals);
            with_ps.extend_from_slice(&frames[i].data);
            decoder.decode(frames[i].timestamp_ns, &with_ps).expect("decode LTR refresh with parameter sets");
        } else {
            decoder.decode(frames[i].timestamp_ns, &frames[i].data).expect("decode");
        }
    }
    let decoded: Vec<_> = std::iter::from_fn(|| drx.recv_timeout(Duration::from_millis(200)).ok()).collect();
    let recovered = decoded.iter().find(|d| d.timestamp_ns == 1015).expect("frame 15 (LTR refresh) should decode cleanly");
    assert!(recovered.samples[0].cr > 190, "recovered frame 15 should carry Cr=230, got {:?}", recovered.samples[0]);
}

#[test]
fn measure_ltr_encode_speed_at_quest3_foveated_size() {
    for (width, height) in [(1984u32, 928u32), (2432, 1152)] {
        for (strict_rate, ltr) in [(false, false), (true, false), (true, true)] {
            let (tx, rx) = mpsc::channel();
            let config = EncoderConfig {
                width,
                height,
                fps: 120.0,
                bitrate_bps: 100_000_000,
                full_range: true,
                strict_rate,
                key_every: Some(KEY_EVERY),
                max_qp: None,
                real_time: true,
                chroma_location: ChromaLocation::Left,
                bit_depth: BitDepth::Eight,
            };
            let encoder = if ltr {
                Encoder::with_ltr_output(&config, move |f| { tx.send(f).ok(); }).unwrap()
            } else {
                Encoder::with_output(&config, move |f| { tx.send(f).ok(); }).unwrap()
            };
            let mut bufs = Vec::new();
            for k in 0..4 {
                let mut b = encoder.pixel_buffer().unwrap();
                fill_textured(&mut b, k * 8, 140);
                bufs.push(b);
            }
            // Warmup 5 frames
            for i in 0..5usize {
                encoder.encode(&bufs[i % 4], Duration::from_micros(i as u64 * 8_333), i as u64, i == 0).unwrap();
                let _ = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            // Measure 40 frames (up to 2 in flight)
            let start = Instant::now();
            let mut sum_ms = 0.0;
            let mut max_ms = 0.0f64;
            let mut received = 0usize;
            for i in 5..45usize {
                while encoder.in_flight() >= 2 {
                    let f = rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    let ms = f.encode_time.as_secs_f64() * 1e3;
                    sum_ms += ms;
                    max_ms = max_ms.max(ms);
                    received += 1;
                }
                encoder.encode(&bufs[i % 4], Duration::from_micros(i as u64 * 8_333), i as u64, false).unwrap();
            }
            while received < 40 {
                let f = rx.recv_timeout(Duration::from_secs(2)).unwrap();
                let ms = f.encode_time.as_secs_f64() * 1e3;
                sum_ms += ms;
                max_ms = max_ms.max(ms);
                received += 1;
            }
            let elapsed = start.elapsed().as_secs_f64();
            let fps = 40.0 / elapsed;
            eprintln!(
                "BENCH {width}x{height} strict={strict_rate:<5} ltr={ltr:<5} enabled={:<5}: mean_encode={:.2} ms max={:.2} ms throughput={:.1} fps",
                encoder.ltr_enabled(),
                sum_ms / 40.0,
                max_ms,
                fps
            );
        }
    }
}
