use crate::{
    eac::{EacEncoder, EacSource, DEFAULT_TOL, MAX_TOL, RAISE_TOL_STEP, TARGET_BYTES_ADB},
    render::{ComposeParams, Params, Renderer},
};
use cranvr_proto::eac::{decode_r11_eac_block, uv_byte_len, y_byte_len, y_tex_size, EacMirror, HEADER_LEN};
use cranvr_vt::PixelBuffer;

fn solid_bgra(w: usize, h: usize, r: u8, g: u8, b: u8) -> PixelBuffer {
    let mut buf = PixelBuffer::new_bgra(w, h).expect("bgra buffer");
    buf.with_bgra_mut(|data, stride| {
        for y in 0..h {
            let row = &mut data[y * stride..y * stride + w * 4];
            for px in row.as_chunks_mut::<4>().0 {
                *px = [b, g, r, 255];
            }
        }
    });
    buf
}

fn identity_compose(eye_w: u32, eye_h: u32) -> ComposeParams {
    let fov = [-1.0, 1.0, 1.0, -1.0];
    ComposeParams {
        fov: [fov, fov],
        src_fov: [fov, fov],
        src_rect: [[0.0, 0.0, 1.0, 1.0]; 2],
        eye_w,
        eye_h,
        full_range: 1,
        ..Default::default()
    }
}

#[test]
fn metal_eac_hits_exact_black_white_and_neutral_gray_chroma() {
    let mut renderer = Renderer::new().expect("Metal renderer");
    let (eye_w, eye_h) = (64, 64);
    let (w, h) = (eye_w * 2, eye_h);
    let mut enc = EacEncoder::new(&renderer, w, h, true, true, 120.0).expect("EacEncoder");
    let mut mirror = EacMirror::new();
    let mut dst_y = vec![0_u8; y_byte_len(w, h)];
    let mut dst_uv = vec![0_u8; uv_byte_len(w, h)];

    // Pure black left eye, pure white right eye.
    let black = solid_bgra(eye_w as usize, eye_h as usize, 0, 0, 0);
    let white = solid_bgra(eye_w as usize, eye_h as usize, 255, 255, 255);
    let out = enc
        .encode(&mut renderer, EacSource::Game { left: &black, right: &white, params: identity_compose(eye_w, eye_h) }, true)
        .expect("encode black/white");
    assert!(out.key);
    mirror.apply(&out.bytes, 0, &mut dst_y, &mut dst_uv).expect("unpack");

    let (y_tw, _) = y_tex_size(w, h);
    let y_row_blocks = (y_tw / 4) as usize;
    let left_y = decode_r11_eac_block(dst_y[0..8].try_into().unwrap());
    let right_off = (y_row_blocks / 2) * 8;
    let right_y = decode_r11_eac_block(dst_y[right_off..right_off + 8].try_into().unwrap());
    assert_eq!(left_y, [0; 16], "pure black must decode to exact 0/2047");
    assert_eq!(right_y, [2047; 16], "pure white must decode to exact 2047/2047");

    // Neutral gray (128, 128, 128) must hit exact 1024/2047 chroma with zero hue bias.
    let gray = solid_bgra(eye_w as usize, eye_h as usize, 128, 128, 128);
    let out_g = enc
        .encode(&mut renderer, EacSource::Game { left: &gray, right: &gray, params: identity_compose(eye_w, eye_h) }, true)
        .expect("encode gray");
    mirror.apply(&out_g.bytes, 0, &mut dst_y, &mut dst_uv).expect("unpack gray");
    let u_blk = decode_r11_eac_block(dst_uv[0..8].try_into().unwrap());
    let v_blk = decode_r11_eac_block(dst_uv[8..16].try_into().unwrap());
    assert_eq!(u_blk, [1024; 16], "neutral Cb must hit exact 1024/2047");
    assert_eq!(v_blk, [1024; 16], "neutral Cr must hit exact 1024/2047");
}

