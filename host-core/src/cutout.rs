//! Free-style screen cutouts and lossless PNG screenshot helpers shared across cranvr hosts.

use cranvr_proto::message::MAX_CUTOUT_POINTS;
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Maximum output width or height in pixels. Matches Quest 3's 4096 swapchain limit so 4K display
/// cutouts keep every native pixel 1:1 while oversized selections downscale cleanly.
pub const MAX_CUTOUT_DIM: u32 = 4096;

/// Maximum PNG payload size in bytes so every cutout fits inside one sealed TCP control packet
/// (`cranvr_proto::wire::MAX_TCP_PACKET`) with headroom for postcard and framing bytes.
pub const MAX_CUTOUT_PNG_BYTES: usize = cranvr_proto::wire::MAX_TCP_PACKET - 64 * 1024;

const SUBPIXEL: usize = 4;

/// A cut-out display region encoded as a transparent RGBA8 PNG.
#[derive(Clone, Debug, PartialEq)]
pub struct CutoutOutput {
    pub size_px: [u32; 2],
    pub bounds_uv: [f32; 4],
    pub png: Vec<u8>,
}

/// Default directory where screenshots and cutouts are saved (`~/Pictures/cranvr` or
/// `CRANVR_SCREENSHOTS`).
pub fn screenshots_dir() -> PathBuf {
    env::var_os("CRANVR_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("HOME").unwrap_or_default()).join("Pictures/cranvr")
        })
}

/// Default directory where recordings are saved (`~/Movies/cranvr` or `CRANVR_RECORDINGS`).
pub fn movies_dir() -> PathBuf {
    env::var_os("CRANVR_RECORDINGS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("HOME").unwrap_or_default()).join("Movies/cranvr")
        })
}

/// Formats the current wall-clock time as `YYYY-MM-DD-HHMMSS`.
pub fn local_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    #[cfg(feature = "std-fs")]
    {
        let t = secs as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
        if ok {
            return format!(
                "{:04}-{:02}-{:02}-{:02}{:02}{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            );
        }
    }
    format_utc_timestamp(secs)
}

/// Formats Unix seconds in UTC (`YYYY-MM-DD-HHMMSS`) without OS timezone APIs.
fn format_utc_timestamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    // Howard Hinnant's civil-from-days conversion.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}-{hour:02}{min:02}{sec:02}")
}

/// Picks a non-colliding file path `prefix-stamp[-N].ext` inside `dir`.
pub fn free_output_path(dir: &Path, prefix: &str, stamp: &str, ext: &str) -> PathBuf {
    let base = dir.join(format!("{prefix}-{stamp}.{ext}"));
    if !base.exists() {
        return base;
    }
    for n in 2..1000u32 {
        let next = dir.join(format!("{prefix}-{stamp}-{n}.{ext}"));
        if !next.exists() {
            return next;
        }
    }
    base
}

/// Atomically writes `bytes` to `final_path` via a hidden sibling temporary file.
pub fn write_file_atomic(final_path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = final_path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("Could not create output directory: {e}"))?;
    }
    let filename = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cranvr-file");
    let tmp_path = final_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".{filename}.tmp"));
    fs::write(&tmp_path, bytes).map_err(|e| format!("Could not write output file: {e}"))?;
    if let Err(e) = fs::rename(&tmp_path, final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Could not finalize output file: {e}"));
    }
    Ok(())
}

/// Pixel layout of a linear host framebuffer snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Four bytes per pixel in `[B, G, R, X/A]` order.
    Bgrx8,
    /// Four bytes per pixel in `[R, G, B, X/A]` order.
    Rgbx8,
}

/// Borrowed 32-bit packed linear framebuffer snapshot.
#[derive(Clone, Copy, Debug)]
pub struct PackedImage<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
    pub pixels: &'a [u8],
}

