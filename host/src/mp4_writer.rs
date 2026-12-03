//! Hardware HEVC MP4 video writer backed by macOS `AVAssetWriter` and
//! `AVAssetWriterInputPixelBufferAdaptor`.
//!
//! Accepts full or cropped BGRA or NV12 full-range frames, recycling buffers
//! from CoreVideo's adaptor pool so steady-state recording allocates no new
//! IOSurfaces per frame.

use block2::RcBlock;
use cranvr_vt::{ffi::CVPixelBufferRef, PixelBuffer};
use objc2::{rc::Retained, runtime::AnyObject};
use objc2_av_foundation::{
    AVAssetWriter, AVAssetWriterInput, AVAssetWriterInputPixelBufferAdaptor, AVAssetWriterStatus,
    AVFileTypeMPEG4, AVMediaTypeVideo, AVVideoAverageBitRateKey, AVVideoCodecKey,
    AVVideoCodecTypeHEVC, AVVideoCompressionPropertiesKey, AVVideoExpectedSourceFrameRateKey,
    AVVideoHeightKey, AVVideoWidthKey,
};
use objc2_core_media::CMTime;
use objc2_core_video::CVPixelBuffer;
use objc2_foundation::{NSCopying, NSDictionary, NSNumber, NSString, NSURL};
use std::{
    ffi::c_void,
    path::Path,
    ptr,
    sync::mpsc,
    time::Duration,
};

const K_CV_PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;
const K_CV_PIXEL_FORMAT_420_FULL: u32 = 0x3432_3066;
const TIMESCALE: i32 = 1_000_000;
const FINISH_WAIT: Duration = Duration::from_secs(60);

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVPixelBufferPoolCreatePixelBuffer(
        allocator: *const c_void,
        pixel_buffer_pool: *const c_void,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> i32;
}

/// Pixel format written into an [`Mp4Writer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelKind {
    Bgra,
    Nv12Full,
}

impl PixelKind {
    fn cv_format(self) -> u32 {
        match self {
            PixelKind::Bgra => K_CV_PIXEL_FORMAT_32BGRA,
            PixelKind::Nv12Full => K_CV_PIXEL_FORMAT_420_FULL,
        }
    }
}

/// Summary reported after [`Mp4Writer::finish`] completes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mp4Summary {
    pub width: u32,
    pub height: u32,
    pub frames: u64,
    pub duration_ms: u64,
}

/// Streaming hardware HEVC MP4 writer for Mac direct capture.
pub struct Mp4Writer {
    writer: Retained<AVAssetWriter>,
    input: Retained<AVAssetWriterInput>,
    adaptor: Retained<AVAssetWriterInputPixelBufferAdaptor>,
    width: u32,
    height: u32,
    kind: PixelKind,
    frames: u64,
    last_pts_us: Option<i64>,
}

impl Mp4Writer {
    /// Creates and starts an HEVC MP4 writer at `out` with even pixel dimensions.
    pub fn create(
        out: &Path,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        kind: PixelKind,
    ) -> Result<Self, String> {
        let width = (width & !1).max(2);
        let height = (height & !1).max(2);
        let fps = fps.clamp(15, 120);
        let bitrate_bps = bitrate_bps.max(2_000_000);
        std::fs::remove_file(out).ok();

        let url = NSURL::fileURLWithPath(&NSString::from_str(&out.display().to_string()));
        let file_type = unsafe { AVFileTypeMPEG4 }.ok_or("AVFoundation has no MPEG-4 file type")?;
        let writer = unsafe { AVAssetWriter::assetWriterWithURL_fileType_error(&url, file_type) }
            .map_err(|e| format!("AVAssetWriter init: {}", e.localizedDescription()))?;

        let codec_key = unsafe { AVVideoCodecKey }.ok_or("missing AVVideoCodecKey")?;
        let codec_val = unsafe { AVVideoCodecTypeHEVC }.ok_or("missing AVVideoCodecTypeHEVC")?;
        let width_key = unsafe { AVVideoWidthKey }.ok_or("missing AVVideoWidthKey")?;
        let height_key = unsafe { AVVideoHeightKey }.ok_or("missing AVVideoHeightKey")?;
        let comp_key = unsafe { AVVideoCompressionPropertiesKey }.ok_or("missing AVVideoCompressionPropertiesKey")?;
        let bitrate_key = unsafe { AVVideoAverageBitRateKey }.ok_or("missing AVVideoAverageBitRateKey")?;
        let fps_key = unsafe { AVVideoExpectedSourceFrameRateKey }.ok_or("missing AVVideoExpectedSourceFrameRateKey")?;

        let comp_keys = [bitrate_key, fps_key];
        let comp_vals: [Retained<AnyObject>; 2] = [
            as_obj(NSNumber::new_u32(bitrate_bps)),
            as_obj(NSNumber::new_u32(fps)),
        ];
        let comp_dict = NSDictionary::<NSString, AnyObject>::from_retained_objects(&comp_keys, &comp_vals);

        let settings_keys = [codec_key, width_key, height_key, comp_key];
        let settings_vals: [Retained<AnyObject>; 4] = [
            as_obj(codec_val.copy()),
            as_obj(NSNumber::new_u32(width)),
            as_obj(NSNumber::new_u32(height)),
            as_obj(comp_dict),
        ];
        let settings = NSDictionary::<NSString, AnyObject>::from_retained_objects(&settings_keys, &settings_vals);

        let media_type = unsafe { AVMediaTypeVideo }.ok_or("missing AVMediaTypeVideo")?;
        let input = unsafe {
            AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(media_type, Some(&settings))
        };
        unsafe {
            input.setExpectsMediaDataInRealTime(true);
        }
        if !unsafe { writer.canAddInput(&input) } {
            return Err("AVAssetWriter refused HEVC video input".into());
        }
        unsafe { writer.addInput(&input) };

        let pixel_format_key = NSString::from_str("PixelFormatType");
        let attr_width_key = NSString::from_str("Width");
        let attr_height_key = NSString::from_str("Height");
        let attr_keys: [&NSString; 3] = [&pixel_format_key, &attr_width_key, &attr_height_key];
        let attr_vals: [Retained<AnyObject>; 3] = [
            as_obj(NSNumber::new_u32(kind.cv_format())),
            as_obj(NSNumber::new_u32(width)),
            as_obj(NSNumber::new_u32(height)),
        ];
        let source_attrs = NSDictionary::<NSString, AnyObject>::from_retained_objects(&attr_keys, &attr_vals);

        let adaptor = unsafe {
            AVAssetWriterInputPixelBufferAdaptor::assetWriterInputPixelBufferAdaptorWithAssetWriterInput_sourcePixelBufferAttributes(
                &input,
                Some(&source_attrs),
            )
        };

        if !unsafe { writer.startWriting() } {
            let why = unsafe { writer.error() }
                .map(|e| e.localizedDescription().to_string())
                .unwrap_or_else(|| "unknown error".into());
            return Err(format!("AVAssetWriter startWriting failed: {why}"));
        }
        unsafe {
            writer.startSessionAtSourceTime(CMTime::new(0, TIMESCALE));
        }

        Ok(Self { writer, input, adaptor, width, height, kind, frames: 0, last_pts_us: None })
    }

