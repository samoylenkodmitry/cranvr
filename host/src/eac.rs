//! Metal 11-bit Khronos `EAC-NV12` encoder with adaptive temporal deadzone, XOR delta output, and
//! 4-strip parallel LZ4 packing.
//!
//! Renders through [`Renderer`]'s existing compute pipelines directly into private 16-bit
//! (`R16Unorm` + `RG16Unorm`) textures and runs the EAC compute kernels in the same Metal command
//! buffer, keeping full 11-bit gradient precision with a single GPU submission per frame.

use crate::render::{ComposeParams, Params, RenderError, Renderer};
use cranvr_proto::eac::{
    all_bands, band_rows, uv_byte_len, uv_tex_size, y_byte_len, y_tex_size, PackInput, StripPacker,
};
use cranvr_vt::PixelBuffer;
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLComputeCommandEncoder,
    MTLComputePipelineState, MTLDevice, MTLLibrary, MTLPixelFormat, MTLResourceOptions, MTLSize,
    MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use std::{
    ffi::c_void,
    ptr::NonNull,
    slice,
    time::{Duration, Instant},
};

const SOURCE: &str = include_str!("eac.metal");

/// Default 11-bit temporal deadzone tolerance (`8 / 2047` ~= 1.0 8-bit LSB; suppresses 1-LSB dither).
const DEFAULT_TOL: u8 = 8;
/// Lowest adaptive tolerance on quiet scenes (`4 / 2047` ~= 0.5 8-bit LSB).
const MIN_TOL: u8 = 4;
/// Highest adaptive tolerance when complex fast motion pushes frame bytes past budget.
const MAX_TOL: u8 = 24;
/// Target compressed frame budget over USB 3.0 NCM (`322 MB/s`: `1.45 MB` ~= 4.5 ms on wire).
const TARGET_BYTES_NCM: usize = 1_450_000;
/// Target compressed frame budget over `adb reverse` (`269 MB/s`: `1.15 MB` ~= 4.3 ms on wire).
const TARGET_BYTES_ADB: usize = 1_150_000;

#[repr(C)]
#[derive(Clone, Copy)]
struct EacParams {
    width: u32,
    height: u32,
    band_rows: u32,
    key: u32,
    tol: u32,
    pad: [u32; 3],
}

/// Source dispatched into the private 16-bit NV12 planes before running the EAC compute kernels.
pub enum EacSource<'a> {
    Game { left: &'a PixelBuffer, right: &'a PixelBuffer, params: ComposeParams },
    Skybox(Params),
    Scene(Params),
}

/// One encoded `EAC-NV12` frame ready to queue onto the session's media sender.
pub struct EacOutput {
    pub bytes: Vec<u8>,
    pub key: bool,
    #[cfg(test)]
    pub dirty_bands: u64,
    pub gpu_s: f64,
    pub wall_s: f64,
    pub pack_time: Duration,
}

/// Stateful per-stream 11-bit `EAC-NV12` encoder living on the host's Metal device.
pub struct EacEncoder {
    width: u32,
    height: u32,
    full_range: bool,
    target_bytes: usize,
    tol: u8,
    fixed_tol: Option<u8>,
    seq: u32,
    need_key: bool,
    y_pipeline: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    uv_pipeline: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    y_plane: Retained<ProtocolObject<dyn MTLTexture>>,
    uv_plane: Retained<ProtocolObject<dyn MTLTexture>>,
    prev_y: Retained<ProtocolObject<dyn MTLBuffer>>,
    prev_uv: Retained<ProtocolObject<dyn MTLBuffer>>,
    out_y: Retained<ProtocolObject<dyn MTLBuffer>>,
    out_uv: Retained<ProtocolObject<dyn MTLBuffer>>,
    dirty_words: Retained<ProtocolObject<dyn MTLBuffer>>,
    packer: StripPacker,
}