/// Cuts `polygon_uv` from a 32-bit packed frame.
pub fn cut_from_packed(
    image: PackedImage<'_>,
    polygon_uv: &[[f32; 2]],
) -> Result<CutoutOutput, String> {
    let min_stride = (image.width as usize)
        .checked_mul(4)
        .ok_or("Image stride overflow.")?;
    if image.stride < min_stride
        || image.pixels.len() < image.stride.saturating_mul(image.height as usize)
    {
        return Err("Frame buffer size does not match dimensions.".to_string());
    }
    cut_with_budget(
        image.width,
        image.height,
        polygon_uv,
        MAX_CUTOUT_PNG_BYTES,
        |sx, sy| {
            let base = sy as usize * image.stride + sx as usize * 4;
            match image.format {
                PixelFormat::Bgrx8 => [
                    image.pixels[base + 2],
                    image.pixels[base + 1],
                    image.pixels[base],
                ],
                PixelFormat::Rgbx8 => [
                    image.pixels[base],
                    image.pixels[base + 1],
                    image.pixels[base + 2],
                ],
            }
        },
    )
}

/// Cuts `polygon_uv` from a 32BGRA image with row stride `stride` bytes.
pub fn cut_from_bgra(
    width: u32,
    height: u32,
    bgra: &[u8],
    stride: usize,
    polygon_uv: &[[f32; 2]],
) -> Result<CutoutOutput, String> {
    cut_from_packed(
        PackedImage {
            width,
            height,
            stride,
            format: PixelFormat::Bgrx8,
            pixels: bgra,
        },
        polygon_uv,
    )
}

/// Cuts `polygon_uv` from a full-range BT.709 NV12 image (Y plane + interleaved CbCr plane).
pub fn cut_from_nv12(
    width: u32,
    height: u32,
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    polygon_uv: &[[f32; 2]],
) -> Result<CutoutOutput, String> {
    if width < 2 || height < 2 {
        return Err("Display frame is too small.".to_string());
    }
    let uv_w = (width as usize).div_ceil(2);
    let uv_h = (height as usize).div_ceil(2);
    if y_stride < width as usize
        || uv_stride < uv_w * 2
        || y_plane.len() < y_stride * height as usize
        || uv_plane.len() < uv_stride * uv_h
    {
        return Err("NV12 plane sizes do not match dimensions.".to_string());
    }
    let max_cx = (uv_w - 1) as f32;
    let max_cy = (uv_h - 1) as f32;
    cut_with_budget(width, height, polygon_uv, MAX_CUTOUT_PNG_BYTES, |sx, sy| {
        let y = f32::from(y_plane[sy as usize * y_stride + sx as usize]);
        // Bilinear 4:2:0 chroma upsampling avoids 2x2 color staircasing on colored text.
        let cx = ((sx as f32 - 0.5) * 0.5).clamp(0.0, max_cx);
        let cy = ((sy as f32 - 0.5) * 0.5).clamp(0.0, max_cy);
        let x0 = cx.floor() as usize;
        let y0 = cy.floor() as usize;
        let x1 = (x0 + 1).min(uv_w - 1);
        let y1 = (y0 + 1).min(uv_h - 1);
        let tx = cx - x0 as f32;
        let ty = cy - y0 as f32;
        let uv_at = |ux: usize, uy: usize| {
            let base = uy * uv_stride + ux * 2;
            (f32::from(uv_plane[base]), f32::from(uv_plane[base + 1]))
        };
        let (cb00, cr00) = uv_at(x0, y0);
        let (cb10, cr10) = uv_at(x1, y0);
        let (cb01, cr01) = uv_at(x0, y1);
        let (cb11, cr11) = uv_at(x1, y1);
        let cb = (cb00 * (1.0 - tx) + cb10 * tx) * (1.0 - ty)
            + (cb01 * (1.0 - tx) + cb11 * tx) * ty
            - 128.0;
        let cr = (cr00 * (1.0 - tx) + cr10 * tx) * (1.0 - ty)
            + (cr01 * (1.0 - tx) + cr11 * tx) * ty
            - 128.0;
        let r = (y + 1.5748 * cr).round().clamp(0.0, 255.0) as u8;
        let g = (y - 0.1873 * cb - 0.4681 * cr).round().clamp(0.0, 255.0) as u8;
        let b = (y + 1.8556 * cb).round().clamp(0.0, 255.0) as u8;
        [r, g, b]
    })
}

