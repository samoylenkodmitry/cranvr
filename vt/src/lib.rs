//! HEVC encode and decode with VideoToolbox, in the form of the stream: Annex-B frames, with the
//! VPS, SPS and PPS of each IDR frame returned apart from the frame data.

pub mod adaptive_qp;
pub mod ffi;

use ffi::*;
use std::{
    collections::VecDeque,
    ffi::c_void,
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::Sender,
        Mutex,
    },
    time::{Duration, Instant},
};

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// One NV12 frame from the encoder's pool. The Metal renderer writes into it.
pub struct PixelBuffer(CVPixelBufferRef);

// CVPixelBuffer is reference counted and safe to pass between threads.
unsafe impl Send for PixelBuffer {}

impl PixelBuffer {
    /// Wraps a CVPixelBuffer that the caller already owns (+1 retained) without retaining it again.
    ///
    /// # Safety
    /// `raw` must be a valid, non-null `CVPixelBufferRef` whose ownership (+1 retain count) is
    /// transferred to the returned `PixelBuffer`.
    pub unsafe fn adopt_raw(raw: CVPixelBufferRef) -> Self {
        Self(raw)
    }

    pub fn raw(&self) -> CVPixelBufferRef {
        self.0
    }

    /// Wraps a BGRA IOSurface that another process shares by its global ID (a game's swapchain
    /// image under Wine). IDs are global and can be reused, so the caller checks the size.
    pub fn from_iosurface_id(id: u32) -> Option<Self> {
        unsafe {
            let surface = IOSurfaceLookup(id);
            if surface.is_null() {
                return None;
            }
            let mut buffer = ptr::null_mut();
            let status = CVPixelBufferCreateWithIOSurface(
                kCFAllocatorDefault,
                surface,
                ptr::null(),
                &mut buffer,
            );
            CFRelease(surface);
            if status != 0 || buffer.is_null() {
                return None;
            }
            Some(PixelBuffer(buffer))
        }
    }

    /// A new IOSurface-backed BGRA buffer that Metal can use.
    pub fn new_bgra(width: usize, height: usize) -> Option<Self> {
        Self::bgra(width, height, false)
    }

    /// Like `new_bgra`, but other processes can open the surface by `iosurface_id()`. Tests use
    /// it to stand in for a game's swapchain image.
    pub fn new_bgra_shared(width: usize, height: usize) -> Option<Self> {
        Self::bgra(width, height, true)
    }

    /// The global ID of the IOSurface behind this buffer.
    pub fn iosurface_id(&self) -> Option<u32> {
        let surface = unsafe { CVPixelBufferGetIOSurface(self.0) };
        (!surface.is_null()).then(|| unsafe { IOSurfaceGetID(surface) })
    }

    fn bgra(width: usize, height: usize, shared: bool) -> Option<Self> {
        unsafe {
            let empty = if shared {
                dictionary(&[(kIOSurfaceIsGlobal, kCFBooleanTrue)])
            } else {
                dictionary(&[])
            };
            let attrs = dictionary(&[
                (kCVPixelBufferIOSurfacePropertiesKey, empty),
                (kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue),
            ]);
            let mut buffer = ptr::null_mut();
            let status = CVPixelBufferCreate(
                kCFAllocatorDefault,
                width,
                height,
                kCVPixelFormatType_32BGRA,
                attrs,
                &mut buffer,
            );
            CFRelease(attrs);
            CFRelease(empty);
            (status == 0 && !buffer.is_null()).then_some(PixelBuffer(buffer))
        }
    }

    /// Calls `f` with the single plane of a BGRA buffer and its bytes per row.
    pub fn with_bgra_mut<R>(&mut self, f: impl FnOnce(&mut [u8], usize) -> R) -> R {
        unsafe {
            CVPixelBufferLockBaseAddress(self.0, 0);
            let stride =
                CVPixelBufferGetBytesPerRowOfPlane(self.0, 0).max(cv_bytes_per_row(self.0));
            let data = std::slice::from_raw_parts_mut(
                cv_base_address(self.0) as *mut u8,
                stride * self.height(),
            );
            let r = f(data, stride);
            CVPixelBufferUnlockBaseAddress(self.0, 0);
            r
        }
    }

    /// Calls `f` with the single plane of a buffer of 4-byte pixels and its bytes per row, for CPU
    /// reads. The lock is read-only. `None` when the buffer cannot be locked.
    pub fn with_pixels<R>(&self, f: impl FnOnce(&[u8], usize) -> R) -> Option<R> {
        const LOCK_READ_ONLY: u64 = 1;
        unsafe {
            if CVPixelBufferLockBaseAddress(self.0, LOCK_READ_ONLY) != 0 {
                return None;
            }
            let base = cv_base_address(self.0) as *const u8;
            let stride = cv_bytes_per_row(self.0);
            let result = (!base.is_null()).then(|| {
                f(
                    std::slice::from_raw_parts(base, stride * self.height()),
                    stride,
                )
            });
            CVPixelBufferUnlockBaseAddress(self.0, LOCK_READ_ONLY);
            result
        }
    }

    pub fn pixel_format(&self) -> u32 {
        unsafe { CVPixelBufferGetPixelFormatType(self.0) }
    }

    /// True when the buffer holds 10-bit bi-planar samples (`x420`, `xf20`, `x444`, or `xf44`).
    pub fn is_10bit(&self) -> bool {
        let fmt = self.pixel_format();
        fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
            || fmt == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
            || fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange
            || fmt == kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange
    }

    /// True when the buffer holds full-resolution 4:4:4 bi-planar samples (`444f`, `444v`, `xf44`, `x444`).
    pub fn is_444(&self) -> bool {
        let fmt = self.pixel_format();
        fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange
            || fmt == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange
            || fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange
            || fmt == kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange
    }

    pub fn width(&self) -> usize {
        unsafe { CVPixelBufferGetWidth(self.0) }
    }

    pub fn height(&self) -> usize {
        unsafe { CVPixelBufferGetHeight(self.0) }
    }

    /// Calls `f` with (Y plane, Y bytes per row, CbCr plane, CbCr bytes per row), for CPU reads.
    pub fn with_planes<R>(&self, f: impl FnOnce(&[u8], usize, &[u8], usize) -> R) -> Option<R> {
        const READ_ONLY: u64 = 1;
        unsafe {
            if CVPixelBufferLockBaseAddress(self.0, READ_ONLY) != 0 {
                return None;
            }
            let h = self.height();
            let uv_h = if self.is_444() { h } else { h.div_ceil(2) };
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(self.0, 0);
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(self.0, 1);
            let y_ptr = CVPixelBufferGetBaseAddressOfPlane(self.0, 0) as *const u8;
            let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(self.0, 1) as *const u8;
            let r = (!y_ptr.is_null() && !uv_ptr.is_null()).then(|| {
                let y = std::slice::from_raw_parts(y_ptr, y_stride * h);
                let uv = std::slice::from_raw_parts(uv_ptr, uv_stride * uv_h);
                f(y, y_stride, uv, uv_stride)
            });
            CVPixelBufferUnlockBaseAddress(self.0, READ_ONLY);
            r
        }
    }

