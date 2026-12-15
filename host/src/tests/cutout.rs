use super::*;
use cranvr_host_core::cutout::{cut_with_budget, MAX_CUTOUT_DIM, MAX_CUTOUT_PNG_BYTES};
use cranvr_proto::message::MAX_CUTOUT_POINTS;

fn decode_png(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().expect("valid png");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("buffer size")];
    let info = reader.next_frame(&mut buf).expect("decode frame");
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

#[test]
fn freeform_triangle_masks_inside_opaque_and_outside_transparent() {
    let (w, h) = (100u32, 100u32);
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    // BGRA bytes [40, 80, 200, 255] -> RGBA [200, 80, 40, 255]
    for px in bgra.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&[40, 80, 200, 255]);
    }
    // Triangle from (0.2, 0.2) to (0.8, 0.2) to (0.5, 0.8)
    let poly = [[0.2, 0.2], [0.8, 0.2], [0.5, 0.8]];
    let out = cut_from_bgra(w, h, &bgra, (w * 4) as usize, &poly).expect("cutout succeeds");
    let (pw, ph, decoded) = decode_png(&out.png);
    assert_eq!([pw, ph], out.size_px);

    // Center of triangle (px ~ pw/2, py ~ ph/3) must be fully opaque with source color.
    let cx = (pw / 2) as usize;
    let cy = (ph / 3) as usize;
    let center = &decoded[(cy * pw as usize + cx) * 4..(cy * pw as usize + cx) * 4 + 4];
    assert_eq!(center, &[200, 80, 40, 255]);

    // Bottom-left corner of bounding box is well outside the triangle -> fully transparent.
    let bl = &decoded[((ph as usize - 2) * pw as usize + 2) * 4..((ph as usize - 2) * pw as usize + 2) * 4 + 4];
    assert_eq!(bl[3], 0);
}

#[test]
fn concave_l_shape_keeps_notch_transparent() {
    let (w, h) = (120u32, 120u32);
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    // BGRA bytes [220, 160, 30, 255] -> RGBA [30, 160, 220, 255]
    for px in bgra.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&[220, 160, 30, 255]);
    }
    let poly = [[0.1, 0.1], [0.4, 0.1], [0.4, 0.6], [0.9, 0.6], [0.9, 0.9], [0.1, 0.9]];
    let out = cut_from_bgra(w, h, &bgra, (w * 4) as usize, &poly).expect("L-shape cutout succeeds");
    let (pw, ph, decoded) = decode_png(&out.png);

    // Upper-right notch inside bounding box must remain transparent.
    let nx = (pw as f32 * 0.8) as usize;
    let ny = (ph as f32 * 0.2) as usize;
    assert_eq!(decoded[(ny * pw as usize + nx) * 4 + 3], 0);

    // Lower-right bar must be opaque with exact source RGB.
    let bx = (pw as f32 * 0.8) as usize;
    let by = (ph as f32 * 0.8) as usize;
    let px = &decoded[(by * pw as usize + bx) * 4..][..4];
    assert_eq!(px, &[30, 160, 220, 255]);
}

#[test]
fn nv12_full_range_conversion_preserves_bright_and_neutral_colors() {
    let (w, h) = (64u32, 64u32);
    // Neutral mid-gray: Y=180, Cb=128, Cr=128 -> R=G=B=180.
    let y = vec![180u8; (w * h) as usize];
    let uv = vec![128u8; (w * h / 2) as usize];
    let poly = [[0.1, 0.1], [0.9, 0.1], [0.9, 0.9], [0.1, 0.9]];
    let out = cut_from_nv12(w, h, &y, w as usize, &uv, w as usize, &poly).expect("nv12 cutout succeeds");
    let (pw, ph, decoded) = decode_png(&out.png);
    let mid = &decoded[((ph as usize / 2) * pw as usize + pw as usize / 2) * 4..][..4];
    assert_eq!(mid, &[180, 180, 180, 255]);
}