impl EacEncoder {
    /// Creates an encoder for combined stereo size `(width, height)` on `renderer`'s Metal device.
    pub fn new(
        renderer: &Renderer,
        width: u32,
        height: u32,
        full_range: bool,
        hybrid_ncm: bool,
    ) -> Result<Self, String> {
        if width == 0 || height == 0 || !width.is_multiple_of(8) || !height.is_multiple_of(2) {
            return Err(format!("EAC requires width multiple of 8 and even height, got {width}x{height}"));
        }
        let device = renderer.device();
        let src = NSString::from_str(SOURCE);
        let library = device
            .newLibraryWithSource_options_error(&src, None)
            .map_err(|e| format!("compile eac.metal: {}", e.localizedDescription()))?;
        let y_fn = library
            .newFunctionWithName(&NSString::from_str("encode_eac11_y_delta"))
            .ok_or("missing encode_eac11_y_delta")?;
        let uv_fn = library
            .newFunctionWithName(&NSString::from_str("encode_eac11_uv_delta"))
            .ok_or("missing encode_eac11_uv_delta")?;
        let y_pipeline = device
            .newComputePipelineStateWithFunction_error(&y_fn)
            .map_err(|e| format!("EAC Y pipeline: {}", e.localizedDescription()))?;
        let uv_pipeline = device
            .newComputePipelineStateWithFunction_error(&uv_fn)
            .map_err(|e| format!("EAC UV pipeline: {}", e.localizedDescription()))?;

        let y_plane = private_plane(device, MTLPixelFormat::R16Unorm, width as usize, height as usize)?;
        let uv_plane = private_plane(device, MTLPixelFormat::RG16Unorm, (width / 2) as usize, (height / 2) as usize)?;
        let y_bytes = y_byte_len(width, height);
        let uv_bytes = uv_byte_len(width, height);
        let prev_y = device
            .newBufferWithLength_options(y_bytes, MTLResourceOptions::StorageModePrivate)
            .ok_or("no EAC prev_y buffer")?;
        let prev_uv = device
            .newBufferWithLength_options(uv_bytes, MTLResourceOptions::StorageModePrivate)
            .ok_or("no EAC prev_uv buffer")?;
        let out_y = device
            .newBufferWithLength_options(y_bytes, MTLResourceOptions::StorageModeShared)
            .ok_or("no EAC out_y buffer")?;
        let out_uv = device
            .newBufferWithLength_options(uv_bytes, MTLResourceOptions::StorageModeShared)
            .ok_or("no EAC out_uv buffer")?;
        let dirty_words = device
            .newBufferWithLength_options(8, MTLResourceOptions::StorageModeShared)
            .ok_or("no EAC dirty_words buffer")?;

        Ok(Self {
            width,
            height,
            full_range,
            target_bytes: if hybrid_ncm { TARGET_BYTES_NCM } else { TARGET_BYTES_ADB },
            tol: DEFAULT_TOL,
            fixed_tol: None,
            seq: 0,
            need_key: true,
            y_pipeline,
            uv_pipeline,
            y_plane,
            uv_plane,
            prev_y,
            prev_uv,
            out_y,
            out_uv,
            dirty_words,
            packer: StripPacker::new(),
        })
    }

    /// Pins a constant 11-bit deadzone tolerance (primarily for deterministic tests).
    #[cfg(test)]
    pub fn set_fixed_tol(&mut self, tol: Option<u8>) {
        self.fixed_tol = tol;
        if let Some(t) = tol {
            self.tol = t;
        }
    }

    /// Forces the next call to [`Self::encode`] to emit a full keyframe.
    pub fn force_key(&mut self) {
        self.need_key = true;
    }

