//! Real Metal GPU tests for skybox override rendering:
//! - Six-face cubemap sampled in all six head orientations (Front, Back, Left, Right, Top, Bottom)
//!   plus foveation and off-center rays;
//! - Mono and stereo equirectangular skybox rendering.

use super::*;
use cranvr_common::foveation::FoveationConfig;
use cranvr_vt::{Encoder, EncoderConfig, KEY_EVERY};
use glam::Quat;
use std::sync::mpsc;

fn solid_bgra(w: usize, h: usize, bgra: [u8; 4]) -> PixelBuffer {
    let mut b = PixelBuffer::new_bgra(w, h).expect("bgra buffer");
    b.with_bgra_mut(|data, stride| {
        for row in 0..h {
            for x in 0..w {
                data[row * stride + x * 4..row * stride + x * 4 + 4].copy_from_slice(&bgra);
            }
        }
    });
    b
}

fn skybox_params(eye_w: u32, eye_h: u32, head_q: Quat) -> Params {
    Params {
        fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
        head_q: head_q.to_array(),
        head_p: [0.0, 1.6, 0.0, 0.0],
        eye_q: [[0.0, 0.0, 0.0, 1.0]; 2],
        eye_p: [[-0.032, 0.0, 0.0, 0.0], [0.032, 0.0, 0.0, 0.0]],
        eye_w,
        eye_h,
        full_range: 1,
        ..Default::default()
    }
}

/// Converts a single full-range BT.709 NV12 pixel at `(x, y)` back to 0..=255 RGB.
fn sample_nv12_rgb(buffer: &PixelBuffer, x: usize, y_pos: usize) -> [u8; 3] {
    buffer
        .with_planes(|y_plane, ys, uv_plane, uvs| {
            let y = f32::from(y_plane[y_pos * ys + x]) / 255.0;
            let cb = f32::from(uv_plane[(y_pos / 2) * uvs + (x / 2) * 2]) / 255.0 - 0.5;
            let cr = f32::from(uv_plane[(y_pos / 2) * uvs + (x / 2) * 2 + 1]) / 255.0 - 0.5;
            let r = (y + 1.5748 * cr).clamp(0.0, 1.0);
            let g = (y - 0.468_124_27 * cr - 0.187_324_27 * cb).clamp(0.0, 1.0);
            let b = (y + 1.8556 * cb).clamp(0.0, 1.0);
            [(r * 255.0).round() as u8, (g * 255.0).round() as u8, (b * 255.0).round() as u8]
        })
        .expect("readable NV12 buffer")
}

fn assert_near_rgb(actual: [u8; 3], expected: [u8; 3], label: &str) {
    for (c, (&a, &e)) in actual.iter().zip(expected.iter()).enumerate() {
        assert!(
            (i32::from(a) - i32::from(e)).abs() <= 16,
            "{label}: channel {c} actual {actual:?}, expected {expected:?}"
        );
    }
}

