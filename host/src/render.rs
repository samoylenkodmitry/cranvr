//! Metal compute shaders that write straight into the encoder's NV12 buffer, so a frame never
//! leaves the GPU before encoding:
//! - `pattern` draws the head-tracked test scene;
//! - `compose` copies the eyes of a game frame (IOSurfaces shared by the runtime under Wine);
//! - `skybox_cube` and `skybox_equirect` draw a game's skybox override around the head during loads.

use crate::runtime_link::SkyboxLayout;
use cranvr_common::foveation::Foveation;
use cranvr_vt::{ffi::*, PixelBuffer};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLCommandBuffer, MTLCommandBufferError, MTLCommandBufferStatus, MTLCommandEncoder,
    MTLCommandQueue, MTLComputeCommandEncoder, MTLComputePipelineState, MTLCreateSystemDefaultDevice, MTLDevice,
    MTLLibrary, MTLOrigin, MTLPixelFormat, MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureType,
    MTLTextureUsage,
};
use std::{
    ffi::c_void,
    fmt,
    ptr,
    ptr::NonNull,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};

/// A frame that the GPU did not draw.
#[derive(Debug)]
pub enum RenderError {
    /// The frame's textures or command buffer could not be made
    Setup(String),
    /// The GPU stopped the frame's command buffer
    Gpu(GpuError),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenderError::Setup(e) => f.write_str(e),
            RenderError::Gpu(e) => e.fmt(f),
        }
    }
}

impl From<String> for RenderError {
    fn from(e: String) -> Self {
        RenderError::Setup(e)
    }
}

impl From<&str> for RenderError {
    fn from(e: &str) -> Self {
        RenderError::Setup(e.to_string())
    }
}

/// The error of a command buffer that the GPU stopped, with the times of the command buffer.
#[derive(Debug)]
pub struct GpuError {
    /// Metal's code (`MTLCommandBufferError`)
    pub code: usize,
    /// Metal's text. macOS puts the reason in it, for example "Impacting Interactivity" or
    /// "Caused GPU Hang Error".
    pub text: String,
    /// The time from the commit to the end of the command buffer, in milliseconds
    pub wall_ms: f64,
    /// The time from the GPU's start to its end of the command buffer, in milliseconds
    pub gpu_ms: f64,
}

impl GpuError {
    /// macOS ignores all GPU work of a process that caused GPU errors too often: "Ignored (for
    /// causing prior/excessive GPU errors)". Metal names it access revoked.
    pub fn ignored(&self) -> bool {
        self.code == MTLCommandBufferError::AccessRevoked.0
    }
}

impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GPU error {}: {} (the command buffer took {:.0} ms, {:.1} ms of it on the GPU)", self.code, self.text, self.wall_ms, self.gpu_ms)
    }
}

/// Must match `Params` in pattern.metal. Every field is 16 bytes or a group of four u32.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct Params {
    pub fov: [[f32; 4]; 2],
    pub head_q: [f32; 4],
    pub head_p: [f32; 4],
    pub eye_q: [[f32; 4]; 2],
    pub eye_p: [[f32; 4]; 2],
    pub ctl: [[f32; 4]; 2],
    /// Desktop screen: center (w = 1 when shown), right and up half extents
    pub screen: [[f32; 4]; 3],
    /// Foveation: center size (xy) and center shift (zw)
    pub fov_center: [f32; 4],
    /// Foveation: edge ratio (xy) and eye size ratio (zw)
    pub fov_edge: [f32; 4],
    /// Encoded eye size
    pub eye_w: u32,
    pub eye_h: u32,
    pub foveated: u32,
    pub full_range: u32,
    /// 0: test scene with eye badges; 1: dim room for the desktop
    pub scene: u32,
    /// First eye rendered into the output buffer (0 = left/stereo, 1 = right eye only)
    pub eye_offset: u32,
    /// Non-zero encodes row 0 at the bottom for zero-copy OpenXR Android surface swapchains
    pub flip_y: u32,
    pub pad: u32,
}

/// Must match `ComposeParams` in pattern.metal.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct ComposeParams {
    /// Tangents of the stream's views: left, right, up, down
    pub fov: [[f32; 4]; 2],
    /// Tangents the game rendered with
    pub src_fov: [[f32; 4]; 2],
    /// The game's image rect in normalized texture coordinates: x, y, width, height
    pub src_rect: [[f32; 4]; 2],
    pub fov_center: [f32; 4],
    pub fov_edge: [f32; 4],
    pub eye_w: u32,
    pub eye_h: u32,
    pub foveated: u32,
    pub full_range: u32,
    /// First eye rendered into the output buffer (0 = left/stereo, 1 = right eye only)
    pub eye_offset: u32,
    /// Non-zero encodes row 0 at the bottom for zero-copy OpenXR Android surface swapchains
    pub flip_y: u32,
    pub pad: [u32; 2],
}

fn foveation_fields(f: Option<&Foveation>) -> (u32, [f32; 4], [f32; 4]) {
    match f {
        Some(f) => (
            1,
            [f.center_size[0], f.center_size[1], f.center_shift[0], f.center_shift[1]],
            [f.edge_ratio[0], f.edge_ratio[1], f.eye_size_ratio[0], f.eye_size_ratio[1]],
        ),
        None => (0, [0.0; 4], [0.0; 4]),
    }
}

impl Params {
    pub fn set_foveation(&mut self, f: Option<&Foveation>) {
        (self.foveated, self.fov_center, self.fov_edge) = foveation_fields(f);
    }
}

impl ComposeParams {
    pub fn set_foveation(&mut self, f: Option<&Foveation>) {
        (self.foveated, self.fov_center, self.fov_edge) = foveation_fields(f);
    }
}

fn output_plane_formats(out: &PixelBuffer) -> (MTLPixelFormat, MTLPixelFormat) {
    if out.is_10bit() {
        (MTLPixelFormat::R16Unorm, MTLPixelFormat::RG16Unorm)
    } else {
        (MTLPixelFormat::R8Unorm, MTLPixelFormat::RG8Unorm)
    }
}

/// OpenVR `SetSkyboxOverride` face order (Front, Back, Left, Right, Top, Bottom) mapped into
/// Metal's left-handed cube slices (+X, -X, +Y, -Y, +Z, -Z) when sampled at `(d.x, d.y, -d.z)`.
const CUBE_SLICES: [usize; 6] = [4, 5, 1, 0, 2, 3];

enum SkyboxTexture {
    Cube(Retained<ProtocolObject<dyn MTLTexture>>),
    Equirect {
        texture: Retained<ProtocolObject<dyn MTLTexture>>,
        stereo: bool,
    },
}

