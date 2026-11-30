//! GPU NV12 crop and optional downscale pass in Metal for standalone lifted-window streams.
//!
//! Reads a display's `SCStream` NV12 `PixelBuffer` directly through `CVMetalTextureCache` and
//! writes straight into the window encoder's NV12 `PixelBuffer` pool with zero CPU copies.

use cranvr_vt::{
    ffi::{
        kCFAllocatorDefault, CFRelease, CVMetalTextureCacheCreate, CVMetalTextureCacheCreateTextureFromImage,
        CVMetalTextureCacheFlush, CVMetalTextureCacheRef, CVMetalTextureGetTexture, CVMetalTextureRef,
    },
    PixelBuffer,
};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLComputeCommandEncoder, MTLComputePipelineState,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLPixelFormat, MTLSize, MTLTexture,
};
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
};

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CropParams {
    cx: u32,
    cy: u32,
    cw: u32,
    ch: u32,
    dst_w: u32,
    dst_h: u32,
    flip: u32,
    pad: u32,
}

struct CvTextures(Vec<CVMetalTextureRef>);

impl Drop for CvTextures {
    fn drop(&mut self) {
        for tex in &self.0 {
            unsafe { CFRelease(*tex) };
        }
    }
}

/// Crops an NV12 display capture into an NV12 encoder buffer on the GPU.
pub struct Cropper {
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    texture_cache: CVMetalTextureCacheRef,
}

// Owned by one desktop thread at a time; Metal device/queue/pipeline and CVMetalTextureCache are
// safe to move across threads when not accessed concurrently.
unsafe impl Send for Cropper {}

impl Cropper {
    pub fn new() -> Result<Self, String> {
        let device = MTLCreateSystemDefaultDevice().ok_or("no Metal device")?;
        let queue = device.newCommandQueue().ok_or("no Metal command queue")?;
        let source = NSString::from_str(include_str!("crop.metal"));
        let library = device
            .newLibraryWithSource_options_error(&source, None)
            .map_err(|e| format!("crop shader compile failed: {e}"))?;
        let function = library.newFunctionWithName(&NSString::from_str("crop_nv12")).ok_or("no crop_nv12 function")?;
        let pipeline = device
            .newComputePipelineStateWithFunction_error(&function)
            .map_err(|e| format!("crop_nv12 pipeline failed: {e}"))?;
        let mut texture_cache = ptr::null_mut();
        let status = unsafe {
            CVMetalTextureCacheCreate(
                kCFAllocatorDefault,
                ptr::null(),
                Retained::as_ptr(&device) as *mut c_void,
                ptr::null(),
                &mut texture_cache,
            )
        };
        if status != 0 || texture_cache.is_null() {
            return Err(format!("CVMetalTextureCacheCreate failed: {status}"));
        }
        Ok(Self { queue, pipeline, texture_cache })
    }

    /// Crops `src` to `rect = [cx, cy, cw, ch]` (even-aligned pixels) into `dst` (NV12).
    pub fn crop(&mut self, src: &PixelBuffer, dst: &PixelBuffer, rect: [u32; 4], flip: bool) -> Result<(), String> {
        let (src_w, src_h) = (src.width(), src.height());
        let (dst_w, dst_h) = (dst.width(), dst.height());
        let [cx, cy, cw, ch] = rect;
        if (cx | cy | cw | ch) & 1 != 0 || (dst_w | dst_h) & 1 != 0 || cw == 0 || ch == 0 || dst_w == 0 || dst_h == 0 {
            return Err(format!("crop needs non-zero even dimensions: rect={rect:?}, dst={dst_w}x{dst_h}"));
        }
        if usize::try_from(cx + cw).unwrap_or(usize::MAX) > src_w || usize::try_from(cy + ch).unwrap_or(usize::MAX) > src_h {
            return Err(format!("crop rect {rect:?} exceeds source {src_w}x{src_h}"));
        }
        let mut keep = CvTextures(Vec::with_capacity(4));
        let src_y = self.texture(src, 0, MTLPixelFormat::R8Unorm, src_w, src_h, &mut keep)?;
        let src_uv = self.texture(src, 1, MTLPixelFormat::RG8Unorm, src_w / 2, src_h / 2, &mut keep)?;
        let dst_y = self.texture(dst, 0, MTLPixelFormat::R8Unorm, dst_w, dst_h, &mut keep)?;
        let dst_uv = self.texture(dst, 1, MTLPixelFormat::RG8Unorm, dst_w / 2, dst_h / 2, &mut keep)?;
        let params = CropParams { cx, cy, cw, ch, dst_w: dst_w as u32, dst_h: dst_h as u32, flip: u32::from(flip), pad: 0 };

        let result = unsafe {
            let commands = self.queue.commandBuffer().ok_or("no Metal command buffer")?;
            let encoder = commands.computeCommandEncoder().ok_or("no Metal compute encoder")?;
            encoder.setComputePipelineState(&self.pipeline);
            encoder.setTexture_atIndex(Some(&*src_y), 0);
            encoder.setTexture_atIndex(Some(&*src_uv), 1);
            encoder.setTexture_atIndex(Some(&*dst_y), 2);
            encoder.setTexture_atIndex(Some(&*dst_uv), 3);
            encoder.setBytes_length_atIndex(NonNull::new(&params as *const CropParams as *mut c_void).unwrap(), std::mem::size_of::<CropParams>(), 0);
            let grid = MTLSize { width: dst_w / 2, height: dst_h / 2, depth: 1 };
            encoder.dispatchThreads_threadsPerThreadgroup(grid, MTLSize { width: 16, height: 16, depth: 1 });
            encoder.endEncoding();
            commands.commit();
            commands.waitUntilCompleted();
            match commands.error() {
                Some(e) => Err(format!("crop GPU error: {}", e.localizedDescription())),
                None => Ok(()),
            }
        };
        drop(keep);
        unsafe { CVMetalTextureCacheFlush(self.texture_cache, 0) };
        result
    }

    fn texture(
        &self,
        buffer: &PixelBuffer,
        plane: usize,
        format: MTLPixelFormat,
        w: usize,
        h: usize,
        keep: &mut CvTextures,
    ) -> Result<*const ProtocolObject<dyn MTLTexture>, String> {
        let mut texture = ptr::null_mut();
        let status = unsafe {
            CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, self.texture_cache, buffer.raw(), ptr::null(), format.0, w, h, plane, &mut texture)
        };
        if status != 0 || texture.is_null() {
            return Err(format!("no Metal texture for plane {plane}: {status}"));
        }
        keep.0.push(texture);
        Ok(unsafe { CVMetalTextureGetTexture(texture) } as *const ProtocolObject<dyn MTLTexture>)
    }
}

impl Drop for Cropper {
    fn drop(&mut self) {
        unsafe { CFRelease(self.texture_cache) };
    }
}

#[cfg(test)]
#[path = "tests/crop.rs"]
mod tests;