/// Atomically saves `png` under `dir` as `cranvr-cutout-YYYY-MM-DD-HHMMSS-<id>.png`.
pub fn save_png(dir: &Path, id: u32, png: &[u8]) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("Could not create screenshot directory: {e}"))?;
    let stamp = local_timestamp();
    let final_path = free_cutout_file(dir, &stamp, id);
    write_file_atomic(&final_path, png)?;
    Ok(final_path)
}

/// Encodes a full or cropped packed 32-bit frame (`Bgrx8` or `Rgbx8`) as an opaque RGBA8 PNG and
/// saves it atomically under `dir` as `<prefix>-YYYY-MM-DD-HHMMSS.png`.
pub fn save_packed_png(
    dir: &Path,
    prefix: &str,
    image: PackedImage<'_>,
    crop_uv: Option<[f32; 4]>,
) -> Result<PathBuf, String> {
    let min_stride = (image.width as usize)
        .checked_mul(4)
        .ok_or("Image stride overflow.")?;
    if image.width == 0
        || image.height == 0
        || image.stride < min_stride
        || image.pixels.len() < image.stride.saturating_mul(image.height as usize)
    {
        return Err("Frame buffer size does not match dimensions.".to_string());
    }
    let (x0, y0, cw, ch) = match crop_uv {
        Some([u0, v0, u1, v1]) => {
            let lx0 = ((u0.min(u1).clamp(0.0, 1.0) * image.width as f32).floor() as u32)
                .min(image.width - 1);
            let ly0 = ((v0.min(v1).clamp(0.0, 1.0) * image.height as f32).floor() as u32)
                .min(image.height - 1);
            let lx1 = ((u0.max(u1).clamp(0.0, 1.0) * image.width as f32).ceil() as u32)
                .clamp(lx0 + 1, image.width);
            let ly1 = ((v0.max(v1).clamp(0.0, 1.0) * image.height as f32).ceil() as u32)
                .clamp(ly0 + 1, image.height);
            (lx0, ly0, lx1 - lx0, ly1 - ly0)
        }
        None => (0, 0, image.width, image.height),
    };
    let mut rgba = vec![0u8; cw as usize * ch as usize * 4];
    for row in 0..ch {
        let src_row = &image.pixels[(y0 + row) as usize * image.stride + x0 as usize * 4..];
        let dst_row =
            &mut rgba[row as usize * cw as usize * 4..(row as usize + 1) * cw as usize * 4];
        for col in 0..cw as usize {
            let s = col * 4;
            match image.format {
                PixelFormat::Bgrx8 => {
                    dst_row[s] = src_row[s + 2];
                    dst_row[s + 1] = src_row[s + 1];
                    dst_row[s + 2] = src_row[s];
                }
                PixelFormat::Rgbx8 => {
                    dst_row[s] = src_row[s];
                    dst_row[s + 1] = src_row[s + 1];
                    dst_row[s + 2] = src_row[s + 2];
                }
            }
            dst_row[s + 3] = 255;
        }
    }
    let png = encode_png_rgba(cw, ch, &rgba, png::Compression::Fast)?;
    fs::create_dir_all(dir).map_err(|e| format!("Could not create screenshot directory: {e}"))?;
    let final_path = free_output_path(dir, prefix, &local_timestamp(), "png");
    write_file_atomic(&final_path, &png)?;
    Ok(final_path)
}

/// Encodes a full or cropped 32BGRA frame as an opaque RGBA8 PNG and saves it atomically under
/// `dir` as `<prefix>-YYYY-MM-DD-HHMMSS.png`.
pub fn save_bgra_png(
    dir: &Path,
    prefix: &str,
    width: u32,
    height: u32,
    bgra: &[u8],
    stride: usize,
    crop_uv: Option<[f32; 4]>,
) -> Result<PathBuf, String> {
    save_packed_png(
        dir,
        prefix,
        PackedImage {
            width,
            height,
            stride,
            format: PixelFormat::Bgrx8,
            pixels: bgra,
        },
        crop_uv,
    )
}