pub struct Renderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    /// Desktop copies go on their own queue: a copy may wait for the window server, and the
    /// frames must not wait with it.
    upload_queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pattern: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    compose: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    compose_copy: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    skybox_cube: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    skybox_equirect: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    texture_cache: CVMetalTextureCacheRef,
    /// The newest desktop capture, copied into GPU memory with mipmaps. Sampling a private copy
    /// keeps each frame from waiting on the window server, and the mipmaps keep small text from
    /// shimmering.
    desktop: Retained<ProtocolObject<dyn MTLTexture>>,
    /// The texture shown before `desktop`, reused for the next copy
    spare: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    /// The copy in flight and its target; the target replaces `desktop` once the copy is done
    upload: Option<(Upload, Retained<ProtocolObject<dyn MTLTexture>>)>,
    /// The game's skybox override, copied into a private mipmapped cube or 2D-array texture.
    /// `None` when no skybox is set (zero VRAM overhead).
    skybox: Option<SkyboxTexture>,
    /// GPU execution time of the last dispatch, in seconds
    pub last_gpu_s: f64,
    /// The time from the commit to the end of the last dispatch, in seconds
    pub last_wall_s: f64,
    /// While a dispatch waits for the GPU: the time of its commit, in milliseconds after `epoch`,
    /// plus one. Zero while none waits. A watchdog reads it (see `GpuWait`).
    waiting_since: Arc<AtomicU64>,
    epoch: Instant,
    /// For a test of the host's watch over the GPU: when one frame's command buffer starts to wait
    /// for an event that nobody signals, as on a GPU that does not come back. Only this process
    /// waits: macOS stops such a command buffer after 5 s with a timeout. No other process sees
    /// it. `CRANVR_TEST_GPU_STALL` holds the seconds from the renderer's start.
    stall_at: Option<Instant>,
    /// GPU time of desktop copies since the caller last reset it, in seconds, and their count
    pub upload_gpu_s: f64,
    pub uploads: u32,
}

struct Upload {
    commands: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    _textures: CvTextures,
    _source: PixelBuffer,
}

impl Upload {
    fn done(&self) -> bool {
        matches!(self.commands.status(), MTLCommandBufferStatus::Completed | MTLCommandBufferStatus::Error)
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if !self.done() {
            self.commands.waitUntilCompleted();
        }
    }
}

/// Releases the CoreVideo textures of one dispatch without heap allocation.
pub(crate) struct CvTextures {
    items: [CVMetalTextureRef; 6],
    len: usize,
}

impl CvTextures {
    fn new() -> Self {
        Self { items: [ptr::null_mut(); 6], len: 0 }
    }

    fn push(&mut self, texture: CVMetalTextureRef) -> Result<(), String> {
        let Some(slot) = self.items.get_mut(self.len) else {
            unsafe { CFRelease(texture) };
            return Err("too many CoreVideo textures for one dispatch".into());
        };
        *slot = texture;
        self.len += 1;
        Ok(())
    }
}

impl Drop for CvTextures {
    fn drop(&mut self) {
        for &t in &self.items[..self.len] {
            unsafe { CFRelease(t) };
        }
    }
}

/// A committed Metal compute dispatch waiting for GPU completion.
/// Dropping an unawaited dispatch blocks until the GPU finishes, so callers may not release source
/// swapchain images while the GPU still reads them.
pub struct PendingDispatch {
    commands: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    _textures: CvTextures,
    committed: Instant,
    finished: bool,
}

impl Drop for PendingDispatch {
    fn drop(&mut self) {
        if !self.finished {
            self.commands.waitUntilCompleted();
        }
    }
}

impl Renderer {
    pub fn new() -> Result<Self, String> {
        let device = MTLCreateSystemDefaultDevice().ok_or("no Metal device")?;
        let queue = device.newCommandQueue().ok_or("no command queue")?;
        let upload_queue = device.newCommandQueue().ok_or("no command queue")?;
        let source = NSString::from_str(include_str!("pattern.metal"));
        let library = device
            .newLibraryWithSource_options_error(&source, None)
            .map_err(|e| format!("shader compile failed: {e}"))?;
        let pipeline = |name: &str| {
            let function = library.newFunctionWithName(&NSString::from_str(name)).ok_or(format!("no {name} function"))?;
            device.newComputePipelineStateWithFunction_error(&function).map_err(|e| format!("{name} pipeline failed: {e}"))
        };
        let (pattern, compose, compose_copy, skybox_cube, skybox_equirect) = (
            pipeline("pattern")?,
            pipeline("compose")?,
            pipeline("compose_copy")?,
            pipeline("skybox_cube")?,
            pipeline("skybox_equirect")?,
        );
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
        if status != 0 {
            return Err(format!("CVMetalTextureCacheCreate failed: {status}"));
        }
        let desktop = mipmapped_texture(&device, 2, 2)?;
        Ok(Self {
            device,
            queue,
            upload_queue,
            pattern,
            compose,
            compose_copy,
            skybox_cube,
            skybox_equirect,
            texture_cache,
            desktop,
            spare: None,
            upload: None,
            skybox: None,
            last_gpu_s: 0.0,
            last_wall_s: 0.0,
            waiting_since: Arc::new(AtomicU64::new(0)),
            epoch: Instant::now(),
            stall_at: std::env::var("CRANVR_TEST_GPU_STALL")
                .ok()
                .and_then(|s| s.parse::<f64>().ok())
                .map(|s| Instant::now() + std::time::Duration::from_secs_f64(s)),
            upload_gpu_s: 0.0,
            uploads: 0,
        })
    }

    /// Makes new command queues on the same device. macOS may ignore the work of the old queues
    /// after GPU errors (see `gpu_health.rs`). A desktop copy in flight finishes on its old queue.
    pub fn renew_queues(&mut self) -> Result<(), String> {
        self.queue = self.device.newCommandQueue().ok_or("no command queue")?;
        self.upload_queue = self.device.newCommandQueue().ok_or("no command queue")?;
        Ok(())
    }

    /// Releases unused cached CoreVideo Metal textures. Call when swapchains, encoder pools or
    /// desktop captures end so backing IOSurfaces free at once instead of flushing every frame.
    pub fn flush_texture_cache(&mut self) {
        unsafe { CVMetalTextureCacheFlush(self.texture_cache, 0) };
    }

    /// The watch of this renderer's waits for the GPU, for a thread of its own.
    pub fn gpu_wait(&self) -> GpuWait {
        GpuWait { waiting_since: Arc::clone(&self.waiting_since), epoch: self.epoch }
    }

