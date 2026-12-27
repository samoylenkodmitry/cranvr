//! ScreenCaptureKit display discovery, stream configuration, still capture, and dirty rectangles.

use crate::display::{self, CGRect};
use block2::RcBlock;
use cranvr_vt::PixelBuffer;
use objc2::{rc::Retained, runtime::AnyClass, AllocAnyThread};
use objc2_core_graphics::kCGColorSpaceSRGB;
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::kCVImageBufferYCbCrMatrix_ITU_R_709_2;
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamFrameInfoContentScale, SCStreamFrameInfoDirtyRects,
};
use std::{ffi::c_void, sync::mpsc, time::Duration};

/// `kCVPixelFormatType_32BGRA`
pub const PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;
/// `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` (`420f`)
pub const PIXEL_FORMAT_420_FULL: u32 = 0x3432_3066;
/// `kCVPixelFormatType_420YpCbCr10BiPlanarFullRange` (`xf20`)
pub const PIXEL_FORMAT_420_10BIT_FULL: u32 = 0x7866_3230;
/// `kCVPixelFormatType_444YpCbCr8BiPlanarFullRange` (`444f`)
pub const PIXEL_FORMAT_444_FULL: u32 = 0x3434_3466;
/// `kCVPixelFormatType_444YpCbCr10BiPlanarFullRange` (`xf44`)
pub const PIXEL_FORMAT_444_10BIT_FULL: u32 = 0x7866_3434;

/// `SCStreamErrorAttemptToStopStreamState` from Apple's `ScreenCaptureKit/SCError.h`.
const SC_STREAM_ERROR_ATTEMPT_TO_STOP_STATE: isize = -3808;

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetImageBuffer(sample: *const c_void) -> *mut c_void;
    fn CMSampleBufferGetSampleAttachmentsArray(
        sample: *const c_void,
        create_if_necessary: u8,
    ) -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(num: *const c_void, num_type: isize, value_ptr: *mut c_void) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGRectMakeWithDictionaryRepresentation(dict: *const c_void, rect: *mut CGRect) -> bool;
}

/// Lets ScreenCaptureKit objects cross threads. They are thread safe for the calls made here.
pub struct SendBox<T>(pub T);
unsafe impl<T> Send for SendBox<T> {}

/// Parameters for [`make_stream_configuration`].
#[derive(Clone, Copy, Debug)]
pub struct StreamConfigSpec {
    pub width: usize,
    pub height: usize,
    pub fps: i32,
    pub yuv: bool,
    pub ten_bit: bool,
    pub shows_cursor: bool,
    pub queue_depth: isize,
    /// Optional crop rectangle in display logical points `(x, y, width, height)`.
    pub source_rect: Option<(f64, f64, f64, f64)>,
}

/// Builds an `SCStreamConfiguration` with exact sRGB primaries and, for YUV output, ITU-R BT.709
/// YCbCr matrix so frames feed directly into VideoToolbox without implicit color conversion.
pub fn make_stream_configuration(spec: StreamConfigSpec) -> Retained<SCStreamConfiguration> {
    make_stream_configuration_with_chroma(spec, false)
}

/// Like [`make_stream_configuration`], selecting native 4:4:4 bi-planar full-range capture
/// (`444f` or `xf44`) when `spec.yuv && chroma_444` so colored desktop text avoids 4:2:0 blur.
pub fn make_stream_configuration_with_chroma(
    spec: StreamConfigSpec,
    chroma_444: bool,
) -> Retained<SCStreamConfiguration> {
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(spec.width);
        config.setHeight(spec.height);
        if let Some((x, y, w, h)) = spec.source_rect {
            let rect = objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(x, y),
                objc2_core_foundation::CGSize::new(w, h),
            );
            config.setSourceRect(rect);
        }
        config.setPixelFormat(if spec.yuv {
            match (chroma_444, spec.ten_bit) {
                (true, true) => PIXEL_FORMAT_444_10BIT_FULL,
                (true, false) => PIXEL_FORMAT_444_FULL,
                (false, true) => PIXEL_FORMAT_420_10BIT_FULL,
                (false, false) => PIXEL_FORMAT_420_FULL,
            }
        } else {
            PIXEL_FORMAT_32BGRA
        });
        config.setColorSpaceName(kCGColorSpaceSRGB);
        if spec.yuv {
            config.setColorMatrix(kCVImageBufferYCbCrMatrix_ITU_R_709_2);
        }
        config.setMinimumFrameInterval(CMTime {
            value: 1,
            timescale: spec.fps.clamp(1, 240),
            flags: CMTimeFlags::Valid,
            epoch: 0,
        });
        config.setQueueDepth(spec.queue_depth);
        config.setShowsCursor(spec.shows_cursor);
    }
    config
}

