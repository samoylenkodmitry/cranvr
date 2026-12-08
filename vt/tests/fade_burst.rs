use cranvr_vt::{BitDepth, ChromaLocation, Decoder, Encoder, EncoderConfig, KEY_EVERY};
use std::{sync::mpsc, time::Duration};

fn fill_textured_scene(buffer: &mut cranvr_vt::PixelBuffer, frame_idx: usize) {
    let w = buffer.width();
    let h = buffer.height();
    let shift = frame_idx * 17;
    buffer.with_planes_mut(|y, ys, uv, uvs| {
        for row in 0..h {
            let line = &mut y[row * ys..row * ys + w];
            let ry = row.wrapping_add(frame_idx * 11);
            for (x, px) in line.iter_mut().enumerate() {
                let sx = x.wrapping_add(shift);
                let tile = ((sx >> 3) ^ (ry >> 3)) & 1;
                let grain = (sx.wrapping_mul(37) ^ ry.wrapping_mul(91) ^ frame_idx.wrapping_mul(131)) & 63;
                let grad = ((sx + ry) >> 2) & 63;
                let base = if tile == 0 { 40 } else { 128 };
                *px = (base + grad + grain).min(255) as u8;
            }
        }
        for row in 0..h / 2 {
            let line = &mut uv[row * uvs..row * uvs + w];
            let ry = row.wrapping_add(frame_idx * 5);
            for (x, pair) in line.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let sx = x.wrapping_add(frame_idx * 9);
                let band = ((sx >> 4) ^ (ry >> 4)) & 1;
                pair[0] = if band == 0 { 72 + ((sx * 5) & 31) as u8 } else { 184 - ((ry * 5) & 31) as u8 };
                pair[1] = if band == 0 { 192 - ((ry * 3) & 31) as u8 } else { 68 + ((sx * 3) & 31) as u8 };
            }
        }
    });
}

fn fill_black(buffer: &mut cranvr_vt::PixelBuffer) {
    buffer.with_planes_mut(|y, _, uv, _| {
        y.fill(0);
        uv.fill(128);
    });
}

fn mbps_of(sizes: &[usize], fps: f64) -> f64 {
    let bytes: usize = sizes.iter().sum();
    bytes as f64 * 8.0 * fps / sizes.len() as f64 / 1e6
}

#[test]
fn real_time_encoder_caps_post_black_fade_burst_and_recovers_steady_rate() {
    let fps = 120.0f32;
    let target_bps = 60_000_000u64;
    let target_mbps = target_bps as f64 / 1e6;
    let (tx, rx) = mpsc::channel();
    let config = EncoderConfig {
        width: 1024,
        height: 768,
        fps,
        bitrate_bps: target_bps,
        full_range: true,
        strict_rate: false,
        key_every: Some(KEY_EVERY),
        max_qp: None,
        real_time: true,
        chroma_location: ChromaLocation::Center,
        bit_depth: BitDepth::Eight,
    };
    let encoder = Encoder::new(&config, tx).expect("encoder");

    let mut noisy = Vec::with_capacity(12);
    for i in 0..12usize {
        let mut buf = encoder.pixel_buffer().expect("textured buffer");
        fill_textured_scene(&mut buf, i);
        noisy.push(buf);
    }
    let mut black = encoder.pixel_buffer().expect("black buffer");
    fill_black(&mut black);

    // 48 noisy (steady) -> 72 black (0.6 s fade) -> 60 noisy (burst + recovery)
    // -> 24 black with mid-fade bitrate change (30 Mbps) -> 48 noisy.
    let total = 252usize;
    let step_us = (1_000_000.0 / f64::from(fps)).round() as u64;
    let mut sizes = Vec::with_capacity(total);
    let (dec_tx, dec_rx) = mpsc::channel();
    let mut decoder = None;

    for i in 0..total {
        if i == 192 {
            encoder.set_bitrate(target_bps / 2);
        }
        let is_black = (48..120).contains(&i) || (180..204).contains(&i);
        let buf = if is_black { &black } else { &noisy[i % noisy.len()] };
        encoder
            .encode(buf, Duration::from_micros(i as u64 * step_us), i as u64 + 1, i == 0)
            .expect("encode");
        let frame = rx.recv_timeout(Duration::from_secs(5)).expect("encoded frame");
        sizes.push(frame.data.len());
        if let Some(cfg) = &frame.config_nals {
            if decoder.is_none() {
                decoder = Some(Decoder::new(cfg, Vec::new(), dec_tx.clone()).expect("decoder"));
            }
        }
        if let Some(dec) = decoder.as_mut() {
            dec.decode(frame.timestamp_ns, &frame.data).expect("decode");
        }
    }
    drop(decoder);
    let decoded = dec_rx.try_iter().count();

    assert!(decoded > 0, "expected decoded frames");
    let steady = mbps_of(&sizes[18..48], f64::from(fps));
    let black_rate = mbps_of(&sizes[60..120], f64::from(fps));
    let burst15 = mbps_of(&sizes[120..135], f64::from(fps));
    let burst30 = mbps_of(&sizes[120..150], f64::from(fps));
    let tail = mbps_of(&sizes[156..180], f64::from(fps));
    let lowered = mbps_of(&sizes[228..252], f64::from(fps));
    eprintln!("steady={steady:.1}M black={black_rate:.1}M b15={burst15:.1}M b30={burst30:.1}M tail={tail:.1}M lowered={lowered:.1}M");

    assert!(black_rate < target_mbps * 0.2, "black fade should stay quiet: {black_rate:.1}M");
    // Compare against an unclamped 1.0 s window only when this host's encoder saturates the target.
    if steady >= target_mbps * 0.7 {
        assert!(
            burst15 <= target_mbps * 1.45,
            "15-frame post-fade burst should stay capped (steady={steady:.1}M, b15={burst15:.1}M, target={target_mbps:.1}M)"
        );
        assert!(
            burst30 <= target_mbps * 1.30,
            "30-frame post-fade burst should stay capped (steady={steady:.1}M, b30={burst30:.1}M, target={target_mbps:.1}M)"
        );
        assert!(
            tail >= target_mbps * 0.75 && tail <= target_mbps * 1.15,
            "steady rate should resume after recovery (tail={tail:.1}M, target={target_mbps:.1}M)"
        );
        assert!(
            lowered <= target_mbps * 0.65,
            "mid-fade bitrate drop should hold after recovery (lowered={lowered:.1}M, target={:.1}M)",
            target_mbps * 0.5
        );
    }
}
