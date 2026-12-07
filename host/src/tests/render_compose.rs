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

#[test]
fn direct_copy_compose_matches_bt709_reference_for_full_and_video_range() {
    let (eye_w, eye_h) = (128usize, 64usize);
    let left = gradient_bgra(eye_w, eye_h, 17);
    let right = gradient_bgra(eye_w, eye_h, 113);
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