#[test]
fn full_4k_selection_keeps_native_pixels_and_6k_downscales_cleanly() {
    // A full 4K screen cutout keeps every native pixel 1:1.
    let (w4, h4) = (3840u32, 2160u32);
    let y4 = vec![200u8; (w4 * h4) as usize];
    let uv4 = vec![128u8; (w4 * h4 / 2) as usize];
    let full = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let out4 = cut_from_nv12(w4, h4, &y4, w4 as usize, &uv4, w4 as usize, &full).expect("4K cutout succeeds");
    assert_eq!(out4.size_px, [3840, 2160]);

    // Selections larger than MAX_CUTOUT_DIM downscale with area averaging while keeping aspect ratio.
    let (w6, h6) = (5120u32, 2880u32);
    let y6 = vec![200u8; (w6 * h6) as usize];
    let uv6 = vec![128u8; (w6 * h6 / 2) as usize];
    let out6 = cut_from_nv12(w6, h6, &y6, w6 as usize, &uv6, w6 as usize, &full).expect("5K cutout succeeds");
    assert_eq!(out6.size_px[0], MAX_CUTOUT_DIM);
    assert!(out6.size_px[1] <= MAX_CUTOUT_DIM);
    assert!((out6.size_px[0] as f32 / out6.size_px[1] as f32 - 16.0 / 9.0).abs() < 0.02);
}

#[test]
fn rejects_invalid_and_degenerate_polygons() {
    let bgra = vec![255u8; 64 * 64 * 4];
    let stride = 64 * 4;
    assert!(cut_from_bgra(64, 64, &bgra, stride, &[[0.1, 0.1], [0.5, 0.5]]).is_err());
    assert!(cut_from_bgra(64, 64, &bgra, stride, &[[0.5, 0.5], [0.5, 0.5], [0.5, 0.5]]).is_err());
    assert!(cut_from_bgra(64, 64, &bgra, stride, &[[f32::NAN, 0.1], [0.5, 0.1], [0.5, 0.5]]).is_err());
    let too_many = vec![[0.5, 0.5]; MAX_CUTOUT_POINTS + 1];
    assert!(cut_from_bgra(64, 64, &bgra, stride, &too_many).is_err());
}

#[test]
fn save_png_writes_valid_file_atomically() {
    let bgra = vec![120u8; 32 * 32 * 4];
    let out = cut_from_bgra(32, 32, &bgra, 32 * 4, &[[0.1, 0.1], [0.9, 0.1], [0.9, 0.9], [0.1, 0.9]]).expect("cutout");
    let dir = std::env::temp_dir().join(format!("cranvr-cutout-test-{}", std::process::id()));
    let path = save_png(&dir, 7, &out.png).expect("save_png");
    assert!(path.exists());
    let disk = std::fs::read(&path).expect("read saved png");
    assert_eq!(disk, out.png);
    // Saving another cutout with the same id in the same second picks a fresh suffix instead of overwriting.
    let second = save_png(&dir, 7, &out.png).expect("second save_png");
    assert!(second.exists());
    assert_ne!(path, second);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&second);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn cut_with_budget_fits_high_entropy_image_inside_wire_limit() {
    let (w, h) = (320u32, 180u32);
    let full = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    // Deterministic pseudo-random pixels resist PNG compression so Fast output exceeds the small test cap.
    let sampler = |x: u32, y: u32| {
        let mut s = x.wrapping_mul(0x9E37_79B9) ^ y.wrapping_mul(0x85EB_CA6B);
        s ^= s >> 13;
        s = s.wrapping_mul(0xC2B2_AE35);
        [(s & 0xff) as u8, ((s >> 8) & 0xff) as u8, ((s >> 16) & 0xff) as u8]
    };
    let uncapped = cut_with_budget(w, h, &full, MAX_CUTOUT_PNG_BYTES, sampler).expect("uncapped");
    let cap = uncapped.png.len() / 2;
    let capped = cut_with_budget(w, h, &full, cap, sampler).expect("capped cutout fits budget");
    assert!(capped.png.len() <= cap, "png len {} > cap {cap}", capped.png.len());
    let (pw, ph, _) = decode_png(&capped.png);
    assert_eq!([pw, ph], capped.size_px);
    assert!((pw as f32 / ph as f32 - 16.0 / 9.0).abs() < 0.05);
}