    /// Calls `f` with (Y plane, Y bytes per row, CbCr plane, CbCr bytes per row), for CPU writes.
    pub fn with_planes_mut<R>(
        &mut self,
        f: impl FnOnce(&mut [u8], usize, &mut [u8], usize) -> R,
    ) -> R {
        unsafe {
            CVPixelBufferLockBaseAddress(self.0, 0);
            let h = self.height();
            let uv_h = if self.is_444() { h } else { h.div_ceil(2) };
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(self.0, 0);
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(self.0, 1);
            let y = std::slice::from_raw_parts_mut(
                CVPixelBufferGetBaseAddressOfPlane(self.0, 0) as *mut u8,
                y_stride * h,
            );
            let uv = std::slice::from_raw_parts_mut(
                CVPixelBufferGetBaseAddressOfPlane(self.0, 1) as *mut u8,
                uv_stride * uv_h,
            );
            let r = f(y, y_stride, uv, uv_stride);
            CVPixelBufferUnlockBaseAddress(self.0, 0);
            r
        }
    }
}

unsafe fn cv_base_address(buffer: CVPixelBufferRef) -> *mut c_void {
    extern "C" {
        fn CVPixelBufferGetBaseAddress(buffer: CVPixelBufferRef) -> *mut c_void;
    }
    CVPixelBufferGetBaseAddress(buffer)
}

unsafe fn cv_bytes_per_row(buffer: CVPixelBufferRef) -> usize {
    extern "C" {
        fn CVPixelBufferGetBytesPerRow(buffer: CVPixelBufferRef) -> usize;
    }
    CVPixelBufferGetBytesPerRow(buffer)
}

impl Drop for PixelBuffer {
    fn drop(&mut self) {
        unsafe { CVBufferRelease(self.0) }
    }
}

impl Clone for PixelBuffer {
    fn clone(&self) -> Self {
        unsafe { PixelBuffer(CVBufferRetain(self.0)) }
    }
}

impl PixelBuffer {
    /// Wraps a buffer that someone else owns, and keeps it alive.
    ///
    /// # Safety
    /// `raw` must be a valid CVPixelBuffer.
    pub unsafe fn retain_raw(raw: CVPixelBufferRef) -> Self {
        PixelBuffer(CVBufferRetain(raw))
    }
}

pub struct EncodedFrame {
    pub timestamp_ns: u64,
    pub is_idr: bool,
    /// True when the frame was encoded via `ForceLTRRefresh` and came back as a non-IDR P-frame
    /// referencing a previously acknowledged LTR frame.
    pub is_ltr_refresh: bool,
    /// VideoToolbox LTR acknowledgement token attached to this frame (`kVTSampleAttachmentKey_RequireLTRAcknowledgementToken`).
    pub ltr_token: Option<i64>,
    /// VPS, SPS and PPS in Annex-B form. Set on IDR frames only.
    pub config_nals: Option<Vec<u8>>,
    /// The frame NALs in Annex-B form, without the parameter sets.
    pub data: Vec<u8>,
    /// From the encode call to the encoded frame
    pub encode_time: Duration,
}

/// Per-frame encoding controls for [`Encoder::encode_with`].
#[derive(Clone, Copy, Debug, Default)]
pub struct EncodeOptions<'a> {
    pub force_idr: bool,
    pub force_ltr_refresh: bool,
    pub acknowledged_ltr_tokens: &'a [i64],
}

/// Sample bit depth and chroma format of an HEVC encoder session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BitDepth {
    /// 8-bit 4:2:0 (`HEVC Main`, `420f` or `420v`).
    #[default]
    Eight,
    /// 10-bit 4:2:0 (`HEVC Main10`, `xf20` or `x420`, upper 10 bits of `u16`).
    Ten,
    /// 8-bit 4:4:4 (`HEVC Main444`, `444f` or `444v`, full-resolution bi-planar chroma).
    Eight444,
    /// 10-bit 4:4:4 (`HEVC Main44410`, `xf44` or `x444`, full-resolution 10-bit bi-planar chroma).
    Ten444,
}

impl BitDepth {
    fn pixel_format(self, full_range: bool) -> u32 {
        match (self, full_range) {
            (Self::Eight, true) => kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            (Self::Eight, false) => kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            (Self::Ten, true) => kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
            (Self::Ten, false) => kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
            (Self::Eight444, true) => kCVPixelFormatType_444YpCbCr8BiPlanarFullRange,
            (Self::Eight444, false) => kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange,
            (Self::Ten444, true) => kCVPixelFormatType_444YpCbCr10BiPlanarFullRange,
            (Self::Ten444, false) => kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange,
        }
    }

    fn profile_level(self) -> CFStringRef {
        static MAIN444: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        static MAIN44410: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        unsafe {
            match self {
                Self::Eight => kVTProfileLevel_HEVC_Main_AutoLevel,
                Self::Ten => kVTProfileLevel_HEVC_Main10_AutoLevel,
                Self::Eight444 => *MAIN444.get_or_init(|| {
                    CFStringCreateWithCString(
                        kCFAllocatorDefault,
                        c"HEVC_Main444_AutoLevel".as_ptr(),
                        kCFStringEncodingUTF8,
                    ) as usize
                }) as CFStringRef,
                Self::Ten444 => *MAIN44410.get_or_init(|| {
                    CFStringCreateWithCString(
                        kCFAllocatorDefault,
                        c"HEVC_Main44410_AutoLevel".as_ptr(),
                        kCFStringEncodingUTF8,
                    ) as usize
                }) as CFStringRef,
            }
        }
    }

    /// True when this format uses full-resolution 4:4:4 chroma.
    pub const fn is_444(self) -> bool {
        matches!(self, Self::Eight444 | Self::Ten444)
    }

    /// True when this format uses 10-bit samples.
    pub const fn is_10bit(self) -> bool {
        matches!(self, Self::Ten | Self::Ten444)
    }
}

/// Position of each 4:2:0 chroma sample inside its 2x2 luma block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChromaLocation {
    /// Cosited horizontally on even luma columns and centered vertically (HEVC type 0).
    /// ScreenCaptureKit and `VTPixelTransferSession` produce this layout.
    #[default]
    Left,
    /// Centered between both horizontal and vertical luma samples (HEVC type 1).
    /// The Metal eye shaders produce this layout.
    Center,
}

impl ChromaLocation {
    fn as_cf(self) -> CFStringRef {
        unsafe {
            match self {
                Self::Left => kCVImageBufferChromaLocation_Left,
                Self::Center => kCVImageBufferChromaLocation_Center,
            }
        }
    }
}

pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub bitrate_bps: u64,
    pub full_range: bool,
    /// VideoToolbox's low-latency rate control: each frame stays close to the average size, and
    /// the encoder takes one frame at a time. Without it the encoder overlaps frames: on an M5 a
    /// frame took 3.6 to 5.0 ms instead of 6.1 to 6.3 ms, and the encoder kept up with 232 frames a
    /// second instead of 170. A keyframe then may come out larger.
    pub strict_rate: bool,
    /// The longest run of frames without a key frame, as time at `fps`. `None`: a key frame comes
    /// only first and when the caller forces one.
    pub key_every: Option<Duration>,
    /// The highest quantizer that a frame may use, for a floor under the quality. `None` leaves it to
    /// the rate control. It holds for the whole session.
    pub max_qp: Option<u8>,
    /// The session runs in real time. The Mac has one engine for HEVC encodes, and the sessions of
    /// every process take turns on it. A session out of real time lets the real-time ones go first:
    /// in a test of the host's eye stream at 120 Hz beside a display of 2560 x 1440 at 30 pictures a
    /// second, the eye frames that took longer than 8.33 ms fell from 8 to 11 percent to under
    /// 0.5 percent (`encoder_sharing.rs` in the host).
    pub real_time: bool,
    /// Position of 4:2:0 chroma samples written into the HEVC SPS VUI and pooled buffers.
    pub chroma_location: ChromaLocation,
    /// Sample bit depth (`HEVC Main` 8-bit or `HEVC Main10` 10-bit).
    pub bit_depth: BitDepth,
}

/// The key frame interval of the eye stream
pub const KEY_EVERY: Duration = Duration::from_secs(10);

/// Hard limit share on the data that the encoder sends without strict rate control.
/// VideoToolbox keeps ~30% safety headroom below `DataRateLimits`. A 1.35 share reaches ~93% of
/// `AverageBitRate` on steady 120 Hz video while keeping down-shifts below the new target.
const STEADY_RATE_SHARE: f64 = 1.35;
const STEADY_RATE_WINDOW_S: f64 = 1.0;
const CLAMP_WINDOW_MIN_S: f64 = 0.025;
const CLAMP_WINDOW_MAX_S: f64 = 0.10;
const CLAMP_WINDOW_PERIODS: f64 = 3.0;
const QUIET_FRAMES_TO_CLAMP: u32 = 8;
const ACTIVE_FRAMES_TO_RELEASE: u32 = 12;

fn clamp_window_s(fps: f32) -> f64 {
    (CLAMP_WINDOW_PERIODS / f64::from(fps.max(1.0))).clamp(CLAMP_WINDOW_MIN_S, CLAMP_WINDOW_MAX_S)
}

/// Tightens `DataRateLimits` from 1.0 s to 3 display periods while a real-time stream sits in a
/// dark or static fade (< 25% of nominal frame bytes), preventing VideoToolbox from spending the
/// entire unspent 1-second token bucket in a multi-frame burst when bright frames return.
struct BurstGuard {
    fps: f64,
    quiet_run: u32,
    active_run: u32,
    clamped: bool,
    recovering: bool,
}

impl BurstGuard {
    fn new(fps: f32) -> Self {
        Self {
            fps: f64::from(fps.max(1.0)),
            quiet_run: 0,
            active_run: 0,
            clamped: false,
            recovering: false,
        }
    }

    fn observe(&mut self, frame_bytes: usize, bitrate_bps: u64) -> bool {
        let nominal = (bitrate_bps as f64 / 8.0 / self.fps) as u64;
        if nominal == 0 {
            return self.clamped;
        }
        let bytes = frame_bytes as u64;
        let is_quiet = bytes.saturating_mul(4) < nominal;
        let is_active = bytes.saturating_mul(20) >= nominal.saturating_mul(7);
        if !self.clamped {
            if is_quiet {
                self.quiet_run += 1;
                if self.quiet_run >= QUIET_FRAMES_TO_CLAMP {
                    self.clamped = true;
                    self.recovering = false;
                    self.active_run = 0;
                }
            } else {
                self.quiet_run = 0;
            }
        } else {
            if is_active {
                self.recovering = true;
                self.quiet_run = 0;
            } else if is_quiet {
                self.quiet_run += 1;
                if self.quiet_run >= QUIET_FRAMES_TO_CLAMP {
                    self.recovering = false;
                    self.active_run = 0;
                }
            } else {
                self.quiet_run = 0;
            }
            if self.recovering {
                self.active_run += 1;
                if self.active_run >= ACTIVE_FRAMES_TO_RELEASE {
                    self.clamped = false;
                    self.recovering = false;
                    self.quiet_run = 0;
                    self.active_run = 0;
                }
            }
        }
        self.clamped
    }
}

struct OutputState {
    submitted: VecDeque<(u64, Instant, bool)>,
    burst_guard: Option<BurstGuard>,
}

/// What the output callback needs: where frames go, and when each frame went in.
struct Output {
    deliver: Box<dyn Fn(EncodedFrame) + Send + Sync>,
    state: Mutex<OutputState>,
    bitrate_bps: AtomicU64,
    want_clamped: AtomicBool,
}

impl Output {
    // The frame's submit time and whether an LTR refresh was requested for it, optionally updating
    // the fade burst guard in the same lock acquisition.
    fn take_submitted(
        &self,
        timestamp_ns: u64,
        emitted_bytes: Option<usize>,
    ) -> Option<(Instant, bool)> {
        let mut state = self.state.lock().unwrap();
        if let (Some(bytes), Some(guard)) = (emitted_bytes, state.burst_guard.as_mut()) {
            let clamped = guard.observe(bytes, self.bitrate_bps.load(Ordering::Relaxed));
            self.want_clamped.store(clamped, Ordering::Relaxed);
        }
        let index = state
            .submitted
            .iter()
            .position(|(t, _, _)| *t == timestamp_ns)?;
        state
            .submitted
            .remove(index)
            .map(|(_, at, ltr_refresh)| (at, ltr_refresh))
    }
}

pub struct Encoder {
    session: VTCompressionSessionRef,
    output: *mut Output,
    full_range: bool,
    strict_rate: bool,
    ltr_enabled: bool,
    chroma_location: ChromaLocation,
    burst_clamp_window_s: Option<f64>,
    applied_clamped: AtomicBool,
}

unsafe impl Send for Encoder {}
// The host takes buffers from the pool on one thread and encodes on another. CVPixelBufferPool
// is thread safe, and only one thread calls encode and set_bitrate.
unsafe impl Sync for Encoder {}

impl Encoder {
    /// Encoded frames arrive on `sender`, from a VideoToolbox thread.
    pub fn new(config: &EncoderConfig, sender: Sender<EncodedFrame>) -> Result<Self, String> {
        Self::with_output(config, move |frame| {
            sender.send(frame).ok();
        })
    }

    /// Encoded frames go to `deliver`, on a VideoToolbox thread. A caller whose
    /// consumer may fall behind bounds what waits for it there (the host's eye stream, #157).
    pub fn with_output(
        config: &EncoderConfig,
        deliver: impl Fn(EncodedFrame) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::create(config, false, deliver)
    }

    /// Like [`Encoder::with_output`], enabling VideoToolbox Long-Term Reference (LTR) frames when
    /// the hardware encoder supports `kVTCompressionPropertyKey_EnableLTR`.
    pub fn with_ltr_output(
        config: &EncoderConfig,
        deliver: impl Fn(EncodedFrame) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::create(config, true, deliver)
    }