    pub fn kind(&self) -> PixelKind {
        self.kind
    }

    /// Borrows a recycled buffer matching the writer's dimensions and pixel format from the
    /// adaptor's `CVPixelBufferPool`.
    pub fn next_buffer(&self) -> Option<PixelBuffer> {
        let pool = unsafe { self.adaptor.pixelBufferPool() }?;
        let pool_ptr: *const c_void = Retained::as_ptr(&pool).cast();
        let mut raw: CVPixelBufferRef = ptr::null_mut();
        let status = unsafe { CVPixelBufferPoolCreatePixelBuffer(ptr::null(), pool_ptr, &mut raw) };
        if status == 0 && !raw.is_null() {
            Some(unsafe { PixelBuffer::adopt_raw(raw) })
        } else {
            None
        }
    }

    /// Whether VideoToolbox is ready to accept another frame right now without stalling.
    pub fn is_ready(&self) -> bool {
        unsafe { self.input.isReadyForMoreMediaData() }
    }

    /// Appends `buffer` at presentation time `pts_us` microseconds (strictly monotonic).
    /// Returns `Ok(true)` if appended, `Ok(false)` if skipped because the encoder was busy or
    /// `pts_us` was not newer than the previous frame.
    pub fn append(&mut self, buffer: &PixelBuffer, pts_us: i64) -> Result<bool, String> {
        if !self.is_ready() {
            return Ok(false);
        }
        let pts_us = match self.last_pts_us {
            Some(prev) if pts_us <= prev => prev + 1000,
            _ => pts_us.max(0),
        };
        let time = unsafe { CMTime::new(pts_us, TIMESCALE) };
        let cv_ref: &CVPixelBuffer = unsafe { &*(buffer.raw() as *const CVPixelBuffer) };
        let ok = unsafe { self.adaptor.appendPixelBuffer_withPresentationTime(cv_ref, time) };
        if !ok {
            let why = unsafe { self.writer.error() }
                .map(|e| e.localizedDescription().to_string())
                .unwrap_or_else(|| format!("status {:?}", unsafe { self.writer.status() }));
            return Err(format!("AVAssetWriter append failed: {why}"));
        }
        self.last_pts_us = Some(pts_us);
        self.frames += 1;
        Ok(true)
    }

    /// Finalizes the MP4 container and waits for `AVAssetWriter` to flush its `moov` atom.
    pub fn finish(self) -> Result<Mp4Summary, String> {
        if self.frames == 0 {
            unsafe { self.writer.cancelWriting() };
            return Err("No frames were captured for the recording.".into());
        }
        unsafe { self.input.markAsFinished() };
        let (tx, rx) = mpsc::channel();
        let handler = RcBlock::new(move || {
            tx.send(()).ok();
        });
        unsafe { self.writer.finishWritingWithCompletionHandler(&handler) };
        rx.recv_timeout(FINISH_WAIT)
            .map_err(|_| "Finalizing the Mac recording took too long.".to_string())?;
        if unsafe { self.writer.status() } != AVAssetWriterStatus::Completed {
            let why = unsafe { self.writer.error() }
                .map(|e| e.localizedDescription().to_string())
                .unwrap_or_default();
            return Err(format!("Could not finalize the Mac recording: {why}"));
        }
        let duration_ms = self.last_pts_us.unwrap_or(0).max(0) as u64 / 1000;
        Ok(Mp4Summary { width: self.width, height: self.height, frames: self.frames, duration_ms })
    }
}

fn as_obj<T: objc2::Message>(value: Retained<T>) -> Retained<AnyObject> {
    // SAFETY: Every Objective-C object upcasts to `AnyObject`.
    unsafe { Retained::cast_unchecked(value) }
}