    /// Starts copying a new desktop capture into GPU memory, with mipmaps. Returns false and
    /// does nothing while the previous copy runs; the caller offers the capture again later.
    /// The screen shows the capture from the first render after the copy is done.
    pub fn set_desktop(&mut self, frame: &PixelBuffer) -> Result<bool, String> {
        self.finish_upload();
        if self.upload.is_some() {
            return Ok(false);
        }
        let (w, h) = (frame.width(), frame.height());
        let target = match self.spare.take().filter(|t| t.width() == w && t.height() == h) {
            Some(t) => t,
            None => mipmapped_texture(&self.device, w, h)?,
        };
        let mut keep = CvTextures::new();
        let source = cv_texture(self.texture_cache, frame, 0, MTLPixelFormat::BGRA8Unorm, w, h, &mut keep)?;
        unsafe {
            let commands = self.upload_queue.commandBuffer().ok_or("no command buffer")?;
            let blit = commands.blitCommandEncoder().ok_or("no blit encoder")?;
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &*source,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
                MTLSize { width: w, height: h, depth: 1 },
                &target,
                0,
                0,
                MTLOrigin { x: 0, y: 0, z: 0 },
            );
            blit.generateMipmapsForTexture(&target);
            blit.endEncoding();
            commands.commit();
            self.upload = Some((Upload { commands, _textures: keep, _source: frame.clone() }, target));
        }
        Ok(true)
    }

    /// Shows the copied capture once its copy is done.
    fn finish_upload(&mut self) {
        if self.upload.as_ref().is_some_and(|(u, _)| u.done()) {
            let (upload, texture) = self.upload.take().unwrap();
            self.upload_gpu_s += upload.commands.GPUEndTime() - upload.commands.GPUStartTime();
            self.uploads += 1;
            self.spare = Some(std::mem::replace(&mut self.desktop, texture));
        }
    }

    pub fn device_name(&self) -> String {
        self.device.name().to_string()
    }

    pub(crate) fn device(&self) -> &ProtocolObject<dyn MTLDevice> {
        &self.device
    }

    /// Encodes the scene shader into caller-owned `(out_y, out_uv)` Metal textures on a fresh,
    /// uncommitted command buffer so a follow-up pass (such as `EacEncoder`) can run in the same
    /// GPU submission.
    pub(crate) fn encode_render_into(
        &mut self,
        out_y: &ProtocolObject<dyn MTLTexture>,
        out_uv: &ProtocolObject<dyn MTLTexture>,
        params: &Params,
    ) -> Result<(Retained<ProtocolObject<dyn MTLCommandBuffer>>, CvTextures), RenderError> {
        self.finish_upload();
        let textures = [
            out_y as *const ProtocolObject<dyn MTLTexture>,
            out_uv as *const ProtocolObject<dyn MTLTexture>,
            &*self.desktop as *const ProtocolObject<dyn MTLTexture>,
        ];
        let commands = encode_dispatch(&self.device, &self.queue, &mut self.stall_at, &self.pattern, &textures, bytes_of(params), [out_y.width(), out_y.height()])?;
        Ok((commands, CvTextures::new()))
    }

    /// Encodes game frame composition into caller-owned `(out_y, out_uv)` Metal textures on a
    /// fresh, uncommitted command buffer.
    pub(crate) fn encode_compose_into(
        &mut self,
        out_y: &ProtocolObject<dyn MTLTexture>,
        out_uv: &ProtocolObject<dyn MTLTexture>,
        left: &PixelBuffer,
        right: &PixelBuffer,
        params: &ComposeParams,
    ) -> Result<(Retained<ProtocolObject<dyn MTLCommandBuffer>>, CvTextures), RenderError> {
        let (w, h) = (out_y.width(), out_y.height());
        let mut keep = CvTextures::new();
        let (src_left, src_right) = if w <= params.eye_w as usize && params.eye_offset < 2 {
            let src = if params.eye_offset == 0 { left } else { right };
            let tex = cv_texture(self.texture_cache, src, 0, MTLPixelFormat::BGRA8Unorm, src.width(), src.height(), &mut keep)?;
            (tex, tex)
        } else if left.raw() == right.raw() {
            let tex = cv_texture(self.texture_cache, left, 0, MTLPixelFormat::BGRA8Unorm, left.width(), left.height(), &mut keep)?;
            (tex, tex)
        } else {
            let l = cv_texture(self.texture_cache, left, 0, MTLPixelFormat::BGRA8Unorm, left.width(), left.height(), &mut keep)?;
            let r = cv_texture(self.texture_cache, right, 0, MTLPixelFormat::BGRA8Unorm, right.width(), right.height(), &mut keep)?;
            (l, r)
        };
        let pipeline = if can_direct_copy_size(w, h, left, right, params) {
            &self.compose_copy
        } else {
            &self.compose
        };
        let textures = [out_y as *const ProtocolObject<dyn MTLTexture>, out_uv as *const ProtocolObject<dyn MTLTexture>, src_left, src_right];
        let commands = encode_dispatch(&self.device, &self.queue, &mut self.stall_at, pipeline, &textures, bytes_of(params), [w, h])?;
        Ok((commands, keep))
    }

    /// Encodes the loaded skybox override into caller-owned `(out_y, out_uv)` Metal textures on a
    /// fresh, uncommitted command buffer.
    pub(crate) fn encode_skybox_into(
        &mut self,
        out_y: &ProtocolObject<dyn MTLTexture>,
        out_uv: &ProtocolObject<dyn MTLTexture>,
        params: &Params,
    ) -> Result<(Retained<ProtocolObject<dyn MTLCommandBuffer>>, CvTextures), RenderError> {
        let (w, h) = (out_y.width(), out_y.height());
        let commands = match &self.skybox {
            Some(SkyboxTexture::Cube(sky)) => {
                let textures = [out_y as *const ProtocolObject<dyn MTLTexture>, out_uv as *const ProtocolObject<dyn MTLTexture>, &**sky as *const ProtocolObject<dyn MTLTexture>];
                encode_dispatch(&self.device, &self.queue, &mut self.stall_at, &self.skybox_cube, &textures, bytes_of(params), [w, h])?
            }
            Some(SkyboxTexture::Equirect { texture, stereo }) => {
                let mut p = *params;
                p.scene = u32::from(*stereo);
                let textures = [out_y as *const ProtocolObject<dyn MTLTexture>, out_uv as *const ProtocolObject<dyn MTLTexture>, &**texture as *const ProtocolObject<dyn MTLTexture>];
                encode_dispatch(&self.device, &self.queue, &mut self.stall_at, &self.skybox_equirect, &textures, bytes_of(&p), [w, h])?
            }
            None => return Err(RenderError::Setup("no skybox override loaded".into())),
        };
        Ok((commands, CvTextures::new()))
    }

    /// Commits `commands`, waits for completion, records wall/GPU timings, and keeps `keep` alive
    /// until the GPU finishes.
    pub(crate) fn commit_and_wait(
        &mut self,
        commands: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
        keep: CvTextures,
        committed: Instant,
    ) -> Result<(), RenderError> {
        commands.commit();
        self.finish(PendingDispatch { commands, _textures: keep, committed, finished: false })
    }

    /// Commits drawing the scene into `out`. Call [`Self::finish`] before handing `out` to the encoder.
    pub fn begin_render(&mut self, out: &PixelBuffer, params: &Params) -> Result<PendingDispatch, RenderError> {
        self.finish_upload();
        let (w, h) = (out.width(), out.height());
        let (y_fmt, uv_fmt) = output_plane_formats(out);
        let mut keep = CvTextures::new();
        let textures = [
            cv_texture(self.texture_cache, out, 0, y_fmt, w, h, &mut keep)?,
            cv_texture(self.texture_cache, out, 1, uv_fmt, w / 2, h / 2, &mut keep)?,
            &*self.desktop as *const ProtocolObject<dyn MTLTexture>,
        ];
        commit_dispatch(&self.device, &self.queue, &mut self.stall_at, Dispatch {
            pipeline: &self.pattern,
            textures: &textures,
            params: bytes_of(params),
            size: [w, h],
            keep,
        })
    }

    /// Draws the scene into `out` and waits for the GPU. The screen in `params` shows the last
    /// image given to `set_desktop`.
    #[cfg(test)]
    pub fn render(&mut self, out: &PixelBuffer, params: &Params) -> Result<(), RenderError> {
        let pending = self.begin_render(out, params)?;
        self.finish(pending)
    }

    /// Commits copying the game eye(s) into `out`. Call [`Self::finish`] before reading `out` or
    /// returning the game's swapchain images.
    pub fn begin_compose(&mut self, out: &PixelBuffer, left: &PixelBuffer, right: &PixelBuffer, params: &ComposeParams) -> Result<PendingDispatch, RenderError> {
        let (w, h) = (out.width(), out.height());
        let (y_fmt, uv_fmt) = output_plane_formats(out);
        let mut keep = CvTextures::new();
        let out_y = cv_texture(self.texture_cache, out, 0, y_fmt, w, h, &mut keep)?;
        let out_uv = cv_texture(self.texture_cache, out, 1, uv_fmt, w / 2, h / 2, &mut keep)?;
        // BGRA8Unorm, not the sRGB format: the shader wants the stored display values.
        let (src_left, src_right) = if w <= params.eye_w as usize && params.eye_offset < 2 {
            let src = if params.eye_offset == 0 { left } else { right };
            let tex = cv_texture(self.texture_cache, src, 0, MTLPixelFormat::BGRA8Unorm, src.width(), src.height(), &mut keep)?;
            (tex, tex)
        } else if left.raw() == right.raw() {
            let tex = cv_texture(self.texture_cache, left, 0, MTLPixelFormat::BGRA8Unorm, left.width(), left.height(), &mut keep)?;
            (tex, tex)
        } else {
            let l = cv_texture(self.texture_cache, left, 0, MTLPixelFormat::BGRA8Unorm, left.width(), left.height(), &mut keep)?;
            let r = cv_texture(self.texture_cache, right, 0, MTLPixelFormat::BGRA8Unorm, right.width(), right.height(), &mut keep)?;
            (l, r)
        };
        let pipeline = if can_direct_copy(out, left, right, params) {
            &self.compose_copy
        } else {
            &self.compose
        };
        let textures = [out_y, out_uv, src_left, src_right];
        commit_dispatch(&self.device, &self.queue, &mut self.stall_at, Dispatch {
            pipeline,
            textures: &textures,
            params: bytes_of(params),
            size: [w, h],
            keep,
        })
    }

    /// Copies the two eyes of a game frame into `out` and waits for the GPU. After this returns,
    /// the game may reuse its images.
    #[cfg(test)]
    pub fn compose(&mut self, out: &PixelBuffer, left: &PixelBuffer, right: &PixelBuffer, params: &ComposeParams) -> Result<(), RenderError> {
        let pending = self.begin_compose(out, left, right, params)?;
        self.finish(pending)
    }

    pub fn has_skybox(&self) -> bool {
        self.skybox.is_some()
    }

    pub fn clear_skybox(&mut self) {
        self.skybox = None;
    }

    /// Copies the game's skybox override faces into a private mipmapped Metal texture and waits
    /// for the copy to finish, so the source swapchain images can be released immediately.
    pub fn set_skybox(&mut self, layout: SkyboxLayout, images: &[PixelBuffer]) -> Result<(), String> {
        if images.len() != layout.face_count() {
            return Err(format!("skybox {:?} expects {} face(s), got {}", layout, layout.face_count(), images.len()));
        }
        let (target, copy_w, copy_h, slices): (Retained<ProtocolObject<dyn MTLTexture>>, usize, usize, &[usize]) = match layout {
            SkyboxLayout::Cube => {
                let side = images.iter().map(|img| img.width().min(img.height())).min().unwrap_or(0);
                if side == 0 {
                    return Err("skybox cube face has zero dimension".into());
                }
                (skybox_cube_texture(&self.device, side)?, side, side, &CUBE_SLICES)
            }
            SkyboxLayout::Equirect | SkyboxLayout::EquirectStereo => {
                let w = images.iter().map(PixelBuffer::width).min().unwrap_or(0);
                let h = images.iter().map(PixelBuffer::height).min().unwrap_or(0);
                if w == 0 || h == 0 {
                    return Err("skybox equirect texture has zero dimension".into());
                }
                static ARRAY_SLICES: [usize; 2] = [0, 1];
                (skybox_array_texture(&self.device, w, h, images.len())?, w, h, &ARRAY_SLICES[..images.len()])
            }
        };

        let mut keep = CvTextures::new();
        let mut sources = [ptr::null(); 6];
        for (slot, img) in sources.iter_mut().zip(images) {
            *slot = cv_texture(self.texture_cache, img, 0, MTLPixelFormat::BGRA8Unorm, img.width(), img.height(), &mut keep)?;
        }

        let gpu_error = unsafe {
            let commands = self.queue.commandBuffer().ok_or("no command buffer")?;
            let blit = commands.blitCommandEncoder().ok_or("no blit encoder")?;
            for (&source, &dst_slice) in sources[..images.len()].iter().zip(slices.iter()) {
                blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                    &*source,
                    0,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                    MTLSize { width: copy_w, height: copy_h, depth: 1 },
                    &target,
                    dst_slice,
                    0,
                    MTLOrigin { x: 0, y: 0, z: 0 },
                );
            }
            blit.generateMipmapsForTexture(&target);
            blit.endEncoding();
            commands.commit();
            commands.waitUntilCompleted();
            commands.error().map(|e| e.localizedDescription().to_string())
        };
        drop(keep);
        unsafe { CVMetalTextureCacheFlush(self.texture_cache, 0) };
        if let Some(err) = gpu_error {
            return Err(format!("skybox copy GPU error: {err}"));
        }
        self.skybox = Some(match layout {
            SkyboxLayout::Cube => SkyboxTexture::Cube(target),
            SkyboxLayout::Equirect => SkyboxTexture::Equirect { texture: target, stereo: false },
            SkyboxLayout::EquirectStereo => SkyboxTexture::Equirect { texture: target, stereo: true },
        });
        Ok(())
    }

    /// Commits drawing the loaded skybox override around the head into `out`.
    pub fn begin_render_skybox(&mut self, out: &PixelBuffer, params: &Params) -> Result<PendingDispatch, RenderError> {
        let (w, h) = (out.width(), out.height());
        let (y_fmt, uv_fmt) = output_plane_formats(out);
        let mut keep = CvTextures::new();
        let out_y = cv_texture(self.texture_cache, out, 0, y_fmt, w, h, &mut keep)?;
        let out_uv = cv_texture(self.texture_cache, out, 1, uv_fmt, w / 2, h / 2, &mut keep)?;
        match &self.skybox {
            Some(SkyboxTexture::Cube(sky)) => {
                let textures = [out_y, out_uv, &**sky as *const ProtocolObject<dyn MTLTexture>];
                commit_dispatch(&self.device, &self.queue, &mut self.stall_at, Dispatch {
                    pipeline: &self.skybox_cube,
                    textures: &textures,
                    params: bytes_of(params),
                    size: [w, h],
                    keep,
                })
            }
            Some(SkyboxTexture::Equirect { texture, stereo }) => {
                let mut p = *params;
                p.scene = u32::from(*stereo);
                let textures = [out_y, out_uv, &**texture as *const ProtocolObject<dyn MTLTexture>];
                commit_dispatch(&self.device, &self.queue, &mut self.stall_at, Dispatch {
                    pipeline: &self.skybox_equirect,
                    textures: &textures,
                    params: bytes_of(&p),
                    size: [w, h],
                    keep,
                })
            }
            None => Err(RenderError::Setup("no skybox override loaded".into())),
        }
    }

    /// Draws the loaded skybox override around the head into `out` and waits for the GPU.
    #[cfg(test)]
    pub fn render_skybox(&mut self, out: &PixelBuffer, params: &Params) -> Result<(), RenderError> {
        let pending = self.begin_render_skybox(out, params)?;
        self.finish(pending)
    }

    /// Waits for a committed dispatch to finish on the GPU and records its timings.
    pub fn finish(&mut self, mut pending: PendingDispatch) -> Result<(), RenderError> {
        let wait_ms = pending.committed.duration_since(self.epoch).as_millis() as u64 + 1;
        self.waiting_since.store(wait_ms, Ordering::Relaxed);
        pending.commands.waitUntilCompleted();
        pending.finished = true;
        self.waiting_since.store(0, Ordering::Relaxed);
        self.last_wall_s = pending.committed.elapsed().as_secs_f64();
        self.last_gpu_s = pending.commands.GPUEndTime() - pending.commands.GPUStartTime();
        match pending.commands.error() {
            Some(e) => Err(RenderError::Gpu(GpuError {
                code: e.code() as usize,
                text: e.localizedDescription().to_string(),
                wall_ms: self.last_wall_s * 1000.0,
                gpu_ms: self.last_gpu_s * 1000.0,
            })),
            None => Ok(()),
        }
    }
}