/// Looks up `id` (or the main display) once in `SCShareableContent`.
pub fn find_display(id: Option<u32>) -> Result<Option<Retained<SCDisplay>>, String> {
    let (sender, receiver) = mpsc::channel();
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let result = match unsafe { Retained::retain(content) } {
                Some(c) => Ok(SendBox(c)),
                None => Err(unsafe { describe_error(error) }),
            };
            sender.send(result).ok();
        },
    );
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
    let content = receiver
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "ScreenCaptureKit did not answer".to_string())?
        .map_err(|e| format!("no screen access ({e}); allow Screen Recording in System Settings"))?
        .0;
    let displays = unsafe { content.displays() };
    Ok(match id {
        Some(target) => displays.iter().find(|d| unsafe { d.displayID() } == target),
        None => {
            let main_id = display::main_display_id();
            displays
                .iter()
                .find(|d| unsafe { d.displayID() } == main_id)
                .or_else(|| displays.firstObject())
        }
    })
}

/// Waits up to 3 seconds for `id` (or the main display) to appear in `SCShareableContent`.
/// Newly attached physical or virtual displays can take a moment to register.
pub fn wait_for_display(id: Option<u32>) -> Result<Retained<SCDisplay>, String> {
    for _ in 0..30 {
        match find_display(id)? {
            Some(display) => return Ok(display),
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    Err(format!("no display {} to capture", id.unwrap_or(0)))
}

/// Starts `stream` and waits until ScreenCaptureKit reports capture has started.
pub fn start_stream(stream: &SCStream) -> Result<(), String> {
    let (sender, receiver) = mpsc::channel();
    let started = RcBlock::new(move |error: *mut NSError| {
        sender
            .send(if error.is_null() {
                Ok(())
            } else {
                Err(unsafe { describe_error(error) })
            })
            .ok();
    });
    unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
    receiver
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "the capture did not start".to_string())?
        .map_err(|e| format!("the capture did not start: {e}"))
}

/// True when `error` reports that an `SCStream` was already stopped or removed by macOS.
///
/// # Safety
/// `error` must be null or a valid pointer to an `NSError`.
pub unsafe fn is_already_stopped(error: *mut NSError) -> bool {
    match error.as_ref() {
        Some(e) => {
            e.code() == SC_STREAM_ERROR_ATTEMPT_TO_STOP_STATE
                || e.localizedDescription()
                    .to_string()
                    .contains("already stopped")
        }
        None => false,
    }
}

/// Formats an `NSError` pointer into a human-readable string.
///
/// # Safety
/// `error` must be null or a valid pointer to an `NSError`.
pub unsafe fn describe_error(error: *mut NSError) -> String {
    match error.as_ref() {
        Some(e) => e.localizedDescription().to_string(),
        None => "unknown error".into(),
    }
}

/// Captures one full-resolution 4:4:4 32BGRA frame of `id` (or the main display) without the mouse
/// cursor via macOS 14+ `SCScreenshotManager`.
pub fn capture_still_bgra(id: Option<u32>) -> Result<PixelBuffer, String> {
    if AnyClass::get(c"SCScreenshotManager").is_none() {
        return Err("SCScreenshotManager requires macOS 14 or newer".into());
    }
    let display =
        find_display(id)?.ok_or_else(|| format!("no display {} to capture", id.unwrap_or(0)))?;
    let display_id = unsafe { display.displayID() };
    let (points_w, points_h) = unsafe { (display.width() as usize, display.height() as usize) };
    let pixels_w = display::display_pixel_width(display_id)
        .map_or(points_w * 2, |pixels| pixels.min(points_w * 2));
    let width = (pixels_w & !1).max(2);
    let height = ((width * points_h / points_w.max(1)) & !1).max(2);

    let filter = unsafe {
        SCContentFilter::initWithDisplay_excludingWindows(
            SCContentFilter::alloc(),
            &display,
            &NSArray::new(),
        )
    };
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(width);
        config.setHeight(height);
        config.setPixelFormat(PIXEL_FORMAT_32BGRA);
        config.setShowsCursor(false);
    }

    let (sender, receiver) = mpsc::channel();
    let handler = RcBlock::new(move |sample: *mut CMSampleBuffer, error: *mut NSError| {
        let result = if !sample.is_null() {
            let image = unsafe { CMSampleBufferGetImageBuffer(sample.cast()) };
            if !image.is_null() {
                Ok(unsafe { PixelBuffer::retain_raw(image) })
            } else {
                Err("screenshot sample buffer had no image".into())
            }
        } else {
            Err(unsafe { describe_error(error) })
        };
        sender.send(result).ok();
    });
    unsafe {
        SCScreenshotManager::captureSampleBufferWithFilter_configuration_completionHandler(
            &filter,
            &config,
            Some(&handler),
        );
    }
    receiver
        .recv_timeout(Duration::from_secs(3))
        .map_err(|_| "SCScreenshotManager timed out".to_string())?
}