    fn create(
        config: &EncoderConfig,
        want_ltr: bool,
        deliver: impl Fn(EncodedFrame) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        unsafe {
            let guard_enabled = config.real_time && !config.strict_rate && config.max_qp.is_none();
            let output = Box::into_raw(Box::new(Output {
                deliver: Box::new(deliver),
                state: Mutex::new(OutputState {
                    submitted: VecDeque::new(),
                    burst_guard: guard_enabled.then(|| BurstGuard::new(config.fps)),
                }),
                bitrate_bps: AtomicU64::new(config.bitrate_bps),
                want_clamped: AtomicBool::new(false),
            }));
            let format = config.bit_depth.pixel_format(config.full_range);
            let format_num = number_i64(format as i64);
            let width_num = number_i64(config.width as i64);
            let height_num = number_i64(config.height as i64);
            let empty = dictionary(&[]);
            let source_attrs = dictionary(&[
                (kCVPixelBufferPixelFormatTypeKey, format_num),
                (kCVPixelBufferWidthKey, width_num),
                (kCVPixelBufferHeightKey, height_num),
                (kCVPixelBufferIOSurfacePropertiesKey, empty),
                (kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue),
            ]);
            let spec = if config.strict_rate {
                dictionary(&[(
                    kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
                    kCFBooleanTrue,
                )])
            } else {
                dictionary(&[])
            };

            let mut session = ptr::null_mut();
            let status = VTCompressionSessionCreate(
                kCFAllocatorDefault,
                config.width as i32,
                config.height as i32,
                kCMVideoCodecType_HEVC,
                spec,
                source_attrs,
                kCFAllocatorDefault,
                Some(output_callback),
                output as *mut c_void,
                &mut session,
            );
            for cf in [format_num, width_num, height_num, empty, source_attrs, spec] {
                CFRelease(cf);
            }
            if status != 0 || session.is_null() {
                drop(Box::from_raw(output));
                return Err(format!("VTCompressionSessionCreate failed: {status}"));
            }

            let mut encoder = Self {
                session,
                output,
                full_range: config.full_range,
                strict_rate: config.strict_rate,
                ltr_enabled: false,
                chroma_location: config.chroma_location,
                burst_clamp_window_s: guard_enabled.then(|| clamp_window_s(config.fps)),
                applied_clamped: AtomicBool::new(false),
            };
            encoder.set(
                kVTCompressionPropertyKey_RealTime,
                if config.real_time {
                    kCFBooleanTrue
                } else {
                    kCFBooleanFalse
                },
            )?;
            encoder.set(
                kVTCompressionPropertyKey_ProfileLevel,
                config.bit_depth.profile_level(),
            )?;
            encoder.set(
                kVTCompressionPropertyKey_AllowFrameReordering,
                kCFBooleanFalse,
            )?;
            encoder
                .set(
                    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                    kCFBooleanTrue,
                )
                .ok();
            encoder
                .set(
                    kVTCompressionPropertyKey_MaximizePowerEfficiency,
                    kCFBooleanFalse,
                )
                .ok();
            // Tag BT.709 color and chroma sample siting in the HEVC SPS VUI so decoders match the producer.
            encoder
                .set(
                    kVTCompressionPropertyKey_ColorPrimaries,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                )
                .ok();
            encoder
                .set(
                    kVTCompressionPropertyKey_TransferFunction,
                    kCVImageBufferTransferFunction_ITU_R_709_2,
                )
                .ok();
            encoder
                .set(
                    kVTCompressionPropertyKey_YCbCrMatrix,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                )
                .ok();
            let chroma_loc = config.chroma_location.as_cf();
            encoder
                .set(kVTCompressionPropertyKey_ChromaLocationTopField, chroma_loc)
                .ok();
            encoder
                .set(
                    kVTCompressionPropertyKey_ChromaLocationBottomField,
                    chroma_loc,
                )
                .ok();
            encoder.set_number(
                kVTCompressionPropertyKey_ExpectedFrameRate,
                config.fps as f64,
            )?;
            // The host asks for an IDR frame when a client needs one; a long interval avoids bitrate spikes.
            // 0 means no interval: key frames come only when the host asks.
            let key_interval = config.key_every.map_or(f64::from(i32::MAX), |every| {
                (config.fps * every.as_secs_f32()).round() as f64
            });
            encoder.set_number(kVTCompressionPropertyKey_MaxKeyFrameInterval, key_interval)?;
            // A cap on the quantizer is a floor under the quality: the encoder spends what a frame needs
            // and passes the average bitrate on a hard picture. VideoToolbox reads it once, here: a
            // change later in the session had no effect. macOS 12 and later; an older one keeps no cap.
            if let Some(qp) = config.max_qp {
                encoder
                    .set_number(kVTCompressionPropertyKey_MaxAllowedFrameQP, f64::from(qp))
                    .ok();
            }
            if want_ltr {
                encoder.ltr_enabled = encoder
                    .set(kVTCompressionPropertyKey_EnableLTR, kCFBooleanTrue)
                    .is_ok();
            }
            encoder.set_bitrate(config.bitrate_bps);
            VTCompressionSessionPrepareToEncodeFrames(session);
            Ok(encoder)
        }
    }

    pub fn ltr_enabled(&self) -> bool {
        self.ltr_enabled
    }

    pub fn full_range(&self) -> bool {
        self.full_range
    }

    unsafe fn set(&self, key: CFStringRef, value: CFTypeRef) -> Result<(), String> {
        match VTSessionSetProperty(self.session, key, value) {
            0 => Ok(()),
            status => Err(format!("VTSessionSetProperty failed: {status}")),
        }
    }

    unsafe fn set_number(&self, key: CFStringRef, value: f64) -> Result<(), String> {
        let n = number_f64(value);
        let r = self.set(key, n);
        CFRelease(n);
        r
    }

    /// Whether the session runs in real time (see [`EncoderConfig::real_time`]). A test turns it back
    /// on for a display's session to compare the two.
    pub fn set_real_time(&self, real_time: bool) -> Result<(), String> {
        unsafe {
            self.set(
                kVTCompressionPropertyKey_RealTime,
                if real_time {
                    kCFBooleanTrue
                } else {
                    kCFBooleanFalse
                },
            )
        }
    }

    pub fn set_bitrate(&self, bitrate_bps: u64) {
        unsafe {
            (*self.output)
                .bitrate_bps
                .store(bitrate_bps, Ordering::Relaxed);
            let n = number_i64(bitrate_bps as i64);
            VTSessionSetProperty(self.session, kVTCompressionPropertyKey_AverageBitRate, n);
            CFRelease(n);
            // Without strict rate control the average alone did not hold: at an 8 Mbps target the
            // encoder sent 12 to 16 Mbps. A hard limit per window makes it follow the target,
            // which the host can lower when the network falls behind.
            if !self.strict_rate {
                let clamped = self.burst_clamp_window_s.is_some()
                    && (*self.output).want_clamped.load(Ordering::Relaxed);
                self.apply_rate_limits(bitrate_bps, clamped);
            }
        }
    }