fn cv_texture(
    cache: CVMetalTextureCacheRef,
    buffer: &PixelBuffer,
    plane: usize,
    format: MTLPixelFormat,
    w: usize,
    h: usize,
    keep: &mut CvTextures,
) -> Result<*const ProtocolObject<dyn MTLTexture>, String> {
    let mut texture = ptr::null_mut();
    let status = unsafe {
        CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault, cache, buffer.raw(), ptr::null(), format.0, w, h, plane, &mut texture)
    };
    if status != 0 || texture.is_null() {
        return Err(format!("no Metal texture for plane {plane}: {status}"));
    }
    keep.push(texture)?;
    Ok(unsafe { CVMetalTextureGetTexture(texture) } as *const ProtocolObject<dyn MTLTexture>)
}

struct Dispatch<'a> {
    pipeline: &'a ProtocolObject<dyn MTLComputePipelineState>,
    textures: &'a [*const ProtocolObject<dyn MTLTexture>],
    params: &'a [u8],
    size: [usize; 2],
    keep: CvTextures,
}

fn encode_dispatch(
    device: &ProtocolObject<dyn MTLDevice>,
    queue: &ProtocolObject<dyn MTLCommandQueue>,
    stall_at: &mut Option<Instant>,
    pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
    textures: &[*const ProtocolObject<dyn MTLTexture>],
    params: &[u8],
    size: [usize; 2],
) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>, RenderError> {
    let [w, h] = size;
    unsafe {
        let commands = queue.commandBuffer().ok_or("no command buffer")?;
        if stall_at.is_some_and(|at| Instant::now() >= at) {
            *stall_at = None;
            let never = device.newSharedEvent().ok_or("no shared event")?;
            log::warn!("Render: a test makes this frame wait for an event that nobody signals");
            commands.encodeWaitForEvent_value(ProtocolObject::from_ref(&*never), 1);
        }
        let encoder = commands.computeCommandEncoder().ok_or("no compute encoder")?;
        encoder.setComputePipelineState(pipeline);
        for (i, t) in textures.iter().enumerate() {
            encoder.setTexture_atIndex(Some(&**t), i);
        }
        encoder.setBytes_length_atIndex(
            NonNull::new(params.as_ptr() as *mut c_void).unwrap(),
            params.len(),
            0,
        );
        let grid = MTLSize { width: w.div_ceil(2), height: h.div_ceil(2), depth: 1 };
        encoder.dispatchThreads_threadsPerThreadgroup(grid, MTLSize { width: 16, height: 16, depth: 1 });
        encoder.endEncoding();
        Ok(commands)
    }
}