#[test]
fn metal_eac_deadzone_silences_static_and_one_lsb_dither_then_tracks_single_band() {
    let mut renderer = Renderer::new().expect("Metal renderer");
    let (eye_w, eye_h) = (128, 130); // unaligned height (130 % 4 = 2) exercises edge padding
    let (w, h) = (eye_w * 2, eye_h);
    let mut enc = EacEncoder::new(&renderer, w, h, true, true, 120.0).expect("EacEncoder");
    enc.set_fixed_tol(Some(8));

    let base = solid_bgra(eye_w as usize, eye_h as usize, 64, 96, 160);
    let k = enc
        .encode(&mut renderer, EacSource::Game { left: &base, right: &base, params: identity_compose(eye_w, eye_h) }, true)
        .expect("keyframe");
    assert!(k.key);

    // Identical frame emits zero dirty bands (52-byte header only).
    let same = enc
        .encode(&mut renderer, EacSource::Game { left: &base, right: &base, params: identity_compose(eye_w, eye_h) }, false)
        .expect("same frame");
    assert!(!same.key);
    assert_eq!(same.dirty_bands, 0);
    assert_eq!(same.bytes.len(), HEADER_LEN);

    // 1-LSB flicker (+1 on alternating pixels) stays suppressed under tol = 8 (1.0 LSB).
    let mut dither = solid_bgra(eye_w as usize, eye_h as usize, 64, 96, 160);
    dither.with_bgra_mut(|data, stride| {
        for y in 0..eye_h as usize {
            let row = &mut data[y * stride..y * stride + eye_w as usize * 4];
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                if (x + y) % 2 == 0 {
                    px[1] = 97;
                }
            }
        }
    });
    let dith = enc
        .encode(&mut renderer, EacSource::Game { left: &dither, right: &base, params: identity_compose(eye_w, eye_h) }, false)
        .expect("dither frame");
    assert_eq!(dith.dirty_bands, 0, "1-LSB dither should remain clean under tol=8");

    // Large edit inside band 2 (rows 64..96) dirties only band 2.
    let mut edited = solid_bgra(eye_w as usize, eye_h as usize, 64, 96, 160);
    edited.with_bgra_mut(|data, stride| {
        for y in 70..80 {
            let row = &mut data[y * stride..y * stride + eye_w as usize * 4];
            for px in row.as_chunks_mut::<4>().0.iter_mut().take(16) {
                *px = [20, 20, 240, 255];
            }
        }
    });
    let delta = enc
        .encode(&mut renderer, EacSource::Game { left: &edited, right: &base, params: identity_compose(eye_w, eye_h) }, false)
        .expect("delta frame");
    assert_eq!(delta.dirty_bands, 1_u64 << 2);

    // Also verify scene kernel encodes full-precision 11-bit gradients cleanly.
    let mut scene_params = Params {
        fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
        head_q: [0.0, 0.0, 0.0, 1.0],
        head_p: [0.0, 1.6, 0.0, 0.0],
        eye_q: [[0.0, 0.0, 0.0, 1.0]; 2],
        eye_p: [[-0.032, 0.0, 0.0, 0.0], [0.032, 0.0, 0.0, 0.0]],
        eye_w,
        eye_h,
        full_range: 1,
        ..Default::default()
    };
    let mut mirror = EacMirror::new();
    let mut dy = vec![0; y_byte_len(w, h)];
    let mut duv = vec![0; uv_byte_len(w, h)];
    let scene_out = enc.encode(&mut renderer, EacSource::Scene(scene_params), true).expect("scene key");
    mirror.apply(&scene_out.bytes, 0, &mut dy, &mut duv).expect("unpack scene key");
    scene_params.head_p[0] = 0.05;
    let scene_delta = enc.encode(&mut renderer, EacSource::Scene(scene_params), false).expect("scene delta");
    assert!(!scene_delta.key);
    mirror.apply(&scene_delta.bytes, 0, &mut dy, &mut duv).expect("unpack scene delta");
}