    unsafe fn apply_rate_limits(&self, bitrate_bps: u64, clamped: bool) {
        let seconds = if clamped {
            self.burst_clamp_window_s.unwrap_or(STEADY_RATE_WINDOW_S)
        } else {
            STEADY_RATE_WINDOW_S
        };
        let bytes = ((bitrate_bps as f64 / 8.0 * seconds * STEADY_RATE_SHARE) as i64).max(1);
        let limits = [number_i64(bytes), number_f64(seconds)];
        let array = CFArrayCreate(
            kCFAllocatorDefault,
            limits.as_ptr(),
            limits.len() as CFIndex,
            &kCFTypeArrayCallBacks,
        );
        VTSessionSetProperty(
            self.session,
            kVTCompressionPropertyKey_DataRateLimits,
            array,
        );
        CFRelease(array);
        for number in limits {
            CFRelease(number);
        }
        self.applied_clamped.store(clamped, Ordering::Relaxed);
    }

    /// A free buffer from the encoder's pool (IOSurface backed, usable by Metal).
    pub fn pixel_buffer(&self) -> Option<PixelBuffer> {
        unsafe {
            let pool = VTCompressionSessionGetPixelBufferPool(self.session);
            if pool.is_null() {
                return None;
            }
            let mut buffer = ptr::null_mut();
            if CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &mut buffer) != 0
                || buffer.is_null()
            {
                return None;
            }
            // kCMAttachmentMode_ShouldPropagate = 1
            CVBufferSetAttachment(
                buffer,
                kCVImageBufferColorPrimariesKey,
                kCVImageBufferColorPrimaries_ITU_R_709_2,
                1,
            );
            CVBufferSetAttachment(
                buffer,
                kCVImageBufferTransferFunctionKey,
                kCVImageBufferTransferFunction_ITU_R_709_2,
                1,
            );
            CVBufferSetAttachment(
                buffer,
                kCVImageBufferYCbCrMatrixKey,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                1,
            );
            let chroma_loc = self.chroma_location.as_cf();
            CVBufferSetAttachment(
                buffer,
                kCVImageBufferChromaLocationTopFieldKey,
                chroma_loc,
                1,
            );
            CVBufferSetAttachment(
                buffer,
                kCVImageBufferChromaLocationBottomFieldKey,
                chroma_loc,
                1,
            );
            Some(PixelBuffer(buffer))
        }
    }

    /// Frames handed to the encoder whose output has not come yet.
    pub fn in_flight(&self) -> usize {
        unsafe { (*self.output).state.lock().unwrap().submitted.len() }
    }

    /// Queues one frame. `presentation` places the frame on the encoder's time line and must grow from
    /// frame to frame. The rate control spreads the average bitrate over that time line: frames that
    /// stand 1 ms apart on it get the bits of 1 ms each, whatever time passes between the calls.
    /// `timestamp_ns` comes back with the output.
    pub fn encode(
        &self,
        buffer: &PixelBuffer,
        presentation: Duration,
        timestamp_ns: u64,
        force_idr: bool,
    ) -> Result<(), String> {
        self.encode_with(
            buffer,
            presentation,
            timestamp_ns,
            EncodeOptions {
                force_idr,
                ..Default::default()
            },
        )
    }

    /// Queues one frame with explicit keyframe and LTR refresh / acknowledgement options.
    pub fn encode_with(
        &self,
        buffer: &PixelBuffer,
        presentation: Duration,
        timestamp_ns: u64,
        options: EncodeOptions<'_>,
    ) -> Result<(), String> {
        unsafe {
            if self.burst_clamp_window_s.is_some() {
                let want = (*self.output).want_clamped.load(Ordering::Relaxed);
                if want != self.applied_clamped.load(Ordering::Relaxed) {
                    let bps = (*self.output).bitrate_bps.load(Ordering::Relaxed);
                    self.apply_rate_limits(bps, want);
                }
            }
            let ltr_refresh = self.ltr_enabled && options.force_ltr_refresh && !options.force_idr;
            (*self.output).state.lock().unwrap().submitted.push_back((
                timestamp_ns,
                Instant::now(),
                ltr_refresh,
            ));
            let mut pairs: [(CFStringRef, CFTypeRef); 3] = [(ptr::null(), ptr::null()); 3];
            let mut pair_len = 0usize;
            let mut ack_array: CFTypeRef = ptr::null();
            if options.force_idr {
                pairs[pair_len] = (kVTEncodeFrameOptionKey_ForceKeyFrame, kCFBooleanTrue);
                pair_len += 1;
            }
            if ltr_refresh {
                pairs[pair_len] = (kVTEncodeFrameOptionKey_ForceLTRRefresh, kCFBooleanTrue);
                pair_len += 1;
            }
            if self.ltr_enabled && !options.acknowledged_ltr_tokens.is_empty() {
                let tokens = options.acknowledged_ltr_tokens;
                let array = if tokens.len() <= 8 {
                    let mut nums: [CFNumberRef; 8] = [ptr::null(); 8];
                    for (slot, &t) in nums.iter_mut().zip(tokens) {
                        *slot = number_i64(t);
                    }
                    let array = CFArrayCreate(
                        kCFAllocatorDefault,
                        nums.as_ptr(),
                        tokens.len() as CFIndex,
                        &kCFTypeArrayCallBacks,
                    );
                    for &n in &nums[..tokens.len()] {
                        CFRelease(n);
                    }
                    array
                } else {
                    let nums: Vec<CFNumberRef> = tokens.iter().map(|&t| number_i64(t)).collect();
                    let array = CFArrayCreate(
                        kCFAllocatorDefault,
                        nums.as_ptr(),
                        nums.len() as CFIndex,
                        &kCFTypeArrayCallBacks,
                    );
                    for n in nums {
                        CFRelease(n);
                    }
                    array
                };
                ack_array = array;
                pairs[pair_len] = (kVTEncodeFrameOptionKey_AcknowledgedLTRTokens, array);
                pair_len += 1;
            }
            let props = (pair_len > 0).then(|| dictionary(&pairs[..pair_len]));
            let status = VTCompressionSessionEncodeFrame(
                self.session,
                buffer.0,
                CMTime::new(presentation.as_micros() as i64, 1_000_000),
                CMTime::INVALID,
                props.unwrap_or(ptr::null()),
                timestamp_ns as *mut c_void,
                ptr::null_mut(),
            );
            if let Some(p) = props {
                CFRelease(p);
            }
            if !ack_array.is_null() {
                CFRelease(ack_array);
            }
            match status {
                0 => Ok(()),
                _ => {
                    (*self.output).take_submitted(timestamp_ns, None);
                    Err(format!("VTCompressionSessionEncodeFrame failed: {status}"))
                }
            }
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            VTCompressionSessionCompleteFrames(self.session, CMTime::INVALID);
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session);
            drop(Box::from_raw(self.output));
        }
    }
}