fn commit_dispatch(
    device: &ProtocolObject<dyn MTLDevice>,
    queue: &ProtocolObject<dyn MTLCommandQueue>,
    stall_at: &mut Option<Instant>,
    dispatch: Dispatch<'_>,
) -> Result<PendingDispatch, RenderError> {
    let commands = encode_dispatch(device, queue, stall_at, dispatch.pipeline, dispatch.textures, dispatch.params, dispatch.size)?;
    let committed = Instant::now();
    commands.commit();
    Ok(PendingDispatch { commands, _textures: dispatch.keep, committed, finished: false })
}

fn fov_matches(a: [f32; 4], b: [f32; 4]) -> bool {
    let span_x = (b[1] - b[0]).abs();
    let span_y = (b[2] - b[3]).abs();
    if span_x <= 1e-6 || span_y <= 1e-6 {
        return false;
    }
    (a[0] - b[0]).abs() <= 1e-5 * span_x
        && (a[1] - b[1]).abs() <= 1e-5 * span_x
        && (a[2] - b[2]).abs() <= 1e-5 * span_y
        && (a[3] - b[3]).abs() <= 1e-5 * span_y
}

fn eye_is_identity(src: &PixelBuffer, eye: usize, params: &ComposeParams) -> bool {
    src.width() == params.eye_w as usize
        && src.height() == params.eye_h as usize
        && params.src_rect[eye] == [0.0, 0.0, 1.0, 1.0]
        && fov_matches(params.fov[eye], params.src_fov[eye])
}