#[test]
fn cubemap_skybox_renders_each_openvr_face_in_its_world_direction() {
    let (eye_w, eye_h) = (256u32, 256u32);
    let (tx, _rx) = mpsc::channel();
    let config = EncoderConfig {
        width: eye_w * 2,
        height: eye_h,
        fps: 90.0,
        bitrate_bps: 10_000_000,
        full_range: true,
        strict_rate: false,
        key_every: Some(KEY_EVERY),
        max_qp: None,
        real_time: true,
        chroma_location: cranvr_vt::ChromaLocation::Center,
        bit_depth: cranvr_vt::BitDepth::Eight,
    };
    let encoder = Encoder::new(&config, tx).expect("encoder");
    let buffer = encoder.pixel_buffer().expect("buffer");

    // OpenVR order: [0] Front (-Z) green, [1] Back (+Z) red, [2] Left (-X) cyan,
    //               [3] Right (+X) magenta, [4] Top (+Y) blue, [5] Bottom (-Y) yellow.
    // Buffers are BGRA.
    let faces = [
        solid_bgra(64, 64, [20, 220, 20, 255]),   // Front: RGB(20, 220, 20)
        solid_bgra(64, 64, [20, 20, 220, 255]),   // Back:  RGB(220, 20, 20)
        solid_bgra(64, 64, [220, 220, 20, 255]),  // Left:  RGB(20, 220, 220)
        solid_bgra(64, 64, [220, 20, 220, 255]),  // Right: RGB(220, 20, 220)
        solid_bgra(64, 64, [220, 20, 20, 255]),   // Top:   RGB(20, 20, 220)
        solid_bgra(64, 64, [20, 220, 220, 255]),  // Bottom:RGB(220, 220, 20)
    ];

    let mut renderer = Renderer::new().expect("renderer");
    assert!(!renderer.has_skybox());
    renderer.set_skybox(SkyboxLayout::Cube, &faces).expect("upload cube skybox");
    assert!(renderer.has_skybox());

    let cases: [(&str, Quat, [u8; 3]); 6] = [
        ("Front (-Z)", Quat::IDENTITY, [20, 220, 20]),
        ("Back (+Z)", Quat::from_rotation_y(std::f32::consts::PI), [220, 20, 20]),
        ("Left (-X)", Quat::from_rotation_y(std::f32::consts::FRAC_PI_2), [20, 220, 220]),
        ("Right (+X)", Quat::from_rotation_y(-std::f32::consts::FRAC_PI_2), [220, 20, 220]),
        ("Top (+Y)", Quat::from_rotation_x(std::f32::consts::FRAC_PI_2), [20, 20, 220]),
        ("Bottom (-Y)", Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2), [220, 220, 20]),
    ];

    for (label, head_q, expected_rgb) in cases {
        let params = skybox_params(eye_w, eye_h, head_q);
        renderer.render_skybox(&buffer, &params).expect(label);
        for eye in 0..2 {
            let cx = eye * eye_w as usize + eye_w as usize / 2;
            let cy = eye_h as usize / 2;
            assert_near_rgb(sample_nv12_rgb(&buffer, cx, cy), expected_rgb, &format!("{label} eye {eye}"));
        }
    }

    // With foveation enabled and identity pose, wide FOV edges still hit Left and Right faces.
    let f = Foveation::new([512, 512], &FoveationConfig::default());
    let f_config = EncoderConfig { width: f.optimized[0] * 2, height: f.optimized[1], ..config };
    let f_encoder = Encoder::new(&f_config, mpsc::channel().0).expect("foveated encoder");
    let f_buf = f_encoder.pixel_buffer().expect("foveated buffer");
    let mut f_params = skybox_params(f.optimized[0], f.optimized[1], Quat::IDENTITY);
    f_params.fov = [[-1.5, 1.5, 1.5, -1.5]; 2];
    f_params.set_foveation(Some(&f));
    renderer.render_skybox(&f_buf, &f_params).expect("foveated cube render");
    let ow = f.optimized[0] as usize;
    let oh = f.optimized[1] as usize;
    assert_near_rgb(sample_nv12_rgb(&f_buf, ow / 2, oh / 2), [20, 220, 20], "foveated center Front");
    assert_near_rgb(sample_nv12_rgb(&f_buf, 4, oh / 2), [20, 220, 220], "foveated left edge Left");
    assert_near_rgb(sample_nv12_rgb(&f_buf, ow - 4, oh / 2), [220, 20, 220], "foveated right edge Right");
    assert_near_rgb(sample_nv12_rgb(&f_buf, ow / 2, 4), [20, 20, 220], "foveated top edge Top");
    assert_near_rgb(sample_nv12_rgb(&f_buf, ow / 2, oh - 4), [220, 220, 20], "foveated bottom edge Bottom");

    renderer.clear_skybox();
    assert!(!renderer.has_skybox());
    assert!(renderer.render_skybox(&buffer, &skybox_params(eye_w, eye_h, Quat::IDENTITY)).is_err());
}

#[test]
fn equirect_mono_and_stereo_skyboxes_render_distinct_eyes() {
    let (eye_w, eye_h) = (256u32, 256u32);
    let (tx, _rx) = mpsc::channel();
    let config = EncoderConfig {
        width: eye_w * 2,
        height: eye_h,
        fps: 90.0,
        bitrate_bps: 10_000_000,
        full_range: true,
        strict_rate: false,
        key_every: Some(KEY_EVERY),
        max_qp: None,
        real_time: true,
        chroma_location: cranvr_vt::ChromaLocation::Center,
        bit_depth: cranvr_vt::BitDepth::Eight,
    };
    let encoder = Encoder::new(&config, tx).expect("encoder");
    let buffer = encoder.pixel_buffer().expect("buffer");
    let mut renderer = Renderer::new().expect("renderer");

    // Mono equirectangular: top half blue, bottom half yellow
    let mut mono = PixelBuffer::new_bgra(128, 64).expect("mono");
    mono.with_bgra_mut(|data, stride| {
        for row in 0..64 {
            let color = if row < 32 { [220, 20, 20, 255] } else { [20, 220, 220, 255] };
            for x in 0..128 {
                data[row * stride + x * 4..row * stride + x * 4 + 4].copy_from_slice(&color);
            }
        }
    });
    renderer.set_skybox(SkyboxLayout::Equirect, &[mono]).expect("mono equirect");
    renderer.render_skybox(&buffer, &skybox_params(eye_w, eye_h, Quat::IDENTITY)).expect("mono render");
    assert_near_rgb(sample_nv12_rgb(&buffer, eye_w as usize / 2, 16), [20, 20, 220], "mono top blue");
    assert_near_rgb(sample_nv12_rgb(&buffer, eye_w as usize / 2, eye_h as usize - 16), [220, 220, 20], "mono bottom yellow");

    // Stereo equirectangular: left eye red, right eye green
    let left_sky = solid_bgra(128, 64, [20, 20, 220, 255]);
    let right_sky = solid_bgra(128, 64, [20, 220, 20, 255]);
    renderer.set_skybox(SkyboxLayout::EquirectStereo, &[left_sky, right_sky]).expect("stereo equirect");
    renderer.render_skybox(&buffer, &skybox_params(eye_w, eye_h, Quat::IDENTITY)).expect("stereo render");
    assert_near_rgb(sample_nv12_rgb(&buffer, eye_w as usize / 2, eye_h as usize / 2), [220, 20, 20], "stereo left red");
    assert_near_rgb(sample_nv12_rgb(&buffer, eye_w as usize + eye_w as usize / 2, eye_h as usize / 2), [20, 220, 20], "stereo right green");
}