extern "C" fn output_callback(
    output_refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    sample: CMSampleBufferRef,
) {
    let output = unsafe { &*(output_refcon as *const Output) };
    let timestamp_ns = source_frame_refcon as u64;
    let done = Instant::now();
    if status != 0 || sample.is_null() || info_flags & kVTEncodeInfo_FrameDropped != 0 {
        output.take_submitted(timestamp_ns, None);
        return;
    }
    if let Some(mut frame) = unsafe { read_sample(sample, timestamp_ns) } {
        let submitted = output.take_submitted(timestamp_ns, Some(frame.data.len()));
        let (encode_time, wanted_ltr_refresh) = submitted
            .map_or((Duration::ZERO, false), |(at, r)| {
                (done.saturating_duration_since(at), r)
            });
        frame.encode_time = encode_time;
        frame.is_ltr_refresh = wanted_ltr_refresh && !frame.is_idr;
        (output.deliver)(frame);
    } else {
        output.take_submitted(timestamp_ns, None);
    }
}

unsafe fn read_sample(sample: CMSampleBufferRef, timestamp_ns: u64) -> Option<EncodedFrame> {
    let mut is_idr = true;
    let mut ltr_token = None;
    let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, 0);
    if !attachments.is_null() && CFArrayGetCount(attachments) > 0 {
        let first = CFArrayGetValueAtIndex(attachments, 0);
        let not_sync = CFDictionaryGetValue(first, kCMSampleAttachmentKey_NotSync);
        if !not_sync.is_null() && CFBooleanGetValue(not_sync) != 0 {
            is_idr = false;
        }
        let token_ref =
            CFDictionaryGetValue(first, kVTSampleAttachmentKey_RequireLTRAcknowledgementToken);
        if !token_ref.is_null() {
            let mut value: i64 = 0;
            if CFNumberGetValue(
                token_ref,
                kCFNumberSInt64Type,
                &mut value as *mut i64 as *mut c_void,
            ) != 0
            {
                ltr_token = Some(value);
            }
        }
    }
    if ltr_token.is_none() {
        let token_ref = CMGetAttachment(
            sample as CFTypeRef,
            kVTSampleAttachmentKey_RequireLTRAcknowledgementToken,
            ptr::null_mut(),
        );
        if !token_ref.is_null() {
            let mut value: i64 = 0;
            if CFNumberGetValue(
                token_ref,
                kCFNumberSInt64Type,
                &mut value as *mut i64 as *mut c_void,
            ) != 0
            {
                ltr_token = Some(value);
            }
        }
    }

    let config_nals = if is_idr {
        parameter_sets(CMSampleBufferGetFormatDescription(sample))
    } else {
        None
    };

    let block = CMSampleBufferGetDataBuffer(sample);
    if block.is_null() {
        return None;
    }
    let len = CMBlockBufferGetDataLength(block);
    let mut data = Vec::with_capacity(len);
    if len > 0 {
        if CMBlockBufferCopyDataBytes(block, 0, len, data.as_mut_ptr() as *mut c_void) != 0 {
            return None;
        }
        data.set_len(len);
        avcc_to_annex_b_in_place(&mut data);
    }
    Some(EncodedFrame {
        timestamp_ns,
        is_idr,
        is_ltr_refresh: false,
        ltr_token,
        config_nals,
        data,
        encode_time: Duration::ZERO,
    })
}

unsafe fn parameter_sets(format: CMFormatDescriptionRef) -> Option<Vec<u8>> {
    if format.is_null() {
        return None;
    }
    let mut count = 0;
    if CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        format,
        0,
        ptr::null_mut(),
        ptr::null_mut(),
        &mut count,
        ptr::null_mut(),
    ) != 0
    {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..count {
        let mut p = ptr::null();
        let mut size = 0;
        if CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
            format,
            i,
            &mut p,
            &mut size,
            ptr::null_mut(),
            ptr::null_mut(),
        ) == 0
        {
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(std::slice::from_raw_parts(p, size));
        }
    }
    Some(out)
}

/// Scales pictures into a buffer of another size (VTPixelTransferSession). A smaller picture averages
/// the pixels that each of its pixels covers. ScreenCaptureKit's own scaling blurs small text far more:
/// in `scripts/sharpness/mac-check.sh` text of 12 points kept 23 % of the gaps between its letters at
/// 2560 pixels across from a display of 3840 pixels. With this scaling it kept 77 to 80 %.
pub struct Scaler(*mut c_void);

unsafe impl Send for Scaler {}

impl Scaler {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let mut session = ptr::null_mut();
            let status = VTPixelTransferSessionCreate(kCFAllocatorDefault, &mut session);
            if status != 0 || session.is_null() {
                return Err(format!("VTPixelTransferSessionCreate failed: {status}"));
            }
            let scaler = Self(session);
            for (key, value) in [
                (
                    kVTPixelTransferPropertyKey_ScalingMode,
                    kVTScalingMode_Normal,
                ),
                (
                    kVTPixelTransferPropertyKey_DownsamplingMode,
                    kVTDownsamplingMode_Average,
                ),
            ] {
                let status = VTSessionSetProperty(session, key, value as CFTypeRef);
                if status != 0 {
                    return Err(format!(
                        "the transfer session takes no scaling mode: {status}"
                    ));
                }
            }
            Ok(scaler)
        }
    }

    /// Writes `source` into `destination` at the destination's size.
    pub fn scale(&self, source: &PixelBuffer, destination: &PixelBuffer) -> Result<(), String> {
        match unsafe {
            VTPixelTransferSessionTransferImage(self.0, source.raw(), destination.raw())
        } {
            0 => Ok(()),
            status => Err(format!(
                "VTPixelTransferSessionTransferImage failed: {status}"
            )),
        }
    }
}

impl Drop for Scaler {
    fn drop(&mut self) {
        unsafe {
            VTPixelTransferSessionInvalidate(self.0);
            CFRelease(self.0 as CFTypeRef);
        }
    }
}

/// Mirrors pictures top to bottom into another buffer, on the Mac's media hardware
/// (VTPixelRotationSession). The desktop layer needs it: the Quest's compositor reads a decoder's
/// surface bottom row first.
pub struct Flipper(*mut c_void);

unsafe impl Send for Flipper {}

impl Flipper {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let mut session = ptr::null_mut();
            let status = VTPixelRotationSessionCreate(kCFAllocatorDefault, &mut session);
            if status != 0 || session.is_null() {
                return Err(format!("VTPixelRotationSessionCreate failed: {status}"));
            }
            let flipper = Self(session);
            match VTSessionSetProperty(
                session,
                kVTPixelRotationPropertyKey_FlipVerticalOrientation,
                kCFBooleanTrue,
            ) {
                0 => Ok(flipper),
                status => Err(format!(
                    "the rotation session takes no vertical flip: {status}"
                )),
            }
        }
    }

    /// Writes `source` mirrored top to bottom into `destination`, which has the same size.
    pub fn flip(&self, source: &PixelBuffer, destination: &PixelBuffer) -> Result<(), String> {
        match unsafe { VTPixelRotationSessionRotateImage(self.0, source.raw(), destination.raw()) }
        {
            0 => Ok(()),
            status => Err(format!(
                "VTPixelRotationSessionRotateImage failed: {status}"
            )),
        }
    }
}

impl Drop for Flipper {
    fn drop(&mut self) {
        unsafe {
            VTPixelRotationSessionInvalidate(self.0);
            CFRelease(self.0 as CFTypeRef);
        }
    }
}