#[test]
fn metal_eac_suppresses_zero_mean_temporal_dither_while_tracking_fades_and_edges() {
    let mut renderer = Renderer::new().expect("Metal renderer");
    let (eye_w, eye_h) = (128, 128);
    let (w, h) = (eye_w * 2, eye_h);
    let mut enc = EacEncoder::new(&renderer, w, h, true, true, 120.0).expect("EacEncoder");
    enc.set_fixed_tol(Some(32));

    let base = solid_bgra(eye_w as usize, eye_h as usize, 96, 96, 96);
    enc.encode(&mut renderer, EacSource::Game { left: &base, right: &base, params: identity_compose(eye_w, eye_h) }, true)
        .expect("keyframe");

    // Zero-mean monochrome dither peaking at +-5 8-bit LSBs (~40 / 2047 > tol = 32) stays suppressed.
    let pattern: [i16; 4] = [5, -5, 1, -1];
    let mut dithered = solid_bgra(eye_w as usize, eye_h as usize, 96, 96, 96);
    dithered.with_bgra_mut(|data, stride| {
        for y in 0..eye_h as usize {
            let row = &mut data[y * stride..y * stride + eye_w as usize * 4];
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let v = (96 + pattern[(x + y) & 3]) as u8;
                *px = [v, v, v, 255];
            }
        }
    });
    let dith = enc
        .encode(&mut renderer, EacSource::Game { left: &dithered, right: &dithered, params: identity_compose(eye_w, eye_h) }, false)
        .expect("dither frame");
    assert_eq!(dith.dirty_bands, 0, "zero-mean temporal dither peaking past tol should stay clean");

    // Coherent +2-LSB brightness lift across band 1 (rows 32..64) updates immediately despite tol = 32.
    let mut fade = solid_bgra(eye_w as usize, eye_h as usize, 96, 96, 96);
    fade.with_bgra_mut(|data, stride| {
        for y in 32..64 {
            let row = &mut data[y * stride..y * stride + eye_w as usize * 4];
            for px in row.as_chunks_mut::<4>().0 {
                *px = [98, 98, 98, 255];
            }
        }
    });
    let fade_out = enc
        .encode(&mut renderer, EacSource::Game { left: &fade, right: &base, params: identity_compose(eye_w, eye_h) }, false)
        .expect("fade frame");
    assert_eq!(fade_out.dirty_bands, 1_u64 << 1, "coherent +2-LSB fade should update on frame 0");

    // Single-pixel sharp jump (+16 LSBs) inside band 3 (rows 96..128) updates despite small block mean.
    enc.encode(&mut renderer, EacSource::Game { left: &base, right: &base, params: identity_compose(eye_w, eye_h) }, true)
        .expect("reset keyframe");
    let mut edge = solid_bgra(eye_w as usize, eye_h as usize, 96, 96, 96);
    edge.with_bgra_mut(|data, stride| {
        let off = 100 * stride + 10 * 4;
        data[off..off + 4].copy_from_slice(&[112, 112, 112, 255]);
    });
    let edge_out = enc
        .encode(&mut renderer, EacSource::Game { left: &edge, right: &base, params: identity_compose(eye_w, eye_h) }, false)
        .expect("edge frame");
    assert_eq!(edge_out.dirty_bands, 1_u64 << 3, "single-pixel edge jump should update on frame 0");

    // At tol = 48 the peak ceiling stays capped at 80/2047 (10 LSBs), so a +12-LSB spike refreshes.
    enc.set_fixed_tol(Some(48));
    enc.encode(&mut renderer, EacSource::Game { left: &base, right: &base, params: identity_compose(eye_w, eye_h) }, true)
        .expect("reset keyframe tol=48");
    let mut spike = solid_bgra(eye_w as usize, eye_h as usize, 96, 96, 96);
    spike.with_bgra_mut(|data, stride| {
        let off = 100 * stride + 10 * 4;
        data[off..off + 4].copy_from_slice(&[108, 108, 108, 255]);
    });
    let spike_out = enc
        .encode(&mut renderer, EacSource::Game { left: &spike, right: &base, params: identity_compose(eye_w, eye_h) }, false)
        .expect("spike frame");
    assert_eq!(spike_out.dirty_bands, 1_u64 << 3, "+12-LSB spike should bypass tol=48 deadzone");
}