fn can_direct_copy(out: &PixelBuffer, left: &PixelBuffer, right: &PixelBuffer, params: &ComposeParams) -> bool {
    can_direct_copy_size(out.width(), out.height(), left, right, params)
}

fn can_direct_copy_size(out_w: usize, out_h: usize, left: &PixelBuffer, right: &PixelBuffer, params: &ComposeParams) -> bool {
    let eye_w = params.eye_w as usize;
    let eye_h = params.eye_h as usize;
    if params.foveated != 0
        || eye_w == 0
        || eye_h == 0
        || !eye_w.is_multiple_of(2)
        || !eye_h.is_multiple_of(2)
        || !out_w.is_multiple_of(2)
        || out_h != eye_h
        || out_w > eye_w * 2
    {
        return false;
    }
    if out_w <= eye_w {
        match params.eye_offset {
            0 => eye_is_identity(left, 0, params),
            1 => eye_is_identity(right, 1, params),
            _ => false,
        }
    } else {
        params.eye_offset == 0 && eye_is_identity(left, 0, params) && eye_is_identity(right, 1, params)
    }
}

/// Tells how long a dispatch of a renderer has waited for the GPU, from any thread.
pub struct GpuWait {
    waiting_since: Arc<AtomicU64>,
    epoch: Instant,
}

impl GpuWait {
    /// How long the dispatch that waits now has waited, or `None` while none waits.
    pub fn waited(&self) -> Option<std::time::Duration> {
        match self.waiting_since.load(Ordering::Relaxed) {
            0 => None,
            since => Some(self.epoch.elapsed().saturating_sub(std::time::Duration::from_millis(since - 1))),
        }
    }
}

fn mipmapped_texture(device: &ProtocolObject<dyn MTLDevice>, w: usize, h: usize) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, String> {
    unsafe {
        let d = MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(MTLPixelFormat::BGRA8Unorm, w, h, true);
        d.setStorageMode(MTLStorageMode::Private);
        d.setUsage(MTLTextureUsage::ShaderRead);
        device.newTextureWithDescriptor(&d).ok_or_else(|| format!("no {w}x{h} desktop texture"))
    }
}

fn skybox_cube_texture(device: &ProtocolObject<dyn MTLDevice>, side: usize) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, String> {
    unsafe {
        let d = MTLTextureDescriptor::textureCubeDescriptorWithPixelFormat_size_mipmapped(MTLPixelFormat::BGRA8Unorm, side, true);
        d.setStorageMode(MTLStorageMode::Private);
        d.setUsage(MTLTextureUsage::ShaderRead);
        device.newTextureWithDescriptor(&d).ok_or_else(|| format!("no {side}x{side} skybox cube texture"))
    }
}

fn skybox_array_texture(device: &ProtocolObject<dyn MTLDevice>, w: usize, h: usize, layers: usize) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, String> {
    unsafe {
        let d = MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(MTLPixelFormat::BGRA8Unorm, w, h, true);
        d.setTextureType(MTLTextureType::Type2DArray);
        d.setArrayLength(layers);
        d.setStorageMode(MTLStorageMode::Private);
        d.setUsage(MTLTextureUsage::ShaderRead);
        device.newTextureWithDescriptor(&d).ok_or_else(|| format!("no {w}x{h}x{layers} skybox texture"))
    }
}

#[cfg(test)]
#[path = "tests/render_skybox.rs"]
mod skybox_tests;

#[cfg(test)]
#[path = "tests/render_compose.rs"]
mod compose_fast_tests;