fn free_cutout_file(dir: &Path, stamp: &str, id: u32) -> PathBuf {
    let base = dir.join(format!("cranvr-cutout-{stamp}-{id}.png"));
    if !base.exists() {
        return base;
    }
    for n in 2..1000u32 {
        let next = dir.join(format!("cranvr-cutout-{stamp}-{id}-{n}.png"));
        if !next.exists() {
            return next;
        }
    }
    base
}

struct CropPlan {
    crop_x0: u32,
    crop_y0: u32,
    crop_w: u32,
    crop_h: u32,
    out_w: u32,
    out_h: u32,
    bounds_uv: [f32; 4],
    local_poly: Vec<[f32; 2]>,
}

fn plan_crop(
    width: u32,
    height: u32,
    polygon_uv: &[[f32; 2]],
    max_dim_cap: u32,
) -> Result<CropPlan, String> {
    if width < 2 || height < 2 {
        return Err("Display frame is too small.".to_string());
    }
    if polygon_uv.len() < 3 {
        return Err("Selection needs at least three points.".to_string());
    }
    if polygon_uv.len() > MAX_CUTOUT_POINTS {
        return Err(format!(
            "Selection has more than {MAX_CUTOUT_POINTS} points."
        ));
    }
    let wf = width as f32;
    let hf = height as f32;
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut pts_px = Vec::with_capacity(polygon_uv.len());
    for &[u, v] in polygon_uv {
        if !u.is_finite() || !v.is_finite() {
            return Err("Selection contains non-finite coordinates.".to_string());
        }
        let x = u.clamp(0.0, 1.0) * wf;
        let y = v.clamp(0.0, 1.0) * hf;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
        pts_px.push([x, y]);
    }
    // 1 px margin on every side gives clean anti-aliased edges right at the boundary.
    let crop_x0 = (min_x.floor() as i64 - 1).clamp(0, width as i64 - 1) as u32;
    let crop_y0 = (min_y.floor() as i64 - 1).clamp(0, height as i64 - 1) as u32;
    let crop_x1 = (max_x.ceil() as i64 + 1).clamp(crop_x0 as i64 + 1, width as i64) as u32;
    let crop_y1 = (max_y.ceil() as i64 + 1).clamp(crop_y0 as i64 + 1, height as i64) as u32;
    let crop_w = crop_x1 - crop_x0;
    let crop_h = crop_y1 - crop_y0;
    if crop_w < 2 || crop_h < 2 {
        return Err("Selection is too small.".to_string());
    }

    let cap = max_dim_cap.clamp(2, MAX_CUTOUT_DIM);
    let max_dim = crop_w.max(crop_h);
    let (out_w, out_h) = if max_dim > cap {
        let scale = cap as f32 / max_dim as f32;
        (
            ((crop_w as f32 * scale).round() as u32).clamp(2, cap),
            ((crop_h as f32 * scale).round() as u32).clamp(2, cap),
        )
    } else {
        (crop_w, crop_h)
    };

    let scale_x = out_w as f32 / crop_w as f32;
    let scale_y = out_h as f32 / crop_h as f32;
    let local_poly = pts_px
        .into_iter()
        .map(|[x, y]| [(x - crop_x0 as f32) * scale_x, (y - crop_y0 as f32) * scale_y])
        .collect();

    let bounds_uv = [
        crop_x0 as f32 / wf,
        crop_y0 as f32 / hf,
        crop_x1 as f32 / wf,
        crop_y1 as f32 / hf,
    ];
    Ok(CropPlan {
        crop_x0,
        crop_y0,
        crop_w,
        crop_h,
        out_w,
        out_h,
        bounds_uv,
        local_poly,
    })
}