#[test]
fn metal_eac_preserves_midtone_antialiased_edge_with_four_table_search() {
    let mut renderer = Renderer::new().expect("Metal renderer");
    let (eye_w, eye_h) = (64, 64);
    let (w, h) = (eye_w * 2, eye_h);
    let mut enc = EacEncoder::new(&renderer, w, h, true, true, 120.0).expect("EacEncoder");
    let mut mirror = EacMirror::new();
    let mut dst_y = vec![0_u8; y_byte_len(w, h)];
    let mut dst_uv = vec![0_u8; uv_byte_len(w, h)];

    let cols: [u8; 4] = [0, 110, 128, 255];
    let mut stripe = PixelBuffer::new_bgra(eye_w as usize, eye_h as usize).expect("bgra buffer");
    stripe.with_bgra_mut(|data, stride| {
        for y in 0..eye_h as usize {
            let row = &mut data[y * stride..y * stride + eye_w as usize * 4];
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let v = cols[x & 3];
                *px = [v, v, v, 255];
            }
        }
    });
    let out = enc
        .encode(&mut renderer, EacSource::Game { left: &stripe, right: &stripe, params: identity_compose(eye_w, eye_h) }, true)
        .expect("encode stripe");
    mirror.apply(&out.bytes, 0, &mut dst_y, &mut dst_uv).expect("unpack stripe");
    let blk = decode_r11_eac_block(dst_y[0..8].try_into().unwrap());
    // decode_r11_eac_block returns row-major 4x4 values; column 2 holds 128 (~1028/2047).
    let mid_110 = i32::from(blk[1]);
    let mid_128 = i32::from(blk[2]);
    assert!((mid_128 - 1028).abs() <= 40, "expected midtone 128 near 1028 with table 13, got {mid_128}");
    assert!((mid_110 - 883).abs() <= 48, "expected midtone 110 near 883 with table 13, got {mid_110}");
}

fn mixed_noise_bgra(w: usize, h: usize, mut base_seed: u32, mut alt_seed: u32, alt_rows: usize) -> PixelBuffer {
    let step = |s: &mut u32| {
        *s ^= *s << 13;
        *s ^= *s >> 17;
        *s ^= *s << 5;
        (*s >> 24) as u8
    };
    let mut buf = PixelBuffer::new_bgra(w, h).expect("bgra buffer");
    buf.with_bgra_mut(|data, stride| {
        for y in 0..h {
            let row = &mut data[y * stride..y * stride + w * 4];
            for px in row.as_chunks_mut::<4>().0 {
                let base_v = step(&mut base_seed);
                let alt_v = step(&mut alt_seed);
                let v = if y < alt_rows { alt_v } else { base_v };
                *px = [v, v.wrapping_mul(3), v.wrapping_mul(7), 255];
            }
        }
    });
    buf
}

fn pseudo_noise_bgra(w: usize, h: usize, seed: u32) -> PixelBuffer {
    mixed_noise_bgra(w, h, seed, seed, 0)
}

#[test]
fn metal_eac_relaxes_deadzone_quickly_on_quiet_frames() {
    let mut renderer = Renderer::new().expect("Metal renderer");
    let (eye_w, eye_h) = (1248, 1306);
    let mut enc = EacEncoder::new(&renderer, eye_w * 2, eye_h, true, false, 120.0).expect("EacEncoder");
    let noise_a = pseudo_noise_bgra(eye_w as usize, eye_h as usize, 0x1234_5678);
    let noise_b = pseudo_noise_bgra(eye_w as usize, eye_h as usize, 0x9E37_79B9);
    let params = identity_compose(eye_w, eye_h);
    enc.encode(&mut renderer, EacSource::Game { left: &noise_a, right: &noise_b, params }, true)
        .expect("noise keyframe");
    for i in 0..12 {
        let (l, r) = if i % 2 == 0 { (&noise_b, &noise_a) } else { (&noise_a, &noise_b) };
        enc.encode(&mut renderer, EacSource::Game { left: l, right: r, params }, false).expect("noise delta");
    }
    let peak_tol = enc
        .encode(&mut renderer, EacSource::Game { left: &noise_a, right: &noise_b, params }, false)
        .expect("first quiet delta")
        .bytes[5];
    assert_eq!(peak_tol, MAX_TOL, "expected sustained overload to cap deadzone at MAX_TOL");
    let mut final_tol = peak_tol;
    for _ in 0..15 {
        let out = enc
            .encode(&mut renderer, EacSource::Game { left: &noise_a, right: &noise_b, params }, false)
            .expect("quiet delta");
        final_tol = out.bytes[5];
    }
    assert!(final_tol <= peak_tol - 2, "expected 15 quiet frames to relax tol from {peak_tol} by at least 2, got {final_tol}");
}