/// Extracts OS-reported `SCStreamFrameInfoDirtyRects` from a ScreenCaptureKit `CMSampleBuffer`,
/// scaled into `(x, y, width, height)` pixel rectangles clamped to `width x height`.
///
/// # Safety
/// `sample` must be a valid `CMSampleBufferRef` pointer.
pub unsafe fn extract_dirty_rects(
    sample: *const c_void,
    width: u32,
    height: u32,
) -> Option<Vec<(u32, u32, u32, u32)>> {
    const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;
    let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, 0);
    if attachments.is_null() || CFArrayGetCount(attachments) <= 0 {
        return None;
    }
    let dict = CFArrayGetValueAtIndex(attachments, 0);
    if dict.is_null() {
        return None;
    }
    let dirty_key = SCStreamFrameInfoDirtyRects as *const _ as *const c_void;
    let dirty_arr = CFDictionaryGetValue(dict, dirty_key);
    if dirty_arr.is_null() {
        return None;
    }
    let count = CFArrayGetCount(dirty_arr);
    if count <= 0 || count > 256 {
        return None;
    }
    let mut scale = 1.0f64;
    let scale_key = SCStreamFrameInfoContentScale as *const _ as *const c_void;
    let scale_num = CFDictionaryGetValue(dict, scale_key);
    if !scale_num.is_null() {
        let mut s = 1.0f64;
        if CFNumberGetValue(
            scale_num,
            K_CF_NUMBER_FLOAT64_TYPE,
            &mut s as *mut _ as *mut c_void,
        ) != 0
            && s.is_finite()
            && s > 0.1
        {
            scale = s;
        }
    }
    let mut rects = Vec::with_capacity(count as usize);
    for i in 0..count {
        let rdict = CFArrayGetValueAtIndex(dirty_arr, i);
        if rdict.is_null() {
            continue;
        }
        let mut r = CGRect::default();
        if CGRectMakeWithDictionaryRepresentation(rdict, &mut r) && r.size.x > 0.0 && r.size.y > 0.0
        {
            let x0 = (r.origin.x * scale).floor().clamp(0.0, width as f64) as u32;
            let y0 = (r.origin.y * scale).floor().clamp(0.0, height as f64) as u32;
            let x1 = ((r.origin.x + r.size.x) * scale)
                .ceil()
                .clamp(0.0, width as f64) as u32;
            let y1 = ((r.origin.y + r.size.y) * scale)
                .ceil()
                .clamp(0.0, height as f64) as u32;
            if x1 > x0 && y1 > y0 {
                rects.push((x0, y0, x1 - x0, y1 - y0));
            }
        }
    }
    (!rects.is_empty()).then_some(rects)
}
