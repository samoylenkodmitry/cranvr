//! Free-style screen cutouts from a macOS `PixelBuffer`, delegating pixel cutting and PNG
//! encoding to `cranvr-host-core`.

use cranvr_vt::PixelBuffer;

pub use cranvr_host_core::cutout::{
    cut_from_bgra, cut_from_nv12, save_png, screenshots_dir, CutoutOutput,
};

const K_CV_PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;
const K_CV_PIXEL_FORMAT_420_FULL: u32 = 0x3432_3066;

/// Cuts `polygon_uv` from a captured `PixelBuffer` (NV12 full-range or 32BGRA).
pub fn cut_from_pixel_buffer(
    buffer: &PixelBuffer,
    polygon_uv: &[[f32; 2]],
) -> Result<CutoutOutput, String> {
    let width =
        u32::try_from(buffer.width()).map_err(|_| "Display width is out of range.".to_string())?;
    let height = u32::try_from(buffer.height())
        .map_err(|_| "Display height is out of range.".to_string())?;
    match buffer.pixel_format() {
        K_CV_PIXEL_FORMAT_420_FULL => buffer
            .with_planes(|y, y_stride, uv, uv_stride| {
                cut_from_nv12(width, height, y, y_stride, uv, uv_stride, polygon_uv)
            })
            .ok_or_else(|| "Could not lock display NV12 pixel buffer.".to_string())?,
        K_CV_PIXEL_FORMAT_32BGRA => buffer
            .with_pixels(|pixels, stride| cut_from_bgra(width, height, pixels, stride, polygon_uv))
            .ok_or_else(|| "Could not lock display BGRA pixel buffer.".to_string())?,
        other => Err(format!("Unsupported display pixel format {other:#010x}.")),
    }
}

#[cfg(test)]
#[path = "tests/cutout.rs"]
mod tests;