/// Cuts `polygon_uv` using `sample` while keeping the resulting PNG within `max_png_bytes`.
pub fn cut_with_budget(
    width: u32,
    height: u32,
    polygon_uv: &[[f32; 2]],
    max_png_bytes: usize,
    sample: impl Fn(u32, u32) -> [u8; 3],
) -> Result<CutoutOutput, String> {
    let mut dim_cap = MAX_CUTOUT_DIM;
    for attempt in 0..4 {
        let plan = plan_crop(width, height, polygon_uv, dim_cap)?;
        let rgba = render_rgba(&plan, width, height, &sample)?;
        let compression = if attempt == 0 {
            png::Compression::Fast
        } else {
            png::Compression::Balanced
        };
        let mut png = encode_png_rgba(plan.out_w, plan.out_h, &rgba, compression)?;
        if png.len() > max_png_bytes && attempt == 0 {
            // Re-encode with balanced compression before shrinking dimensions so sharp 4K cutouts
            // keep full native pixels whenever stronger deflate fits the wire budget.
            png = encode_png_rgba(plan.out_w, plan.out_h, &rgba, png::Compression::Balanced)?;
        }
        if png.len() <= max_png_bytes || plan.out_w.max(plan.out_h) <= 64 {
            if png.len() > max_png_bytes {
                return Err("The cutout PNG exceeds the protocol message size limit.".to_string());
            }
            return Ok(CutoutOutput {
                size_px: [plan.out_w, plan.out_h],
                bounds_uv: plan.bounds_uv,
                png,
            });
        }
        let ratio = (max_png_bytes as f32 / png.len() as f32).sqrt() * 0.9;
        let current_max = plan.out_w.max(plan.out_h);
        let next_cap = ((current_max as f32 * ratio).floor() as u32)
            .clamp(64, current_max.saturating_sub(1).max(64));
        dim_cap = next_cap;
    }
    Err("The cutout PNG exceeds the protocol message size limit.".to_string())
}

fn render_rgba(
    plan: &CropPlan,
    width: u32,
    height: u32,
    sample: &impl Fn(u32, u32) -> [u8; 3],
) -> Result<Vec<u8>, String> {
    let alpha = rasterize_polygon_mask(plan.out_w, plan.out_h, &plan.local_poly);
    if !alpha.iter().any(|&a| a > 0) {
        return Err("Selection encloses no pixels.".to_string());
    }

    let mut rgba = vec![0u8; plan.out_w as usize * plan.out_h as usize * 4];
    let exact = plan.out_w == plan.crop_w && plan.out_h == plan.crop_h;
    let inv_scale_x = plan.crop_w as f32 / plan.out_w as f32;
    let inv_scale_y = plan.crop_h as f32 / plan.out_h as f32;
    let max_sx = width - 1;
    let max_sy = height - 1;

    for py in 0..plan.out_h {
        let row_offset = py as usize * plan.out_w as usize;
        for px in 0..plan.out_w {
            let a = alpha[row_offset + px as usize];
            if a == 0 {
                continue;
            }
            let [r, g, b] = if exact {
                sample(plan.crop_x0 + px, plan.crop_y0 + py)
            } else {
                sample_area(
                    plan.crop_x0 as f32 + px as f32 * inv_scale_x,
                    plan.crop_y0 as f32 + py as f32 * inv_scale_y,
                    plan.crop_x0 as f32 + (px + 1) as f32 * inv_scale_x,
                    plan.crop_y0 as f32 + (py + 1) as f32 * inv_scale_y,
                    max_sx,
                    max_sy,
                    sample,
                )
            };
            let dst = (row_offset + px as usize) * 4;
            rgba[dst] = r;
            rgba[dst + 1] = g;
            rgba[dst + 2] = b;
            rgba[dst + 3] = a;
        }
    }
    Ok(rgba)
}