/// Replaces 4-byte length prefixes (VideoToolbox) with 4-byte Annex-B start codes in place.
/// The buffer truncates at the first zero-length or incomplete NAL.
pub fn avcc_to_annex_b_in_place(buf: &mut Vec<u8>) {
    let mut off = 0;
    while off + 4 <= buf.len() {
        let n = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as usize;
        let payload_start = off + 4;
        if n == 0
            || payload_start
                .checked_add(n)
                .is_none_or(|end| end > buf.len())
        {
            break;
        }
        buf[off..payload_start].copy_from_slice(&START_CODE);
        off = payload_start + n;
    }
    buf.truncate(off);
}

/// 4-byte length prefixes (VideoToolbox) to start codes (Annex-B).
pub fn avcc_to_annex_b(avcc: &[u8]) -> Vec<u8> {
    let mut out = avcc.to_vec();
    avcc_to_annex_b_in_place(&mut out);
    out
}

/// Splits an Annex-B stream (3- or 4-byte start codes) into NAL units without start codes.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map_or(data.len(), |&next| next - 3);
        // a 4-byte start code leaves one more zero before the next NAL
        while end > s && data[end - 1] == 0 && k + 1 < starts.len() {
            end -= 1;
        }
        if end > s {
            nals.push(&data[s..end]);
        }
    }
    nals
}

/// Y, Cb and Cr read at one point of a decoded frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    pub y: u8,
    pub cb: u8,
    pub cr: u8,
}

pub struct DecodedFrame {
    pub timestamp_ns: u64,
    pub width: usize,
    pub height: usize,
    pub samples: Vec<Sample>,
    /// The whole Y plane, `width` bytes a row, when the decoder was made with [`Decoder::with_luma`].
    /// It is empty otherwise.
    pub luma: Vec<u8>,
}

struct DecoderOutput {
    sender: Sender<DecodedFrame>,
    /// Points to read, as fractions of the frame width and height
    points: Vec<(f32, f32)>,
    /// Copy the whole Y plane of each frame
    luma: bool,
}

/// An HEVC decoder for tests: it reads a few points from each frame instead of copying it.
pub struct Decoder {
    session: VTDecompressionSessionRef,
    format: CMFormatDescriptionRef,
    output: *mut DecoderOutput,
}

unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(
        config_nals: &[u8],
        points: Vec<(f32, f32)>,
        sender: Sender<DecodedFrame>,
    ) -> Result<Self, String> {
        Self::open(config_nals, points, false, sender)
    }

    /// A decoder that also copies the whole Y plane of each frame, so that a test can compare the
    /// decoded picture with the one that went into the encoder.
    pub fn with_luma(config_nals: &[u8], sender: Sender<DecodedFrame>) -> Result<Self, String> {
        Self::open(config_nals, Vec::new(), true, sender)
    }

    fn open(
        config_nals: &[u8],
        points: Vec<(f32, f32)>,
        luma: bool,
        sender: Sender<DecodedFrame>,
    ) -> Result<Self, String> {
        unsafe {
            let nals = split_annex_b(config_nals);
            if nals.len() < 3 {
                return Err(format!(
                    "expected VPS, SPS and PPS, got {} NALs",
                    nals.len()
                ));
            }
            let pointers: Vec<*const u8> = nals.iter().map(|n| n.as_ptr()).collect();
            let sizes: Vec<usize> = nals.iter().map(|n| n.len()).collect();
            let mut format = ptr::null_mut();
            let status = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                kCFAllocatorDefault,
                nals.len(),
                pointers.as_ptr(),
                sizes.as_ptr(),
                4,
                ptr::null(),
                &mut format,
            );
            if status != 0 {
                return Err(format!(
                    "CMVideoFormatDescriptionCreateFromHEVCParameterSets failed: {status}"
                ));
            }

            let fmts = [
                number_i64(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i64),
                number_i64(kCVPixelFormatType_444YpCbCr8BiPlanarFullRange as i64),
            ];
            let fmt_arr = CFArrayCreate(
                kCFAllocatorDefault,
                fmts.as_ptr(),
                fmts.len() as CFIndex,
                &kCFTypeArrayCallBacks,
            );
            let attrs = dictionary(&[(kCVPixelBufferPixelFormatTypeKey, fmt_arr)]);
            let output = Box::into_raw(Box::new(DecoderOutput {
                sender,
                points,
                luma,
            }));
            let record = VTDecompressionOutputCallbackRecord {
                callback: decode_callback,
                refcon: output as *mut c_void,
            };
            let mut session = ptr::null_mut();
            let status = VTDecompressionSessionCreate(
                kCFAllocatorDefault,
                format,
                ptr::null(),
                attrs,
                &record,
                &mut session,
            );
            for f in fmts {
                CFRelease(f);
            }
            CFRelease(fmt_arr);
            CFRelease(attrs);
            if status != 0 {
                CFRelease(format);
                drop(Box::from_raw(output));
                return Err(format!("VTDecompressionSessionCreate failed: {status}"));
            }
            Ok(Self {
                session,
                format,
                output,
            })
        }
    }

    /// Decodes one Annex-B frame and waits for it.
    pub fn decode(&mut self, timestamp_ns: u64, annex_b: &[u8]) -> Result<(), String> {
        let mut avcc = Vec::with_capacity(annex_b.len() + 16);
        for nal in split_annex_b(annex_b) {
            avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            avcc.extend_from_slice(nal);
        }
        unsafe {
            let mut block = ptr::null_mut();
            let status = CMBlockBufferCreateWithMemoryBlock(
                kCFAllocatorDefault,
                ptr::null_mut(),
                avcc.len(),
                kCFAllocatorDefault,
                ptr::null(),
                0,
                avcc.len(),
                kCMBlockBufferAssureMemoryNowFlag,
                &mut block,
            );
            if status != 0 {
                return Err(format!(
                    "CMBlockBufferCreateWithMemoryBlock failed: {status}"
                ));
            }
            CMBlockBufferReplaceDataBytes(avcc.as_ptr() as *const c_void, block, 0, avcc.len());
            let mut sample = ptr::null_mut();
            let size = avcc.len();
            let status = CMSampleBufferCreateReady(
                kCFAllocatorDefault,
                block,
                self.format,
                1,
                0,
                ptr::null(),
                1,
                &size,
                &mut sample,
            );
            CFRelease(block);
            if status != 0 {
                return Err(format!("CMSampleBufferCreateReady failed: {status}"));
            }
            let status = VTDecompressionSessionDecodeFrame(
                self.session,
                sample,
                0,
                timestamp_ns as *mut c_void,
                ptr::null_mut(),
            );
            VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            CFRelease(sample);
            match status {
                0 => Ok(()),
                _ => Err(format!(
                    "VTDecompressionSessionDecodeFrame failed: {status}"
                )),
            }
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            VTDecompressionSessionInvalidate(self.session);
            CFRelease(self.session);
            CFRelease(self.format);
            drop(Box::from_raw(self.output));
        }
    }
}

