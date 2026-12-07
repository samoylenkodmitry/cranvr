//! The ScreenCaptureKit calls of the desktop view: a display to capture and the start of a stream.
//! They need Screen Recording, which macOS asks for on first use.

use block2::RcBlock;
use cranvr_vt::PixelBuffer;
use objc2::{rc::Retained, runtime::AnyClass, AllocAnyThread};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStream, SCStreamConfiguration,
};
use std::{ffi::c_void, sync::mpsc, time::Duration};

const K_CV_PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241;

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetImageBuffer(sample: *const c_void) -> *mut c_void;
}

/// Lets ScreenCaptureKit objects cross threads. They are thread safe for the calls made here.
pub struct SendBox<T>(pub T);
unsafe impl<T> Send for SendBox<T> {}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
}

/// The display with this ID, or the main one. A display that macOS just added can take a moment
/// to show up in ScreenCaptureKit's list, so the lookup tries for a few seconds.
pub fn display(id: Option<u32>) -> Result<Retained<SCDisplay>, String> {
    for _ in 0..30 {
        match find_display(id)? {
            Some(display) => return Ok(display),
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    Err(format!("no display {} to capture", id.unwrap_or(0)))
}

fn find_display(id: Option<u32>) -> Result<Option<Retained<SCDisplay>>, String> {
    let (sender, receiver) = mpsc::channel();
    let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let result = match unsafe { Retained::retain(content) } {
            Some(c) => Ok(SendBox(c)),
            None => Err(describe(error)),
        };
        sender.send(result).ok();
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
    let content = receiver
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "ScreenCaptureKit did not answer".to_string())?
        .map_err(|e| format!("no screen access ({e}); allow cranvr under Screen Recording in System Settings"))?
        .0;
    let displays = unsafe { content.displays() };
    Ok(match id {
        Some(id) => displays.iter().find(|d| unsafe { d.displayID() } == id),
        None => {
            let main_id = unsafe { CGMainDisplayID() };
            displays.iter().find(|d| unsafe { d.displayID() } == main_id).or_else(|| displays.firstObject())
        }
    })
}

/// Starts `stream` and waits until it runs.
pub fn start(stream: &SCStream) -> Result<(), String> {
    let (sender, receiver) = mpsc::channel();
    let started = RcBlock::new(move |error: *mut NSError| {
        sender.send(if error.is_null() { Ok(()) } else { Err(describe(error)) }).ok();
    });
    unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
    receiver
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "the capture did not start".to_string())?
        .map_err(|e| format!("the capture did not start: {e}"))
}

/// `SCStreamErrorAttemptToStopStreamState` from Apple's `ScreenCaptureKit/SCError.h`.
const SC_STREAM_ERROR_ATTEMPT_TO_STOP_STATE: isize = -3808;

/// True when `error` reports that an `SCStream` was already stopped or removed by macOS.
pub fn is_already_stopped(error: *mut NSError) -> bool {
    match unsafe { error.as_ref() } {
        Some(e) => {
            e.code() == SC_STREAM_ERROR_ATTEMPT_TO_STOP_STATE
                || e.localizedDescription().to_string().contains("already stopped")
        }
        None => false,
    }
}

pub fn describe(error: *mut NSError) -> String {
    match unsafe { error.as_ref() } {
        Some(e) => e.localizedDescription().to_string(),
        None => "unknown error".into(),
    }
}

/// Captures one full-resolution 4:4:4 32BGRA frame of `id` (or the main display) without the mouse
/// cursor via macOS 14+ `SCScreenshotManager`. Callers fall back to the live stream frame on older
/// macOS versions or errors.
pub fn capture_still_bgra(id: Option<u32>) -> Result<PixelBuffer, String> {
    if AnyClass::get(c"SCScreenshotManager").is_none() {
        return Err("SCScreenshotManager requires macOS 14 or newer".into());
    }
    let display = find_display(id)?.ok_or_else(|| format!("no display {} to capture", id.unwrap_or(0)))?;
    let display_id = unsafe { display.displayID() };
    let (points_w, points_h) = unsafe { (display.width() as usize, display.height() as usize) };
    let pixels_w = crate::display_modes::pixel_width(display_id).map_or(points_w * 2, |pixels| pixels.min(points_w * 2));
    let width = (pixels_w & !1).max(2);
    let height = ((width * points_h / points_w.max(1)) & !1).max(2);

    let filter = unsafe {
        SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &NSArray::new())
    };
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(width);
        config.setHeight(height);
        config.setPixelFormat(K_CV_PIXEL_FORMAT_32BGRA);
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
            Err(describe(error))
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