fn bytes_of<T: Copy>(value: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts(value as *const T as *const u8, std::mem::size_of::<T>()) }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe { CFRelease(self.texture_cache) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranvr_vt::{Encoder, EncoderConfig, KEY_EVERY};
    use std::sync::mpsc;

    fn identity_params(eye_w: u32, eye_h: u32) -> Params {
        Params {
            fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
            head_q: [0.0, 0.0, 0.0, 1.0],
            head_p: [0.0, 1.6, 0.0, 0.0],
            eye_q: [[0.0, 0.0, 0.0, 1.0]; 2],
            eye_p: [[-0.032, 0.0, 0.0, 0.0], [0.032, 0.0, 0.0, 0.0]],
            eye_w,
            eye_h,
            full_range: 1,
            ..Default::default()
        }
    }

    /// With foveation the badges move to where the client unwarps them.
    #[test]
    fn foveated_badges_land_where_the_client_unwarps_them() {
        use cranvr_common::foveation::{view_to_frame, FoveationConfig};
        let f = Foveation::new([1024, 1088], &FoveationConfig::default());
        let (eye_w, eye_h) = (f.optimized[0], f.optimized[1]);
        let (tx, _rx) = mpsc::channel();
        let config = EncoderConfig { width: eye_w * 2, height: eye_h, fps: 90.0, bitrate_bps: 10_000_000, full_range: true, strict_rate: false, key_every: Some(KEY_EVERY), max_qp: None, real_time: true, chroma_location: cranvr_vt::ChromaLocation::Center, bit_depth: cranvr_vt::BitDepth::Eight };
        let encoder = Encoder::new(&config, tx).expect("encoder");
        let mut buffer = encoder.pixel_buffer().expect("buffer");
        let mut params = identity_params(eye_w, eye_h);
        params.set_foveation(Some(&f));
        Renderer::new().expect("renderer").render(&buffer, &params).expect("render");
        let (w, h) = (buffer.width() as f32, buffer.height() as f32);
        buffer.with_planes_mut(|_, _, uv, uvs| {
            let chroma_at = |p: [f32; 2]| {
                let (x, y) = ((p[0] * w) as usize, (p[1] * h) as usize);
                (uv[(y / 2) * uvs + (x / 2) * 2], uv[(y / 2) * uvs + (x / 2) * 2 + 1])
            };
            let (cb_l, cr_l) = chroma_at(view_to_frame(Some(&f), 0, [0.11, 0.5]));
            let (cb_r, cr_r) = chroma_at(view_to_frame(Some(&f), 1, [0.11, 0.5]));
            assert!(cr_l > 200 && cb_l < 128, "left badge cb {cb_l} cr {cr_l}");
            assert!(cb_r > 200 && cr_r < 128, "right badge cb {cb_r} cr {cr_r}");
        });
    }

    /// The luma of the left eye of an encoded frame, `eye_w` pixels wide, as rows.
    fn left_luma(buffer: &mut PixelBuffer, eye_w: usize, eye_h: usize) -> Vec<f32> {
        buffer.with_planes_mut(|y, ys, _, _| (0..eye_h).flat_map(|row| (0..eye_w).map(move |x| (row, x))).map(|(row, x)| f32::from(y[row * ys + x]) / 255.0).collect())
    }

    /// A game's thin line in the compressed edge of a foveated frame stays continuous. The test
    /// paints a line of one pixel across the top left of the game's eye image, composes the
    /// frame with the default foveation and follows the line through the encoded picture. A
    /// compose that takes one sample for each encoded pixel misses the line in some columns,
    /// which the headset unwarps into a row of dots.
    #[test]
    fn a_thin_game_line_stays_continuous_in_the_compressed_edge() {
        use cranvr_common::foveation::FoveationConfig;
        let eye = [1680usize, 1760];
        let f = Foveation::new([eye[0] as u32, eye[1] as u32], &FoveationConfig::default());
        let (ow, oh) = (f.optimized[0] as usize, f.optimized[1] as usize);
        // The line y = 60 + 0.37 x, one pixel thick in the game's image
        let line = |x: usize| 60.0 + 0.37 * x as f32;
        let paint = |buffer: &mut PixelBuffer| {
            buffer.with_bgra_mut(|data, stride| {
                for y in 0..eye[1] {
                    for x in 0..eye[0] {
                        let on = (y as f32 + 0.5 - line(x)).abs() < 0.5 * (1.0 + 0.37f32 * 0.37).sqrt();
                        let v = if on { 255 } else { 40 };
                        data[y * stride + x * 4..y * stride + x * 4 + 4].copy_from_slice(&[v, v, v, 255]);
                    }
                }
            });
        };
        let (mut left, mut right) = (PixelBuffer::new_bgra_shared(eye[0], eye[1]).unwrap(), PixelBuffer::new_bgra_shared(eye[0], eye[1]).unwrap());
        paint(&mut left);
        paint(&mut right);
        let (tx, _rx) = mpsc::channel();
        let config = EncoderConfig { width: ow as u32 * 2, height: oh as u32, fps: 90.0, bitrate_bps: 10_000_000, full_range: true, strict_rate: false, key_every: Some(KEY_EVERY), max_qp: None, real_time: true, chroma_location: cranvr_vt::ChromaLocation::Center, bit_depth: cranvr_vt::BitDepth::Eight };
        let encoder = Encoder::new(&config, tx).expect("encoder");
        let mut buffer = encoder.pixel_buffer().expect("buffer");
        let mut params = ComposeParams {
            fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
            src_fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
            src_rect: [[0.0, 0.0, 1.0, 1.0]; 2],
            eye_w: ow as u32,
            eye_h: oh as u32,
            full_range: 1,
            ..Default::default()
        };
        params.set_foveation(Some(&f));
        let mut renderer = Renderer::new().expect("renderer");
        let mut gpu = 0.0;
        for round in 0..40 {
            renderer.compose(&buffer, &left, &right, &params).expect("compose");
            if round >= 20 {
                gpu += renderer.last_gpu_s / 20.0;
            }
        }
        let encoded = left_luma(&mut buffer, ow, oh);
        // Follow the line over the view columns 30 to 330, where the vertical compression is the
        // edge ratio of 5: for each encoded column, the brightest pixel near where the line lies
        let mut peaks = Vec::new();
        for view_x in (30..330).step_by(2) {
            let e = f.view_to_encoded([(view_x as f32 + 0.5) / eye[0] as f32, line(view_x) / eye[1] as f32]);
            let (cx, cy) = ((e[0] * ow as f32) as usize, (e[1] * oh as f32) as usize);
            let peak = (cy.saturating_sub(2)..=(cy + 2).min(oh - 1)).map(|y| encoded[y * ow + cx]).fold(0.0f32, f32::max);
            peaks.push(peak);
        }
        let mean = peaks.iter().sum::<f32>() / peaks.len() as f32;
        let least = peaks.iter().copied().fold(f32::MAX, f32::min);
        let background = 40.0 / 255.0;
        println!("thin line in the encoded edge: mean peak {mean:.3}, least {least:.3}, background {background:.3}, compose GPU time {:.2} ms", gpu * 1e3);
        // One sample per pixel leaves columns without the line: its least peak is the background
        assert!(least > background + 0.25 * (mean - background), "the line breaks up: mean {mean}, least {least}");
    }

    /// Renders into a real encoder buffer and checks the eye badges and the floor on the CPU.
    #[test]
    fn renders_badges_and_floor() {
        let (eye_w, eye_h) = (256u32, 256u32);
        let (tx, _rx) = mpsc::channel();
        let config = EncoderConfig { width: eye_w * 2, height: eye_h, fps: 90.0, bitrate_bps: 10_000_000, full_range: true, strict_rate: false, key_every: Some(KEY_EVERY), max_qp: None, real_time: true, chroma_location: cranvr_vt::ChromaLocation::Center, bit_depth: cranvr_vt::BitDepth::Eight };
        let encoder = Encoder::new(&config, tx).expect("encoder");
        let mut buffer = encoder.pixel_buffer().expect("buffer");
        let mut renderer = Renderer::new().expect("renderer");
        renderer.render(&buffer, &identity_params(eye_w, eye_h)).expect("render");
        let w = buffer.width();
        buffer.with_planes_mut(|y, ys, uv, uvs| {
            let chroma_at = |x: usize, row: usize| (uv[(row / 2) * uvs + (x / 2) * 2], uv[(row / 2) * uvs + (x / 2) * 2 + 1]);
            // badge centers: u = 0.11, v = 0.5 in each eye
            let (cb_l, cr_l) = chroma_at((0.11 * eye_w as f32) as usize, eye_h as usize / 2);
            let (cb_r, cr_r) = chroma_at(eye_w as usize + (0.11 * eye_w as f32) as usize, eye_h as usize / 2);
            assert!(cr_l > 200 && cb_l < 128, "left badge cb {cb_l} cr {cr_l}");
            assert!(cb_r > 200 && cr_r < 128, "right badge cb {cb_r} cr {cr_r}");
            // bottom middle of the left eye looks down at the floor: gray, so chroma near 128
            let (cb_f, cr_f) = chroma_at(eye_w as usize / 2, eye_h as usize - 4);
            assert!((cb_f as i32 - 128).abs() < 40 && (cr_f as i32 - 128).abs() < 40, "floor cb {cb_f} cr {cr_f}");
            assert!(y[(eye_h as usize - 4) * ys + w / 4] > 30, "floor is lit");
        });
    }

    /// The desktop scene: a green desktop on a screen straight ahead fills the middle of each
    /// eye, and the eye badges are gone.
    #[test]
    fn renders_desktop_screen() {
        let (eye_w, eye_h) = (256u32, 256u32);
        let (tx, _rx) = mpsc::channel();
        let config = EncoderConfig { width: eye_w * 2, height: eye_h, fps: 90.0, bitrate_bps: 10_000_000, full_range: true, strict_rate: false, key_every: Some(KEY_EVERY), max_qp: None, real_time: true, chroma_location: cranvr_vt::ChromaLocation::Center, bit_depth: cranvr_vt::BitDepth::Eight };
        let encoder = Encoder::new(&config, tx).expect("encoder");
        let mut buffer = encoder.pixel_buffer().expect("buffer");
        let mut desktop = PixelBuffer::new_bgra(64, 40).expect("desktop");
        desktop.with_bgra_mut(|data, stride| {
            for row in 0..40 {
                for x in 0..64 {
                    data[row * stride + x * 4..row * stride + x * 4 + 4].copy_from_slice(&[20, 220, 20, 255]);
                }
            }
        });
        let mut params = identity_params(eye_w, eye_h);
        params.scene = 1;
        params.screen = [[0.0, 1.6, -1.4, 1.0], [1.1, 0.0, 0.0, 0.0], [0.0, 0.69, 0.0, 0.0]];
        let mut renderer = Renderer::new().expect("renderer");
        assert!(renderer.set_desktop(&desktop).expect("desktop upload"));
        // wait for the copy, so the render shows it
        renderer.upload.as_ref().unwrap().0.commands.waitUntilCompleted();
        renderer.render(&buffer, &params).expect("render");
        buffer.with_planes_mut(|y, ys, uv, uvs| {
            let chroma_at = |x: usize, row: usize| (uv[(row / 2) * uvs + (x / 2) * 2], uv[(row / 2) * uvs + (x / 2) * 2 + 1]);
            for eye in 0..2 {
                let x = eye * eye_w as usize + eye_w as usize / 2;
                let (cb, cr) = chroma_at(x, eye_h as usize / 2);
                assert!(cb < 100 && cr < 100 && y[(eye_h as usize / 2) * ys + x] > 120, "eye {eye}: screen middle cb {cb} cr {cr}");
            }
            let (cb, cr) = chroma_at((0.11 * eye_w as f32) as usize, eye_h as usize / 2);
            assert!(cr < 160, "no red badge in the desktop scene: cb {cb} cr {cr}");
        });
    }
}