fn sample_area(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    max_x: u32,
    max_y: u32,
    sample: &impl Fn(u32, u32) -> [u8; 3],
) -> [u8; 3] {
    let sx0 = x0.clamp(0.0, max_x as f32 + 1.0);
    let sy0 = y0.clamp(0.0, max_y as f32 + 1.0);
    let sx1 = x1.clamp(sx0 + 1e-4, max_x as f32 + 1.0);
    let sy1 = y1.clamp(sy0 + 1e-4, max_y as f32 + 1.0);
    let ix0 = (sx0.floor() as u32).min(max_x);
    let iy0 = (sy0.floor() as u32).min(max_y);
    let ix1 = ((sx1.ceil() as u32).saturating_sub(1)).min(max_x);
    let iy1 = ((sy1.ceil() as u32).saturating_sub(1)).min(max_y);
    let (mut sum_r, mut sum_g, mut sum_b, mut sum_w) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
    for iy in iy0..=iy1 {
        let wy = ((iy + 1) as f32).min(sy1) - (iy as f32).max(sy0);
        for ix in ix0..=ix1 {
            let wx = ((ix + 1) as f32).min(sx1) - (ix as f32).max(sx0);
            let w = wx * wy;
            if w <= 0.0 {
                continue;
            }
            let c = sample(ix, iy);
            sum_r += f32::from(c[0]) * w;
            sum_g += f32::from(c[1]) * w;
            sum_b += f32::from(c[2]) * w;
            sum_w += w;
        }
    }
    if sum_w <= 0.0 {
        return sample(ix0, iy0);
    }
    let inv = 1.0 / sum_w;
    [
        (sum_r * inv).round().clamp(0.0, 255.0) as u8,
        (sum_g * inv).round().clamp(0.0, 255.0) as u8,
        (sum_b * inv).round().clamp(0.0, 255.0) as u8,
    ]
}

/// 4x4 subpixel scanline polygon fill (even-odd rule) producing an anti-aliased alpha mask.
fn rasterize_polygon_mask(width: u32, height: u32, poly: &[[f32; 2]]) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut alpha = vec![0u8; w * h];
    if poly.len() < 3 || w == 0 || h == 0 {
        return alpha;
    }

    let n = poly.len();
    let mut edges: Vec<(f32, f32, f32, f32)> = Vec::with_capacity(n);
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        if (a[1] - b[1]).abs() < 1e-6 {
            continue;
        }
        if a[1] < b[1] {
            edges.push((a[0], a[1], b[0], b[1]));
        } else {
            edges.push((b[0], b[1], a[0], a[1]));
        }
    }

    let mut crossings = Vec::with_capacity(edges.len());
    let mut row_cov = vec![0u8; w];
    let sub_step = 1.0 / SUBPIXEL as f32;
    let max_cov = (SUBPIXEL * SUBPIXEL) as u32;

    for py in 0..h {
        row_cov.fill(0);
        for sy in 0..SUBPIXEL {
            let y = py as f32 + (sy as f32 + 0.5) * sub_step;
            crossings.clear();
            for &(x0, y0, x1, y1) in &edges {
                if y >= y0 && y < y1 {
                    let t = (y - y0) / (y1 - y0);
                    crossings.push(x0 + t * (x1 - x0));
                }
            }
            crossings.sort_by(|a, b| a.total_cmp(b));
            for pair in crossings.as_chunks::<2>().0 {
                let left = pair[0];
                let right = pair[1];
                if right <= 0.0 || left >= width as f32 {
                    continue;
                }
                let start_sub = ((left * SUBPIXEL as f32 - 0.5).ceil() as isize).max(0) as usize;
                let end_sub = ((right * SUBPIXEL as f32 - 0.5).floor() as isize)
                    .min((w * SUBPIXEL) as isize - 1);
                if end_sub < start_sub as isize {
                    continue;
                }
                let end_sub = end_sub as usize;
                let first_px = start_sub / SUBPIXEL;
                let last_px = end_sub / SUBPIXEL;
                if first_px == last_px {
                    row_cov[first_px] += (end_sub - start_sub + 1) as u8;
                } else {
                    let first_end = (first_px + 1) * SUBPIXEL;
                    row_cov[first_px] += (first_end - start_sub) as u8;
                    for cov in &mut row_cov[first_px + 1..last_px] {
                        *cov += SUBPIXEL as u8;
                    }
                    row_cov[last_px] += (end_sub - last_px * SUBPIXEL + 1) as u8;
                }
            }
        }
        let dst_row = &mut alpha[py * w..(py + 1) * w];
        for (dst, &cov) in dst_row.iter_mut().zip(row_cov.iter()) {
            *dst = ((u32::from(cov) * 255 + max_cov / 2) / max_cov) as u8;
        }
    }
    alpha
}

/// Encodes an RGBA8 image into PNG bytes with the given deflate compression level.
pub fn encode_png_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
    compression: png::Compression,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(compression);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("PNG header failed: {e}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| format!("PNG encode failed: {e}"))?;
    }
    Ok(out)
}