    /// Renders `source` into the internal 16-bit NV12 planes, encodes 11-bit `EAC-NV12` (or its
    /// XOR delta against the previous frame) in the same Metal command buffer, and packs dirty
    /// bands across 4 parallel LZ4 strips.
    pub fn encode(
        &mut self,
        renderer: &mut Renderer,
        source: EacSource<'_>,
        force_key: bool,
    ) -> Result<EacOutput, RenderError> {
        let key = force_key || self.need_key;
        let tol = if key { 0 } else { self.fixed_tol.unwrap_or(self.tol) };
        let b_rows = band_rows(self.height);
        let params = EacParams {
            width: self.width,
            height: self.height,
            band_rows: b_rows,
            key: u32::from(key),
            tol: u32::from(tol),
            pad: [0; 3],
        };

        // Zero shared dirty mask before GPU dispatch (synchronized by waitUntilCompleted below).
        unsafe {
            let words = slice::from_raw_parts_mut(self.dirty_words.contents().as_ptr().cast::<u32>(), 2);
            words[0] = 0;
            words[1] = 0;
        }

        let (commands, keep) = match source {
            EacSource::Game { left, right, params } => {
                renderer.encode_compose_into(&self.y_plane, &self.uv_plane, left, right, &params)?
            }
            EacSource::Skybox(params) => renderer.encode_skybox_into(&self.y_plane, &self.uv_plane, &params)?,
            EacSource::Scene(params) => renderer.encode_render_into(&self.y_plane, &self.uv_plane, &params)?,
        };

        let (y_tw, y_th) = y_tex_size(self.width, self.height);
        let (uv_tw, uv_th) = uv_tex_size(self.width, self.height);
        unsafe {
            let enc = commands.computeCommandEncoder().ok_or("no EAC compute encoder")?;
            enc.setComputePipelineState(&self.y_pipeline);
            enc.setTexture_atIndex(Some(&*self.y_plane), 0);
            enc.setBuffer_offset_atIndex(Some(&*self.prev_y), 0, 0);
            enc.setBuffer_offset_atIndex(Some(&*self.out_y), 0, 1);
            enc.setBuffer_offset_atIndex(Some(&*self.dirty_words), 0, 2);
            enc.setBytes_length_atIndex(
                NonNull::new((&params as *const EacParams) as *mut c_void).unwrap(),
                size_of::<EacParams>(),
                3,
            );
            enc.dispatchThreads_threadsPerThreadgroup(
                MTLSize { width: (y_tw / 4) as usize, height: (y_th / 4) as usize, depth: 1 },
                MTLSize { width: 16, height: 8, depth: 1 },
            );

            enc.setComputePipelineState(&self.uv_pipeline);
            enc.setTexture_atIndex(Some(&*self.uv_plane), 0);
            enc.setBuffer_offset_atIndex(Some(&*self.prev_uv), 0, 0);
            enc.setBuffer_offset_atIndex(Some(&*self.out_uv), 0, 1);
            enc.setBuffer_offset_atIndex(Some(&*self.dirty_words), 0, 2);
            enc.setBytes_length_atIndex(
                NonNull::new((&params as *const EacParams) as *mut c_void).unwrap(),
                size_of::<EacParams>(),
                3,
            );
            enc.dispatchThreads_threadsPerThreadgroup(
                MTLSize { width: (uv_tw / 4) as usize, height: (uv_th / 4) as usize, depth: 1 },
                MTLSize { width: 16, height: 8, depth: 1 },
            );
            enc.endEncoding();
        }

        let committed = Instant::now();
        renderer.commit_and_wait(commands, keep, committed)?;
        let wall_s = renderer.last_wall_s;
        let gpu_s = renderer.last_gpu_s;

        let (dirty_bands, y_slice, uv_slice) = unsafe {
            let words = slice::from_raw_parts(self.dirty_words.contents().as_ptr().cast::<u32>(), 2);
            let mask = u64::from(words[0]) | (u64::from(words[1]) << 32);
            let y_len = y_byte_len(self.width, self.height);
            let uv_len = uv_byte_len(self.width, self.height);
            (
                if key { all_bands(self.height) } else { mask & all_bands(self.height) },
                slice::from_raw_parts(self.out_y.contents().as_ptr().cast::<u8>(), y_len),
                slice::from_raw_parts(self.out_uv.contents().as_ptr().cast::<u8>(), uv_len),
            )
        };

        let pack_start = Instant::now();
        let mut bytes = Vec::new();
        let seq = self.seq;
        self.packer
            .pack(
                &PackInput {
                    width: self.width,
                    height: self.height,
                    seq,
                    key,
                    full_range: self.full_range,
                    deadzone_tol: tol,
                    dirty_bands,
                    y_src: y_slice,
                    uv_src: uv_slice,
                },
                &mut bytes,
            )
            .map_err(|e| RenderError::Setup(format!("EAC strip pack: {e}")))?;
        let pack_time = pack_start.elapsed();

        self.seq = self.seq.wrapping_add(1);
        self.need_key = false;
        if !key && self.fixed_tol.is_none() {
            self.adapt_tol(bytes.len());
        }
        Ok(EacOutput {
            bytes,
            key,
            #[cfg(test)]
            dirty_bands,
            gpu_s,
            wall_s,
            pack_time,
        })
    }

    /// Gently raises temporal deadzone when compressed deltas exceed the USB wire budget and
    /// relaxes back down to full 11-bit smoothness when frames fit comfortably.
    fn adapt_tol(&mut self, wire_bytes: usize) {
        if wire_bytes > self.target_bytes {
            self.tol = self.tol.saturating_add(4).min(MAX_TOL);
        } else if wire_bytes * 100 < self.target_bytes * 75 && self.tol > DEFAULT_TOL {
            self.tol = self.tol.saturating_sub(2).max(DEFAULT_TOL);
        } else if wire_bytes * 100 < self.target_bytes * 35 && self.tol > MIN_TOL {
            self.tol = self.tol.saturating_sub(1).max(MIN_TOL);
        } else if wire_bytes * 100 > self.target_bytes * 55 && self.tol < DEFAULT_TOL {
            self.tol = self.tol.saturating_add(1).min(DEFAULT_TOL);
        }
    }
}

fn private_plane(
    device: &ProtocolObject<dyn MTLDevice>,
    format: MTLPixelFormat,
    w: usize,
    h: usize,
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, String> {
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(format, w, h, false)
    };
    desc.setStorageMode(MTLStorageMode::Private);
    desc.setUsage(MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite);
    device.newTextureWithDescriptor(&desc).ok_or_else(|| format!("no {w}x{h} EAC plane texture"))
}

#[cfg(test)]
#[path = "tests/eac.rs"]
mod tests;
