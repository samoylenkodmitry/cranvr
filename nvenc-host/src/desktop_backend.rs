//! Host desktop, window, input, menu and encoder abstractions for `cranvr-nvenc-host`.
//!
//! Implementations connect `cranvr-nvenc-host` to the owning OS desktop (for example CranOS's
//! trusted host desktop bridge) while keeping untrusted game VMs isolated from desktop capture
//! and input authority.

use crate::nvenc_client::NvencCodec;
use cranvr_common::menu::Page;
use cranvr_host_core::{DisplayRect, PackedImage, PixelFormat, WindowInfo};
use cranvr_proto::message::{Cursor, DisplayList, KeyCode, KeyModifiers, Mouse};
use std::path::PathBuf;

/// Completed snapshot of one host desktop or isolated window surface.
#[derive(Clone, Debug)]
pub struct DesktopFrame {
    /// Monotonic counter incremented only when pixel content changes (not on cursor-only moves).
    pub content_seq: u64,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
    /// True when the host's pointer cursor is already painted into `pixels`.
    pub cursor_in_video: bool,
    pub pixels: Vec<u8>,
}

impl DesktopFrame {
    /// Borrows this snapshot as a [`PackedImage`] for cutouts and lossless PNG screenshots.
    pub fn as_packed(&self) -> PackedImage<'_> {
        PackedImage {
            width: self.width,
            height: self.height,
            stride: self.stride,
            format: self.format,
            pixels: &self.pixels,
        }
    }
}

/// Parameters for configuring an independent desktop or window-crop video encoder session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u64,
    pub codec: NvencCodec,
    pub format: PixelFormat,
}

/// Encodes packed 32-bit desktop or cropped window frames into Annex-B HEVC/H.264 units on a
/// session isolated from the 120 Hz VR eye encoder.
pub trait DesktopEncoder: Send {
    /// Initializes or reconfigures the encoder for `cfg`.
    fn configure(&mut self, cfg: DesktopEncoderConfig) -> Result<(), String>;

    /// Encodes `frame` (or `crop` `[x, y, w, h]` inside `frame`) into `bitstream_out`.
    fn encode_frame(
        &mut self,
        frame: &DesktopFrame,
        crop: Option<[u32; 4]>,
        force_idr: bool,
        bitstream_out: &mut Vec<u8>,
    ) -> Result<(), String>;
}

/// Optional sink receiving 48 kHz mono Quest microphone PCM frames when an app or recording wants
/// headset audio input.
pub trait MicrophoneSink: Send + Sync {
    /// Reports whether the host currently wants microphone datagrams from the headset.
    fn is_wanted(&self) -> bool;

    /// Delivers one 10 ms 48 kHz s16le mono PCM datagram captured on the headset.
    fn push_pcm(&self, captured_ns: u64, sequence: u32, pcm: &[u8]);
}

/// Host desktop provider backing virtual desktop panels, lifted windows, freehand cutouts,
/// pointer/keyboard injection, hand menu actions and media directories.
pub trait DesktopBackend: Send + Sync {
    /// Lists the displays available to show as VR panels.
    fn displays(&self) -> DisplayList;

    /// Returns global point bounds and native pixel sizes for all displays.
    fn display_rects(&self) -> Vec<DisplayRect>;

    /// Captures display `stream` only if its content generation exceeds `after_content_seq`.
    /// Returns `None` when the display's pixels did not change.
    fn capture_display(&self, stream: u8, after_content_seq: u64) -> Option<DesktopFrame>;

    /// Captures an isolated surface for lifted `window_id` when supported, avoiding occlusion leaks
    /// from overlapping desktop windows. Returns `None` to fall back to display cropping or when
    /// unchanged.
    fn capture_window(&self, _window_id: u32, _after_content_seq: u64) -> Option<DesktopFrame> {
        None
    }

    /// Lists visible host windows in front-to-back z-order with generation-checked IDs.
    fn windows(&self) -> Vec<WindowInfo> {
        Vec::new()
    }

    /// Raises and focuses `window_id`. Returns `false` if the window closed or its ID is stale.
    fn focus_window(&self, _window_id: u32) -> bool {
        false
    }

    /// Queries the host pointer cursor position on display `stream`, independent of pixel updates.
    fn cursor(&self, _stream: u8) -> Option<Cursor> {
        None
    }

    /// Injects normalized pointer coordinates, button bitmask and 2-axis scroll onto `stream`.
    fn inject_mouse(&self, _stream: u8, _mouse: Mouse) {}

    /// Releases any held mouse buttons and modifier keys on disconnect, timeout or revocation.
    fn release_inputs(&self) {}

    /// Injects Unicode text into the focused host window.
    fn inject_key_text(&self, _text: &str) {}

    /// Injects a physical US ANSI key press and release with modifiers into the focused window.
    fn inject_key(&self, _code: KeyCode, _modifiers: KeyModifiers) {}

    /// Returns host-specific pages (such as CranOS apps and games) for the headset hand menu.
    fn catalog_pages(&self) -> Vec<Page> {
        Vec::new()
    }

    /// Runs a host-specific console action (`ClientMsg::Console`) and returns an optional notice.
    fn run_action(&self, id: &str, _subject: Option<&str>) -> Result<Option<String>, String> {
        Err(format!("Unsupported host action {id}."))
    }

    /// Shows a short user-visible notice on the host desktop (for example `"Saved: ..."`).
    fn notify(&self, _message: &str) {}

    /// Returns `(screenshots_dir, movies_dir)` where cutouts, screenshots and recordings are saved.
    fn media_dirs(&self) -> (PathBuf, PathBuf) {
        (
            cranvr_host_core::screenshots_dir(),
            cranvr_host_core::movies_dir(),
        )
    }

    /// Opens an independent encoder session for one shown display, lifted window or crop recording.
    fn create_encoder(&self) -> Option<Box<dyn DesktopEncoder>> {
        None
    }
}