#[test]
fn metal_eac_scales_usb3_budget_for_90hz_and_120hz() {
    let mut renderer = Renderer::new().expect("Metal renderer");
    let (eye_w, eye_h) = (800, 736);
    // Four independent seeds prevent `a ^ b == b ^ a` stereo symmetry so LZ4 sees ~820 KB deltas
    // (between the 700 KB 120 Hz budget and the 900 KB 90 Hz budget).
    let a_l = pseudo_noise_bgra(eye_w as usize, eye_h as usize, 0x1234_5678);
    let a_r = pseudo_noise_bgra(eye_w as usize, eye_h as usize, 0x9E37_79B9);
    let b_l = pseudo_noise_bgra(eye_w as usize, eye_h as usize, 0xCAFE_BABE);
    let b_r = pseudo_noise_bgra(eye_w as usize, eye_h as usize, 0xD1B5_4A35);
    let params = identity_compose(eye_w, eye_h);

    // At 90 Hz (11.1 ms frame period), 900 KB clears full 1600x736 USB 3 frames at default tol.
    let mut enc90 = EacEncoder::new(&renderer, eye_w * 2, eye_h, true, true, 90.0).expect("EacEncoder 90");
    enc90.encode(&mut renderer, EacSource::Game { left: &a_l, right: &a_r, params }, true)
        .expect("noise keyframe 90");
    for i in 0..8 {
        let (l, r) = if i % 2 == 0 { (&b_l, &b_r) } else { (&a_l, &a_r) };
        let out = enc90.encode(&mut renderer, EacSource::Game { left: l, right: r, params }, false).expect("noise delta 90");
        assert_eq!(out.bytes[5], DEFAULT_TOL, "90 Hz delta {i} raised deadzone on 1600x736 frame ({} bytes)", out.bytes.len());
    }

    // At 120 Hz (8.33 ms frame period), sustained full-screen ~820 KB bursts nudge tol gently up to MAX_TOL.
    let mut enc120 = EacEncoder::new(&renderer, eye_w * 2, eye_h, true, true, 120.0).expect("EacEncoder 120");
    enc120.encode(&mut renderer, EacSource::Game { left: &a_l, right: &a_r, params }, true)
        .expect("noise keyframe 120");
    let mut last_tol = DEFAULT_TOL;
    let mut last_len = 0usize;
    for i in 0..8 {
        let (l, r) = if i % 2 == 0 { (&b_l, &b_r) } else { (&a_l, &a_r) };
        let out = enc120.encode(&mut renderer, EacSource::Game { left: l, right: r, params }, false).expect("noise delta 120");
        last_tol = out.bytes[5];
        last_len = out.bytes.len();
    }
    assert!(
        last_tol > DEFAULT_TOL && last_tol <= MAX_TOL,
        "expected 120 Hz sustained overload to raise tol gently, got {last_tol} (last frame {last_len} bytes)"
    );
}

#[test]
fn metal_eac_ignores_brief_over_budget_bursts_and_raises_on_sustained_load() {
    let mut renderer = Renderer::new().expect("Metal renderer");
    let (eye_w, eye_h) = (1248, 1306);
    let mut enc = EacEncoder::new(&renderer, eye_w * 2, eye_h, true, false, 120.0).expect("EacEncoder");
    let noise_a = pseudo_noise_bgra(eye_w as usize, eye_h as usize, 0x1234_5678);
    let noise_b = pseudo_noise_bgra(eye_w as usize, eye_h as usize, 0x9E37_79B9);
    let params = identity_compose(eye_w, eye_h);
    enc.encode(&mut renderer, EacSource::Game { left: &noise_a, right: &noise_b, params }, true)
        .expect("noise keyframe");
    // Three over-budget frames must not raise deadzone tolerance.
    for i in 0..3 {
        let (l, r) = if i % 2 == 0 { (&noise_b, &noise_a) } else { (&noise_a, &noise_b) };
        enc.encode(&mut renderer, EacSource::Game { left: l, right: r, params }, false).expect("brief burst");
    }
    let after_three = enc.encode(&mut renderer, EacSource::Game { left: &noise_b, right: &noise_a, params }, false).expect("quiet reset");
    assert_eq!(after_three.bytes[5], DEFAULT_TOL, "three-frame burst must keep default deadzone");
    // Reset streak with a quiet identical frame, then run four consecutive over-budget frames.
    enc.encode(&mut renderer, EacSource::Game { left: &noise_b, right: &noise_a, params }, false).expect("quiet frame");
    for i in 0..4 {
        let (l, r) = if i % 2 == 0 { (&noise_a, &noise_b) } else { (&noise_b, &noise_a) };
        enc.encode(&mut renderer, EacSource::Game { left: l, right: r, params }, false).expect("sustained burst");
    }
    let after_four = enc.encode(&mut renderer, EacSource::Game { left: &noise_a, right: &noise_b, params }, false).expect("post-burst");
    assert_eq!(after_four.bytes[5], DEFAULT_TOL + RAISE_TOL_STEP, "four consecutive over-budget frames must step deadzone up");
}

