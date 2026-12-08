use super::*;
use cranvr_vt::{Encoder, EncoderConfig};
use std::sync::mpsc;

fn nv12_buffer(width: u32, height: u32) -> PixelBuffer {
    let (tx, _rx) = mpsc::channel();
    let config = EncoderConfig {
        width,
        height,
        fps: 30.0,
        bitrate_bps: 8_000_000,
        full_range: true,
        strict_rate: false,
        key_every: None,
        max_qp: None,
        real_time: false,
        chroma_location: cranvr_vt::ChromaLocation::Left,
        bit_depth: cranvr_vt::BitDepth::Eight,
    };
    let encoder = Encoder::new(&config, tx).expect("encoder");
    encoder.pixel_buffer().expect("nv12 pixel buffer")
}

#[test]
fn metal_cropper_copies_1_to_1_nv12_region_bit_exactly() {
    let mut src = nv12_buffer(640, 360);
    src.with_planes_mut(|y, ys, uv, uvs| {
        for row in 0..360 {
            for col in 0..640 {
                y[row * ys + col] = ((col * 3 + row * 7) & 0xFF) as u8;
            }
        }
        for row in 0..180 {
            for col in 0..320 {
                uv[row * uvs + col * 2] = ((col * 5 + 17) & 0xFF) as u8;
                uv[row * uvs + col * 2 + 1] = ((row * 9 + 43) & 0xFF) as u8;
            }
        }
    });

    let mut dst = nv12_buffer(200, 120);
    let mut cropper = Cropper::new().expect("Metal cropper");
    cropper.crop(&src, &dst, [120, 80, 200, 120], false).expect("1:1 crop");

    dst.with_planes_mut(|y, ys, uv, uvs| {
        for row in 0..120 {
            for col in 0..200 {
                let expected = (((col + 120) * 3 + (row + 80) * 7) & 0xFF) as u8;
                assert_eq!(y[row * ys + col], expected, "Y mismatch at ({col}, {row})");
            }
        }
        for row in 0..60 {
            for col in 0..100 {
                let expected_u = (((col + 60) * 5 + 17) & 0xFF) as u8;
                let expected_v = (((row + 40) * 9 + 43) & 0xFF) as u8;
                assert_eq!(uv[row * uvs + col * 2], expected_u, "U mismatch at ({col}, {row})");
                assert_eq!(uv[row * uvs + col * 2 + 1], expected_v, "V mismatch at ({col}, {row})");
            }
        }
    });
}

#[test]
fn metal_cropper_area_averages_when_downscaling_crop() {
    let mut src = nv12_buffer(640, 360);
    src.with_planes_mut(|y, ys, uv, uvs| {
        // Fill crop region [100..500, 60..260] (400 x 200) with alternating 0 / 200 columns -> average 100.
        for row in 60..260 {
            for col in 100..500 {
                y[row * ys + col] = if col % 2 == 0 { 0 } else { 200 };
            }
        }
        for row in 30..130 {
            for col in 50..250 {
                uv[row * uvs + col * 2] = 80;
                uv[row * uvs + col * 2 + 1] = 180;
            }
        }
    });

    // 2x downscale: 400x200 -> 200x100.
    let mut dst = nv12_buffer(200, 100);
    let mut cropper = Cropper::new().expect("Metal cropper");
    cropper.crop(&src, &dst, [100, 60, 400, 200], false).expect("scaled crop");

    dst.with_planes_mut(|y, ys, uv, uvs| {
        for row in 0..100 {
            for col in 0..200 {
                assert!((i32::from(y[row * ys + col]) - 100).abs() <= 1, "Y at ({col},{row}) = {}", y[row * ys + col]);
            }
        }
        for row in 0..50 {
            for col in 0..100 {
                assert!((i32::from(uv[row * uvs + col * 2]) - 80).abs() <= 1);
                assert!((i32::from(uv[row * uvs + col * 2 + 1]) - 180).abs() <= 1);
            }
        }
    });
}