extern "C" fn decode_callback(
    refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image: CVPixelBufferRef,
    _pts: CMTime,
    _duration: CMTime,
) {
    if status != 0 || image.is_null() {
        return;
    }
    let output = unsafe { &*(refcon as *const DecoderOutput) };
    unsafe {
        CVPixelBufferLockBaseAddress(image, 1);
        let width = CVPixelBufferGetWidth(image);
        let height = CVPixelBufferGetHeight(image);
        let y_plane = CVPixelBufferGetBaseAddressOfPlane(image, 0) as *const u8;
        let uv_plane = CVPixelBufferGetBaseAddressOfPlane(image, 1) as *const u8;
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(image, 0);
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(image, 1);
        let fmt = CVPixelBufferGetPixelFormatType(image);
        let is_444 = fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange
            || fmt == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange;
        let samples = output
            .points
            .iter()
            .map(|&(fx, fy)| {
                let x = ((fx * width as f32) as usize).min(width - 1);
                let y = ((fy * height as f32) as usize).min(height - 1);
                let uv = if is_444 {
                    uv_plane.add(y * uv_stride + x * 2)
                } else {
                    uv_plane.add((y / 2) * uv_stride + (x / 2) * 2)
                };
                Sample {
                    y: *y_plane.add(y * y_stride + x),
                    cb: *uv,
                    cr: *uv.add(1),
                }
            })
            .collect();
        let luma = if output.luma {
            (0..height)
                .flat_map(|row| std::slice::from_raw_parts(y_plane.add(row * y_stride), width))
                .copied()
                .collect()
        } else {
            Vec::new()
        };
        CVPixelBufferUnlockBaseAddress(image, 1);
        output
            .sender
            .send(DecodedFrame {
                timestamp_ns: source_frame_refcon as u64,
                width,
                height,
                samples,
                luma,
            })
            .ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn split_handles_three_and_four_byte_start_codes() {
        let data = [
            0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 2, 3, 0, 0, 0, 1, 0x44, 4,
        ];
        let nals = split_annex_b(&data);
        assert_eq!(
            nals,
            vec![&[0x40, 1][..], &[0x42, 2, 3][..], &[0x44, 4][..]]
        );
    }

    #[test]
    fn avcc_converts_to_annex_b() {
        let avcc = [0, 0, 0, 2, 0x40, 1, 0, 0, 0, 1, 0x42];
        assert_eq!(
            avcc_to_annex_b(&avcc),
            vec![0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42]
        );
    }

    /// Encodes a frame that is red on the left half and blue on the right half, decodes it, and
    /// checks the colors. Needs the Mac's hardware encoder.
    #[test]
    fn encode_then_decode_keeps_left_and_right_colors() {
        let (tx, rx) = mpsc::channel();
        let config = EncoderConfig {
            width: 1024,
            height: 512,
            fps: 90.0,
            bitrate_bps: 30_000_000,
            full_range: true,
            strict_rate: false,
            key_every: Some(KEY_EVERY),
            max_qp: None,
            real_time: true,
            chroma_location: ChromaLocation::Left,
            bit_depth: BitDepth::Eight,
        };
        let encoder = Encoder::new(&config, tx).expect("encoder");
        for i in 0..5 {
            let mut buffer = encoder.pixel_buffer().expect("pixel buffer");
            let w = buffer.width();
            buffer.with_planes_mut(|y, ys, uv, uvs| {
                for row in 0..512 {
                    y[row * ys..row * ys + w].fill(80);
                }
                for row in 0..256 {
                    for x in 0..w / 2 {
                        // left: red (Cr high); right: blue (Cb high)
                        let (cb, cr) = if x < w / 4 { (90, 240) } else { (240, 110) };
                        uv[row * uvs + x * 2] = cb;
                        uv[row * uvs + x * 2 + 1] = cr;
                    }
                }
            });
            encoder
                .encode(
                    &buffer,
                    Duration::from_millis(i as u64 * 11),
                    1000 + i as u64,
                    i == 0,
                )
                .expect("encode");
        }
        drop(encoder);
        let frames: Vec<EncodedFrame> = rx.try_iter().collect();
        assert_eq!(frames.len(), 5);
        assert!(frames[0].is_idr && frames[0].config_nals.is_some());
        assert!(frames[1..].iter().all(|f| !f.is_idr));
        assert_eq!(frames[2].timestamp_ns, 1002);

        let (dtx, drx) = mpsc::channel();
        let mut decoder = Decoder::new(
            frames[0].config_nals.as_ref().unwrap(),
            vec![(0.25, 0.5), (0.75, 0.5)],
            dtx,
        )
        .expect("decoder");
        for f in &frames {
            decoder.decode(f.timestamp_ns, &f.data).expect("decode");
        }
        let decoded = drx
            .recv_timeout(Duration::from_secs(2))
            .expect("decoded frame");
        assert_eq!((decoded.width, decoded.height), (1024, 512));
        let (left, right) = (decoded.samples[0], decoded.samples[1]);
        assert!(left.cr > 200 && left.cb < 130, "left {left:?}");
        assert!(right.cb > 200 && right.cr < 150, "right {right:?}");
    }

    #[test]
    fn encode_then_decode_444_preserves_full_chroma() {
        let (tx, rx) = mpsc::channel();
        let config = EncoderConfig {
            width: 512,
            height: 256,
            fps: 60.0,
            bitrate_bps: 30_000_000,
            full_range: true,
            strict_rate: false,
            key_every: Some(KEY_EVERY),
            max_qp: Some(14),
            real_time: true,
            chroma_location: ChromaLocation::Left,
            bit_depth: BitDepth::Eight444,
        };
        let encoder = Encoder::new(&config, tx).expect("4:4:4 encoder");
        let mut buffer = encoder.pixel_buffer().expect("4:4:4 pixel buffer");
        assert!(buffer.is_444());
        let w = buffer.width();
        let h = buffer.height();
        buffer.with_planes_mut(|y, ys, uv, uvs| {
            for row in 0..h {
                y[row * ys..row * ys + w].fill(110);
                for x in 0..w {
                    let (cb, cr) = if x < w / 2 { (80, 240) } else { (240, 80) };
                    uv[row * uvs + x * 2] = cb;
                    uv[row * uvs + x * 2 + 1] = cr;
                }
            }
        });
        encoder
            .encode(&buffer, Duration::ZERO, 42, true)
            .expect("encode 444");
        drop(encoder);
        let frames: Vec<EncodedFrame> = rx.try_iter().collect();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].is_idr && frames[0].config_nals.is_some());

        let (dtx, drx) = mpsc::channel();
        let mut decoder = Decoder::new(
            frames[0].config_nals.as_ref().unwrap(),
            vec![(0.25, 0.5), (0.75, 0.5)],
            dtx,
        )
        .expect("4:4:4 decoder");
        decoder
            .decode(frames[0].timestamp_ns, &frames[0].data)
            .expect("decode 444");
        let decoded = drx
            .recv_timeout(Duration::from_secs(2))
            .expect("decoded 444 frame");
        assert_eq!((decoded.width, decoded.height), (512, 256));
        let (left, right) = (decoded.samples[0], decoded.samples[1]);
        assert!(left.cr > 200 && left.cb < 120, "444 left {left:?}");
        assert!(right.cb > 200 && right.cr < 120, "444 right {right:?}");
    }
}