#[cfg(test)]
mod compose_tests {
    use super::*;
    use cranvr_common::foveation::{view_to_frame, FoveationConfig};
    use cranvr_vt::{Encoder, EncoderConfig, KEY_EVERY};
    use std::sync::mpsc;

    fn solid(w: usize, h: usize, bgra: [u8; 4]) -> PixelBuffer {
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

    /// Two game eyes (red left, blue right) composed into a foveated frame. The game rendered a
    /// wider field of view than the stream, so the frame must show only the matching middle.
    #[test]
    fn composes_game_eyes_with_foveation_and_fov_remap() {
        let f = Foveation::new([1024, 1088], &FoveationConfig::default());
        let (tx, _rx) = mpsc::channel();
        let config = EncoderConfig { width: f.optimized[0] * 2, height: f.optimized[1], fps: 90.0, bitrate_bps: 10_000_000, full_range: true, strict_rate: false, key_every: Some(KEY_EVERY), max_qp: None, real_time: true, chroma_location: cranvr_vt::ChromaLocation::Center, bit_depth: cranvr_vt::BitDepth::Eight };
        let encoder = Encoder::new(&config, tx).expect("encoder");
        let mut out = encoder.pixel_buffer().expect("out");
        // left eye: red with a green right half, so the test can see where the remap samples
        let mut left = solid(512, 512, [0, 0, 255, 255]);
        left.with_bgra_mut(|data, stride| {
            for row in 0..512 {
                for x in 256..512 {
                    data[row * stride + x * 4..row * stride + x * 4 + 4].copy_from_slice(&[0, 255, 0, 255]);
                }
            }
        });
        let right = solid(512, 512, [255, 0, 0, 255]);
        let mut p = ComposeParams {
            fov: [[-1.0, 1.0, 1.0, -1.0]; 2],
            // the game rendered twice as wide: tan 2 on each side
            src_fov: [[-2.0, 2.0, 2.0, -2.0]; 2],
            src_rect: [[0.0, 0.0, 1.0, 1.0]; 2],
            eye_w: f.optimized[0],
            eye_h: f.optimized[1],
            full_range: 1,
            ..Default::default()
        };
        p.set_foveation(Some(&f));
        Renderer::new().expect("renderer").compose(&out, &left, &right, &p).expect("compose");
        let (w, h) = (out.width() as f32, out.height() as f32);
        out.with_planes_mut(|_, _, uv, uvs| {
            let at = |eye, view: [f32; 2]| {
                let q = view_to_frame(Some(&f), eye, view);
                let (x, y) = ((q[0] * w) as usize, (q[1] * h) as usize);
                (uv[(y / 2) * uvs + (x / 2) * 2], uv[(y / 2) * uvs + (x / 2) * 2 + 1])
            };
            // stream view x 0.3 is tan -0.4, which is source x 0.4: still in the red half
            let (cb, cr) = at(0, [0.3, 0.5]);
            assert!(cr > 200 && cb < 128, "left eye, left side: cb {cb} cr {cr}");
            // stream view x 0.7 is tan 0.4, source x 0.6: the green half (both chroma low)
            let (cb, cr) = at(0, [0.7, 0.5]);
            assert!(cr < 100 && cb < 100, "left eye, right side: cb {cb} cr {cr}");
            let (cb, cr) = at(1, [0.5, 0.5]);
            assert!(cb > 200 && cr < 128, "right eye: cb {cb} cr {cr}");
        });
    }
}