#[test]
fn metal_eac_relaxes_deadzone_during_active_sub_budget_frames_with_cushion_spikes() {
    let mut renderer = Renderer::new().expect("Metal renderer");
    let (eye_w, eye_h) = (1248, 1306);
    let mut enc = EacEncoder::new(&renderer, eye_w * 2, eye_h, true, false, 120.0).expect("EacEncoder");
    let (seed_a, seed_b) = (0x1234_5678, 0x9E37_79B9);
    let noise_a = pseudo_noise_bgra(eye_w as usize, eye_h as usize, seed_a);
    let noise_b = pseudo_noise_bgra(eye_w as usize, eye_h as usize, seed_b);
    // 13 dirty 32-row bands stay inside 35%..=80% of the 700 KB budget; 20 bands land inside the
    // 80%..=100% cushion band once deadzone tolerance is raised.
    let active_l = mixed_noise_bgra(eye_w as usize, eye_h as usize, seed_a, seed_b, 416);
    let active_r = mixed_noise_bgra(eye_w as usize, eye_h as usize, seed_b, seed_a, 416);
    let cushion_l = mixed_noise_bgra(eye_w as usize, eye_h as usize, seed_a, seed_b, 640);
    let cushion_r = mixed_noise_bgra(eye_w as usize, eye_h as usize, seed_b, seed_a, 640);
    let params = identity_compose(eye_w, eye_h);
    enc.encode(&mut renderer, EacSource::Game { left: &noise_a, right: &noise_b, params }, true)
        .expect("noise keyframe");
    for i in 0..12 {
        let (l, r) = if i % 2 == 0 { (&noise_b, &noise_a) } else { (&noise_a, &noise_b) };
        enc.encode(&mut renderer, EacSource::Game { left: l, right: r, params }, false).expect("noise delta");
    }
    let peak_tol = enc
        .encode(&mut renderer, EacSource::Game { left: &noise_a, right: &noise_b, params }, false)
        .expect("baseline frame")
        .bytes[5];
    assert_eq!(peak_tol, MAX_TOL, "expected sustained overload to raise deadzone to MAX_TOL, got {peak_tol}");
    let mut saw_active = 0usize;
    let mut saw_cushion = 0usize;
    let mut final_tol = peak_tol;
    let mut sample_active_len = 0usize;
    let mut sample_cushion_len = 0usize;
    for i in 0..24 {
        let (l, r) = if i == 10 {
            (&cushion_l, &cushion_r)
        } else if i % 2 == 0 {
            (&active_l, &active_r)
        } else {
            (&noise_a, &noise_b)
        };
        let out = enc.encode(&mut renderer, EacSource::Game { left: l, right: r, params }, false).expect("active delta");
        let len = out.bytes.len();
        if i == 10 {
            sample_cushion_len = len;
        } else if i == 2 {
            sample_active_len = len;
        }
        if len * 100 >= TARGET_BYTES_ADB * 35 && len * 100 <= TARGET_BYTES_ADB * 80 {
            saw_active += 1;
        } else if len * 100 > TARGET_BYTES_ADB * 80 && len <= TARGET_BYTES_ADB {
            saw_cushion += 1;
        }
        final_tol = out.bytes[5];
    }
    assert!(saw_active >= 16, "expected >= 16 active frames, saw {saw_active} (active={sample_active_len}, cushion={sample_cushion_len})");
    assert!(saw_cushion >= 1, "expected >= 1 cushion frame, saw {saw_cushion} (active={sample_active_len}, cushion={sample_cushion_len})");
    assert!(final_tol < peak_tol, "expected active frames with one cushion frame to relax tol from {peak_tol}, got {final_tol}");
}
