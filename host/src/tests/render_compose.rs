//! Metal GPU tests for direct 1:1 compose, affine non-foveated compose, pipelined two-slice
//! commits and CoreVideo texture cache reuse without exhausting the encoder pixel buffer pool.

use super::*;
use cranvr_vt::{Encoder, EncoderConfig, KEY_EVERY};
use std::{collections::HashSet, sync::mpsc};

fn test_encoder(width: u32, height: u32, full_range: bool) -> Encoder {
    let (tx, _rx) = mpsc::channel();
    let config = EncoderConfig {
        width,
        height,
        fps: 120.0,
        bitrate_bps: 20_000_000,
        full_range,
        strict_rate: false,
        key_every: Some(KEY_EVERY),
        max_qp: None,
        real_time: true,
        chroma_location: cranvr_vt::ChromaLocation::Center,
        bit_depth: cranvr_vt::BitDepth::Eight,
    };
    Encoder::new(&config, tx).expect("encoder")
}

fn gradient_bgra(w: usize, h: usize, seed: u8) -> PixelBuffer {
    let mut buf = PixelBuffer::new_bgra(w, h).expect("bgra buffer");
    buf.with_bgra_mut(|data, stride| {
        for y in 0..h {
            for x in 0..w {
                let r = ((x.wrapping_mul(5) + y.wrapping_mul(3) + usize::from(seed)) & 0xff) as u8;
                let g = ((x.wrapping_mul(7) + y.wrapping_mul(11) + usize::from(seed) * 2) & 0xff) as u8;
                let b = ((x.wrapping_mul(13) + y.wrapping_mul(17) + usize::from(seed) * 3) & 0xff) as u8;
                let base = y * stride + x * 4;
                data[base..base + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
    });
    buf
}

fn gray_ramp_bgra(w: usize, h: usize) -> PixelBuffer {
    let mut buf = PixelBuffer::new_bgra(w, h).expect("bgra buffer");
    buf.with_bgra_mut(|data, stride| {
        for y in 0..h {
            for x in 0..w {
                let v = ((x / 2) & 0xff) as u8;
                let base = y * stride + x * 4;
                data[base..base + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
    });
    buf
}

fn ref_bt709_y(rgb: [u8; 3], full_range: bool) -> u8 {
    let r = f32::from(rgb[0]) / 255.0;
    let g = f32::from(rgb[1]) / 255.0;
    let b = f32::from(rgb[2]) / 255.0;
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let out = if full_range { y } else { (16.0 + 219.0 * y) / 255.0 };
    (out.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn ref_bt709_uv(block: [[u8; 3]; 4], full_range: bool) -> [u8; 2] {
    let mut avg = [0.0f32; 3];
    for px in block {
        avg[0] += f32::from(px[0]) / (255.0 * 4.0);
        avg[1] += f32::from(px[1]) / (255.0 * 4.0);
        avg[2] += f32::from(px[2]) / (255.0 * 4.0);
    }
    let y = 0.2126 * avg[0] + 0.7152 * avg[1] + 0.0722 * avg[2];
    let cb = (avg[2] - y) / 1.8556;
    let cr = (avg[0] - y) / 1.5748;
    let (cb, cr) = if full_range {
        (cb + 0.5, cr + 0.5)
    } else {
        ((cb * 224.0 + 128.0) / 255.0, (cr * 224.0 + 128.0) / 255.0)
    };
    [
        (cb.clamp(0.0, 1.0) * 255.0).round() as u8,
        (cr.clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

fn dump_nv12(buf: &PixelBuffer) -> (Vec<u8>, Vec<u8>) {
    let (w, h) = (buf.width(), buf.height());
    buf.with_planes(|y, ys, uv, uvs| {
        let mut y_out = Vec::with_capacity(w * h);
        for row in 0..h {
            y_out.extend_from_slice(&y[row * ys..row * ys + w]);
        }
        let mut uv_out = Vec::with_capacity(w * (h / 2));
        for row in 0..h / 2 {
            uv_out.extend_from_slice(&uv[row * uvs..row * uvs + w]);
        }
        (y_out, uv_out)
    })
    .expect("readable NV12 buffer")
}

fn smooth_gradient_bgra(w: usize, h: usize, seed: u8) -> PixelBuffer {
    let mut buf = PixelBuffer::new_bgra(w, h).expect("bgra buffer");
    buf.with_bgra_mut(|data, stride| {
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 200 / w.max(1)) + usize::from(seed) / 5).min(255) as u8;
                let g = ((y * 200 / h.max(1)) + usize::from(seed) / 6).min(255) as u8;
                let b = (((x + y) * 180 / (w + h).max(1)) + 20).min(255) as u8;
                let base = y * stride + x * 4;
                data[base..base + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
    });
    buf
}

fn srgb_to_linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn decode_bt709_bilinear_psnr(src: &[[u8; 3]], y_out: &[u8], uv_out: &[u8], w: usize, h: usize, full_range: bool) -> (f64, f64, f64) {
    let (cw, ch) = (w / 2, h / 2);
    let unpack_y = |b: u8| {
        let v = f64::from(b) / 255.0;
        if full_range { v } else { ((f64::from(b) - 16.0) / 219.0).clamp(0.0, 1.0) }
    };
    let unpack_c = |b: u8| {
        if full_range { f64::from(b) / 255.0 - 0.5 } else { (f64::from(b) - 128.0) / 224.0 }
    };
    let (mut lin_err, mut srgb_err, mut lum_err) = (0.0, 0.0, 0.0);
    for y in 0..h {
        let fcy = (y as f64 - 0.5) * 0.5;
        let cy0 = fcy.floor().max(0.0) as usize;
        let wy = if fcy < 0.0 { 0.0 } else { fcy - cy0 as f64 };
        let cy1 = (cy0 + 1).min(ch - 1);
        for x in 0..w {
            let fcx = (x as f64 - 0.5) * 0.5;
            let cx0 = fcx.floor().max(0.0) as usize;
            let wx = if fcx < 0.0 { 0.0 } else { fcx - cx0 as f64 };
            let cx1 = (cx0 + 1).min(cw - 1);
            let sample_c = |off: usize| {
                let c00 = unpack_c(uv_out[(cy0 * cw + cx0) * 2 + off]);
                let c10 = unpack_c(uv_out[(cy0 * cw + cx1) * 2 + off]);
                let c01 = unpack_c(uv_out[(cy1 * cw + cx0) * 2 + off]);
                let c11 = unpack_c(uv_out[(cy1 * cw + cx1) * 2 + off]);
                (1.0 - wy) * ((1.0 - wx) * c00 + wx * c10) + wy * ((1.0 - wx) * c01 + wx * c11)
            };
            let yv = unpack_y(y_out[y * w + x]);
            let cb = sample_c(0);
            let cr = sample_c(1);
            let r = (yv + 1.5748 * cr).clamp(0.0, 1.0);
            let b = (yv + 1.8556 * cb).clamp(0.0, 1.0);
            let g = (yv - 0.187324 * cb - 0.468124 * cr).clamp(0.0, 1.0);
            let gt = src[y * w + x];
            let (gr, gg, gb) = (f64::from(gt[0]) / 255.0, f64::from(gt[1]) / 255.0, f64::from(gt[2]) / 255.0);
            srgb_err += (r - gr).powi(2) + (g - gg).powi(2) + (b - gb).powi(2);
            let (lr, lg, lb) = (srgb_to_linear(r), srgb_to_linear(g), srgb_to_linear(b));
            let (glr, glg, glb) = (srgb_to_linear(gr), srgb_to_linear(gg), srgb_to_linear(gb));
            lin_err += (lr - glr).powi(2) + (lg - glg).powi(2) + (lb - glb).powi(2);
            let dl = (0.2126 * lr + 0.7152 * lg + 0.0722 * lb) - (0.2126 * glr + 0.7152 * glg + 0.0722 * glb);
            lum_err += dl * dl;
        }
    }
    let n = (w * h) as f64;
    let psnr = |m: f64| -10.0 * m.max(1e-12).log10();
    (psnr(lin_err / (3.0 * n)), psnr(srgb_err / (3.0 * n)), psnr(lum_err / n))
}

#[test]
fn direct_copy_compose_matches_bt709_reference_for_full_and_video_range() {
    let (eye_w, eye_h) = (128usize, 64usize);
    let left = smooth_gradient_bgra(eye_w, eye_h, 17);
    let right = smooth_gradient_bgra(eye_w, eye_h, 113);
    let mut renderer = Renderer::new().expect("renderer");

    for full_range in [true, false] {
        let encoder = test_encoder((eye_w * 2) as u32, eye_h as u32, full_range);
        let out = encoder.pixel_buffer().expect("out");
        let params = ComposeParams {
            fov: [[-1.1, 0.8, 0.9, -1.2], [-0.8, 1.1, 0.9, -1.2]],
            // Simulate float tan/atan round-trip noise under the identity threshold.
            src_fov: [[-1.100_002, 0.800_001, 0.9, -1.2], [-0.8, 1.1, 0.900_002, -1.2]],
            src_rect: [[0.0, 0.0, 1.0, 1.0]; 2],
            eye_w: eye_w as u32,
            eye_h: eye_h as u32,
            full_range: u32::from(full_range),
            ..Default::default()
        };
        assert!(can_direct_copy(&out, &left, &right, &params));
        renderer.compose(&out, &left, &right, &params).expect("compose");

        let (y_out, uv_out) = dump_nv12(&out);
        let read_eye = |buf: &PixelBuffer, x: usize, y: usize| -> [u8; 3] {
            buf.with_pixels(|data, stride| {
                let p = y * stride + x * 4;
                [data[p + 2], data[p + 1], data[p]]
            })
            .expect("bgra readable")
        };
        let mut max_y_err = 0i32;
        let mut max_uv_err = 0i32;
        for gy in 0..eye_h / 2 {
            for gx in 0..eye_w {
                let right_half = gx * 2 >= eye_w;
                let src = if right_half { &right } else { &left };
                let sx = gx * 2 - if right_half { eye_w } else { 0 };
                let sy = gy * 2;
                let block = [
                    read_eye(src, sx, sy),
                    read_eye(src, sx + 1, sy),
                    read_eye(src, sx, sy + 1),
                    read_eye(src, sx + 1, sy + 1),
                ];
                let coords = [(gx * 2, sy), (gx * 2 + 1, sy), (gx * 2, sy + 1), (gx * 2 + 1, sy + 1)];
                for (&rgb, (ox, oy)) in block.iter().zip(coords) {
                    let actual = y_out[oy * (eye_w * 2) + ox];
                    let expected = ref_bt709_y(rgb, full_range);
                    max_y_err = max_y_err.max((i32::from(actual) - i32::from(expected)).abs());
                }
                let expected_uv = ref_bt709_uv(block, full_range);
                let uv_idx = gy * (eye_w * 2) + gx * 2;
                max_uv_err = max_uv_err
                    .max((i32::from(uv_out[uv_idx]) - i32::from(expected_uv[0])).abs())
                    .max((i32::from(uv_out[uv_idx + 1]) - i32::from(expected_uv[1])).abs());
            }
        }
        assert!(max_y_err <= 1, "full_range={full_range} max_y_err={max_y_err}");
        assert!(max_uv_err <= 1, "full_range={full_range} max_uv_err={max_uv_err}");
    }
}

#[test]
fn direct_copy_keeps_all_neutral_gray_levels_centered() {
    let (eye_w, eye_h) = (512usize, 8usize);
    let ramp = gray_ramp_bgra(eye_w, eye_h);
    let encoder = test_encoder((eye_w * 2) as u32, eye_h as u32, true);
    let out = encoder.pixel_buffer().expect("out");
    let params = ComposeParams {
        fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
        src_fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
        src_rect: [[0.0, 0.0, 1.0, 1.0]; 2],
        eye_w: eye_w as u32,
        eye_h: eye_h as u32,
        full_range: 1,
        ..Default::default()
    };
    let mut renderer = Renderer::new().expect("renderer");
    renderer.compose(&out, &ramp, &ramp, &params).expect("compose");
    let (_, uv_out) = dump_nv12(&out);
    for (i, &c) in uv_out.iter().enumerate() {
        assert!((i32::from(c) - 128).abs() <= 1, "neutral gray chroma byte {i} drifted to {c}");
    }

    // High-contrast black and white checkerboard also stays strictly neutral.
    let mut checker = PixelBuffer::new_bgra(eye_w, eye_h).expect("checker");
    checker.with_bgra_mut(|data, stride| {
        for y in 0..eye_h {
            for x in 0..eye_w {
                let v = if (x ^ y) & 1 == 0 { 0 } else { 255 };
                let base = y * stride + x * 4;
                data[base..base + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
    });
    renderer.compose(&out, &checker, &checker, &params).expect("compose checker");
    let (_, checker_uv) = dump_nv12(&out);
    for (i, &c) in checker_uv.iter().enumerate() {
        assert!((i32::from(c) - 128).abs() <= 1, "checkerboard chroma byte {i} drifted to {c}");
    }
}

#[test]
fn direct_copy_sharp_yuv_improves_saturated_color_edges() {
    let (eye_w, eye_h) = (128usize, 64usize);
    let mut eye = PixelBuffer::new_bgra(eye_w, eye_h).expect("eye");
    let mut stereo_rgb = vec![[0u8; 3]; eye_w * 2 * eye_h];
    eye.with_bgra_mut(|data, stride| {
        for y in 0..eye_h {
            for x in 0..eye_w {
                let rgb = if y < 22 {
                    // Thin saturated red and blue vertical bars on dark background.
                    match x % 8 {
                        1 => [250, 12, 14],
                        5 => [10, 48, 252],
                        _ => [6, 6, 10],
                    }
                } else if y < 44 {
                    // Red strokes on bright green background.
                    if x % 4 == 0 { [248, 8, 8] } else { [8, 210, 12] }
                } else {
                    // Bright cyan glow stripes on dark purple.
                    if (x + y) % 6 < 2 { [8, 245, 252] } else { [48, 4, 76] }
                };
                let p = y * stride + x * 4;
                data[p..p + 4].copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
                stereo_rgb[y * (eye_w * 2) + x] = rgb;
                stereo_rgb[y * (eye_w * 2) + eye_w + x] = rgb;
            }
        }
    });
    let mut renderer = Renderer::new().expect("renderer");
    for full_range in [true, false] {
        let encoder = test_encoder((eye_w * 2) as u32, eye_h as u32, full_range);
        let out = encoder.pixel_buffer().expect("out");
        let params = ComposeParams {
            fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
            src_fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
            src_rect: [[0.0, 0.0, 1.0, 1.0]; 2],
            eye_w: eye_w as u32,
            eye_h: eye_h as u32,
            full_range: u32::from(full_range),
            ..Default::default()
        };
        renderer.compose(&out, &eye, &eye, &params).expect("compose");
        let (y_sharp, uv_sharp) = dump_nv12(&out);

        let w = eye_w * 2;
        let mut y_naive = vec![0u8; w * eye_h];
        let mut uv_naive = vec![0u8; w * (eye_h / 2)];
        for by in (0..eye_h).step_by(2) {
            for bx in (0..w).step_by(2) {
                let block = [
                    stereo_rgb[by * w + bx],
                    stereo_rgb[by * w + bx + 1],
                    stereo_rgb[(by + 1) * w + bx],
                    stereo_rgb[(by + 1) * w + bx + 1],
                ];
                y_naive[by * w + bx] = ref_bt709_y(block[0], full_range);
                y_naive[by * w + bx + 1] = ref_bt709_y(block[1], full_range);
                y_naive[(by + 1) * w + bx] = ref_bt709_y(block[2], full_range);
                y_naive[(by + 1) * w + bx + 1] = ref_bt709_y(block[3], full_range);
                let uv = ref_bt709_uv(block, full_range);
                uv_naive[(by / 2) * w + bx] = uv[0];
                uv_naive[(by / 2) * w + bx + 1] = uv[1];
            }
        }

        let (lin_s, srgb_s, lum_s) = decode_bt709_bilinear_psnr(&stereo_rgb, &y_sharp, &uv_sharp, w, eye_h, full_range);
        let (lin_n, srgb_n, lum_n) = decode_bt709_bilinear_psnr(&stereo_rgb, &y_naive, &uv_naive, w, eye_h, full_range);
        assert!(lin_s > lin_n + 1.0, "full_range={full_range} linRGB {lin_s:.2} vs {lin_n:.2}");
        assert!(srgb_s > srgb_n, "full_range={full_range} sRGB {srgb_s:.2} vs {srgb_n:.2}");
        assert!(lum_s > lum_n + 4.0, "full_range={full_range} linLum {lum_s:.2} vs {lum_n:.2}");
    }
}

#[test]
fn direct_copy_writes_10bit_main10_planes_and_encodes() {
    let (eye_w, eye_h) = (128usize, 64usize);
    let left = smooth_gradient_bgra(eye_w, eye_h, 23);
    let right = smooth_gradient_bgra(eye_w, eye_h, 91);
    let mut renderer = Renderer::new().expect("renderer");

    for full_range in [true, false] {
        let (tx, rx) = mpsc::channel();
        let config = EncoderConfig {
            width: (eye_w * 2) as u32,
            height: eye_h as u32,
            fps: 120.0,
            bitrate_bps: 20_000_000,
            full_range,
            strict_rate: false,
            key_every: Some(KEY_EVERY),
            max_qp: None,
            real_time: true,
            chroma_location: cranvr_vt::ChromaLocation::Center,
            bit_depth: cranvr_vt::BitDepth::Ten,
        };
        let encoder = Encoder::new(&config, tx).expect("10-bit encoder");
        let out = encoder.pixel_buffer().expect("10-bit out");
        assert!(out.is_10bit());
        let params = ComposeParams {
            fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
            src_fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
            src_rect: [[0.0, 0.0, 1.0, 1.0]; 2],
            eye_w: eye_w as u32,
            eye_h: eye_h as u32,
            full_range: u32::from(full_range),
            ..Default::default()
        };
        renderer.compose(&out, &left, &right, &params).expect("10-bit compose");

        let max_y_err = out
            .with_planes(|y_plane, ys, _, _| {
                let mut worst = 0i32;
                left.with_pixels(|data, stride| {
                    for y in 0..eye_h {
                        for x in 0..eye_w {
                            let p = y * stride + x * 4;
                            let rgb = [data[p + 2], data[p + 1], data[p]];
                            let expected = i32::from(ref_bt709_y(rgb, full_range));
                            let off = y * ys + x * 2;
                            let actual = i32::from((u16::from_le_bytes([y_plane[off], y_plane[off + 1]]) as f32 / 65535.0 * 255.0).round() as u8);
                            worst = worst.max((actual - expected).abs());
                        }
                    }
                });
                worst
            })
            .expect("readable 10-bit buffer");
        assert!(max_y_err <= 1, "10-bit full_range={full_range} max_y_err={max_y_err}");

        encoder.encode(&out, std::time::Duration::ZERO, 1, true).expect("10-bit encode");
        drop(encoder);
        let frame = rx.recv().expect("10-bit encoded frame");
        assert!(frame.config_nals.is_some() && !frame.data.is_empty());
    }
}

#[test]
fn pipelined_two_slice_compose_matches_stereo_and_masks_out_of_bounds_fov() {
    let (eye_w, eye_h) = (128usize, 64usize);
    let left = gradient_bgra(eye_w, eye_h, 5);
    let right = gradient_bgra(eye_w, eye_h, 99);
    let mut renderer = Renderer::new().expect("renderer");

    for (label, src_fov) in [
        ("identity", [[-1.0, 1.0, 1.0, -1.0]; 2]),
        // Narrower source FOV than stream FOV leaves black borders where src < 0 or src > 1.
        ("narrow_remap", [[-0.5, 0.5, 0.5, -0.5]; 2]),
    ] {
        let stereo_enc = test_encoder((eye_w * 2) as u32, eye_h as u32, true);
        let slice_enc = test_encoder(eye_w as u32, eye_h as u32, true);
        let stereo_out = stereo_enc.pixel_buffer().expect("stereo");
        let left_out = slice_enc.pixel_buffer().expect("left");
        let right_out = slice_enc.pixel_buffer().expect("right");
        let base = ComposeParams {
            fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
            src_fov,
            src_rect: [[0.0, 0.0, 1.0, 1.0]; 2],
            eye_w: eye_w as u32,
            eye_h: eye_h as u32,
            full_range: 1,
            ..Default::default()
        };
        renderer.compose(&stereo_out, &left, &right, &base).expect("stereo compose");

        let p0 = ComposeParams { eye_offset: 0, ..base };
        let p1 = ComposeParams { eye_offset: 1, ..base };
        let d0 = renderer.begin_compose(&left_out, &left, &right, &p0).expect("begin slice 0");
        let d1 = renderer.begin_compose(&right_out, &left, &right, &p1).expect("begin slice 1");
        renderer.finish(d0).expect("finish slice 0");
        renderer.finish(d1).expect("finish slice 1");

        let (sy, suv) = dump_nv12(&stereo_out);
        let (ly, luv) = dump_nv12(&left_out);
        let (ry, ruv) = dump_nv12(&right_out);
        for row in 0..eye_h {
            assert_eq!(&ly[row * eye_w..(row + 1) * eye_w], &sy[row * eye_w * 2..row * eye_w * 2 + eye_w], "{label} left Y row {row}");
            assert_eq!(&ry[row * eye_w..(row + 1) * eye_w], &sy[row * eye_w * 2 + eye_w..(row + 1) * eye_w * 2], "{label} right Y row {row}");
        }
        for row in 0..eye_h / 2 {
            assert_eq!(&luv[row * eye_w..(row + 1) * eye_w], &suv[row * eye_w * 2..row * eye_w * 2 + eye_w], "{label} left UV row {row}");
            assert_eq!(&ruv[row * eye_w..(row + 1) * eye_w], &suv[row * eye_w * 2 + eye_w..(row + 1) * eye_w * 2], "{label} right UV row {row}");
        }
        if label == "narrow_remap" {
            // Top-left corner lies outside the narrower source FOV and must stay black (Y=0, UV=128).
            assert_eq!(ly[0], 0);
            assert_eq!(ry[0], 0);
            assert_eq!(&luv[0..2], &[128, 128]);
        }
    }
}

#[test]
fn reusing_texture_cache_keeps_encoder_pixel_buffer_pool_bounded() {
    let (eye_w, eye_h) = (256usize, 256usize);
    let left = gradient_bgra(eye_w, eye_h, 1);
    let right = gradient_bgra(eye_w, eye_h, 2);
    let encoder = test_encoder((eye_w * 2) as u32, eye_h as u32, true);
    let mut renderer = Renderer::new().expect("renderer");
    let params = ComposeParams {
        fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
        src_fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
        src_rect: [[0.0, 0.0, 1.0, 1.0]; 2],
        eye_w: eye_w as u32,
        eye_h: eye_h as u32,
        full_range: 1,
        ..Default::default()
    };
    let mut seen_surfaces = HashSet::new();
    for _ in 0..120 {
        let out = encoder.pixel_buffer().expect("out");
        seen_surfaces.insert(out.iosurface_id().expect("iosurface id"));
        renderer.compose(&out, &left, &right, &params).expect("compose");
    }
    renderer.flush_texture_cache();
    assert!(
        seen_surfaces.len() <= 8,
        "CVMetalTextureCache pinned pooled buffers: pool allocated {} distinct IOSurfaces across 120 sequential frames",
        seen_surfaces.len()
    );
}

fn assert_nv12_vertical_mirror(normal: &cranvr_vt::PixelBuffer, flipped: &cranvr_vt::PixelBuffer, w: usize, h: usize) {
    normal.with_planes(|ny, nys, nuv, nuvs| {
        flipped.with_planes(|fy, fys, fuv, fuvs| {
            for r in 0..h {
                assert_eq!(
                    &fy[r * fys..r * fys + w],
                    &ny[(h - 1 - r) * nys..(h - 1 - r) * nys + w],
                    "luma row {r} mismatch"
                );
            }
            for r in 0..h / 2 {
                assert_eq!(
                    &fuv[r * fuvs..r * fuvs + w],
                    &nuv[(h / 2 - 1 - r) * nuvs..(h / 2 - 1 - r) * nuvs + w],
                    "chroma row {r} mismatch"
                );
            }
        });
    });
}

#[test]
fn compose_and_pattern_flip_y_mirror_nv12_rows() {
    let (eye_w, eye_h) = (128usize, 96usize);
    let left = gradient_bgra(eye_w, eye_h, 3);
    let right = gradient_bgra(eye_w, eye_h, 7);
    let encoder = test_encoder((eye_w * 2) as u32, eye_h as u32, true);
    let mut renderer = Renderer::new().expect("renderer");

    // 1:1 compose_copy path
    let copy_base = ComposeParams {
        fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
        src_fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
        src_rect: [[0.0, 0.0, 1.0, 1.0]; 2],
        eye_w: eye_w as u32,
        eye_h: eye_h as u32,
        full_range: 1,
        ..Default::default()
    };
    let a = encoder.pixel_buffer().expect("a");
    let b = encoder.pixel_buffer().expect("b");
    renderer.compose(&a, &left, &right, &copy_base).expect("compose copy");
    renderer.compose(&b, &left, &right, &ComposeParams { flip_y: 1, ..copy_base }).expect("compose copy flip");
    assert_nv12_vertical_mirror(&a, &b, eye_w * 2, eye_h);

    // Linear sampled compose path (different FOV)
    let lin_base = ComposeParams {
        fov: [[-0.8, 0.8, 0.8, -0.8]; 2],
        ..copy_base
    };
    renderer.compose(&a, &left, &right, &lin_base).expect("compose linear");
    renderer.compose(&b, &left, &right, &ComposeParams { flip_y: 1, ..lin_base }).expect("compose linear flip");
    assert_nv12_vertical_mirror(&a, &b, eye_w * 2, eye_h);

    // Pattern scene kernel
    let pat_base = Params {
        fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
        head_q: [0.0, 0.0, 0.0, 1.0],
        head_p: [0.0, 1.5, 0.0, 0.0],
        eye_q: [[0.0, 0.0, 0.0, 1.0]; 2],
        eye_w: eye_w as u32,
        eye_h: eye_h as u32,
        full_range: 1,
        ..Default::default()
    };
    renderer.render(&a, &pat_base).expect("pattern");
    renderer.render(&b, &Params { flip_y: 1, ..pat_base }).expect("pattern flip");
    assert_nv12_vertical_mirror(&a, &b, eye_w * 2, eye_h);
}

#[test]
fn foveated_compose_keeps_uniform_dark_field_seamless() {
    use cranvr_common::foveation::{Foveation, FoveationLevel};
    let (src_w, src_h) = (256usize, 256usize);
    let fill = |r: u8, g: u8, b: u8| {
        let mut buf = PixelBuffer::new_bgra(src_w, src_h).expect("src buffer");
        buf.with_bgra_mut(|data, stride| {
            for y in 0..src_h {
                for x in 0..src_w {
                    data[y * stride + x * 4..y * stride + x * 4 + 4].copy_from_slice(&[b, g, r, 255]);
                }
            }
        });
        buf
    };
    let eye = [1680u32, 1760];
    let fov_l = [-54f32.to_radians().tan(), 40f32.to_radians().tan(), 44f32.to_radians().tan(), -55f32.to_radians().tan()];
    let fov_r = [-fov_l[1], -fov_l[0], fov_l[2], fov_l[3]];
    let config = FoveationLevel::High.config().unwrap().centered(fov_l);
    let foveation = Foveation::new(eye, &config);
    let [enc_w, enc_h] = foveation.optimized;
    let left = fill(4, 13, 21);
    let right = fill(4, 13, 21);
    let encoder = test_encoder(enc_w * 2, enc_h, true);
    let mut renderer = Renderer::new().expect("renderer");
    let mut params = ComposeParams {
        fov: [fov_l, fov_r],
        src_fov: [fov_l, fov_r],
        src_rect: [[0.0, 0.0, 1.0, 1.0]; 2],
        eye_w: enc_w,
        eye_h: enc_h,
        full_range: 1,
        ..Default::default()
    };
    params.set_foveation(Some(&foveation));
    let out = encoder.pixel_buffer().expect("nv12 buffer");
    renderer.compose(&out, &left, &right, &params).expect("foveated compose");
    out.with_planes(|y_plane, y_stride, uv_plane, uv_stride| {
        let (cx, cy) = (enc_w as usize / 2, enc_h as usize / 2);
        let ref_y = y_plane[cy * y_stride + cx];
        let ref_u = uv_plane[(cy / 2) * uv_stride + (cx / 2) * 2];
        let ref_v = uv_plane[(cy / 2) * uv_stride + (cx / 2) * 2 + 1];
        // Sample safely inside the active (unpadded) encoded eye rect so center (1-tap) and
        // compressed edge (multi-tap linear average) regions are both checked.
        let active_w = (foveation.eye_size_ratio[0] * enc_w as f32).floor() as usize - 4;
        let active_h = (foveation.eye_size_ratio[1] * enc_h as f32).floor() as usize - 4;
        for y in 4..active_h {
            for x in 4..active_w {
                let got_y = y_plane[y * y_stride + x];
                assert_eq!(got_y, ref_y, "dark luma step at ({x},{y}): {got_y} vs center {ref_y}");
            }
        }
        for y in 2..(active_h / 2) {
            for x in 2..(active_w / 2) {
                let got_u = uv_plane[y * uv_stride + x * 2];
                let got_v = uv_plane[y * uv_stride + x * 2 + 1];
                assert!(got_u.abs_diff(ref_u) <= 1 && got_v.abs_diff(ref_v) <= 1, "dark chroma step at ({x},{y}): ({got_u},{got_v}) vs ({ref_u},{ref_v})");
            }
        }
    });
}
