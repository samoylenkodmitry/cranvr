//! A display of this Mac that exists only for the headset. macOS treats it as one more monitor:
//! windows move onto it. The desktop view captures it. It lasts as long as the host.
//!
//! macOS has no public call for this. The classes are CoreGraphics' CGVirtualDisplay family,
//! which DeskPad and BetterDisplay use too; the host reaches them through the Objective-C
//! runtime, so a macOS without them only loses this feature.
//!
//! While a headset streams, the virtual display can be the main one. macOS then moves the menu
//! bar, the Dock and the windows of the main display into VR. New windows open there too. The change applies to this process only
//! (kCGConfigureForAppOnly), so macOS undoes it when the host ends.

use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::{
    msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject},
};
use objc2_foundation::{NSArray, NSSize, NSString};
use std::ffi::{c_void, CStr};

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGPoint,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGBeginDisplayConfiguration(config: *mut *mut c_void) -> i32;
    fn CGConfigureDisplayOrigin(config: *mut c_void, display: u32, x: i32, y: i32) -> i32;
    fn CGConfigureDisplayMirrorOfDisplay(config: *mut c_void, display: u32, master: u32) -> i32;
    fn CGCompleteDisplayConfiguration(config: *mut c_void, option: u32) -> i32;
    fn CGCancelDisplayConfiguration(config: *mut c_void) -> i32;
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayCopyDisplayMode(display: u32) -> *const c_void;
    fn CGDisplayCopyAllDisplayModes(display: u32, options: *const c_void) -> *const c_void;
    fn CGDisplayModeGetWidth(mode: *const c_void) -> usize;
    fn CGDisplayModeGetHeight(mode: *const c_void) -> usize;
    fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *const c_void) -> usize;
    fn CGDisplayModeRetain(mode: *const c_void) -> *const c_void;
    fn CGDisplayModeRelease(mode: *const c_void);
    fn CGConfigureDisplayWithDisplayMode(config: *mut c_void, display: u32, mode: *const c_void, options: *const c_void) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
    fn CFRelease(object: *mut c_void);
}

/// A display's mode as macOS gave it.
struct DisplayMode(*const c_void);

impl DisplayMode {
    fn current(display: u32) -> Option<Self> {
        let mode = unsafe { CGDisplayCopyDisplayMode(display) };
        (!mode.is_null()).then_some(Self(mode))
    }

    /// Finds a mode on `display` matching `points` and backing `pixels`.
    fn find(display: u32, points: (usize, usize), pixels: (usize, usize)) -> Option<Self> {
        unsafe {
            let all = CGDisplayCopyAllDisplayModes(display, std::ptr::null());
            if all.is_null() {
                return None;
            }
            let mut matched = None;
            for i in 0..CFArrayGetCount(all) {
                let mode = CFArrayGetValueAtIndex(all, i);
                if (CGDisplayModeGetWidth(mode), CGDisplayModeGetHeight(mode)) == points
                    && (CGDisplayModeGetPixelWidth(mode), CGDisplayModeGetPixelHeight(mode)) == pixels
                {
                    matched = Some(Self(CGDisplayModeRetain(mode)));
                    break;
                }
            }
            CFRelease(all.cast_mut());
            matched
        }
    }

    /// Points and pixels
    fn size(&self) -> [usize; 4] {
        unsafe {
            [
                CGDisplayModeGetWidth(self.0),
                CGDisplayModeGetHeight(self.0),
                CGDisplayModeGetPixelWidth(self.0),
                CGDisplayModeGetPixelHeight(self.0),
            ]
        }
    }
}

impl Drop for DisplayMode {
    fn drop(&mut self) {
        unsafe { CGDisplayModeRelease(self.0) };
    }
}

const CONFIGURE_FOR_APP_ONLY: u32 = 0;
/// An arrangement that outlives the process. A helper's arrangement must: macOS undoes an
/// arrangement for the app only when the app ends, and while it removes the helper's display it
/// mirrored the main display onto it, at the virtual display's size.
const CONFIGURE_FOR_SESSION: u32 = 1;

/// Modes for a HiDPI virtual display of `width` x `height` points (`2*width` x `2*height` pixels).
fn requested_modes(width: u32, height: u32) -> Result<[(u32, u32); 2], String> {
    if width == 0 || height == 0 {
        return Err("the virtual display's size must be positive".into());
    }
    let pixels_wide = width.checked_mul(2).ok_or("the virtual display's width overflows")?;
    let pixels_high = height.checked_mul(2).ok_or("the virtual display's height overflows")?;
    Ok([(pixels_wide, pixels_high), (width, height)])
}

/// Formats a display's logical points, origin, backing pixels and scale factor for the host log.
fn format_description(points_w: usize, points_h: usize, origin_x: f64, origin_y: f64, pixels_w: usize, pixels_h: usize) -> String {
    let scale = if points_w > 0 { pixels_w as f64 / points_w as f64 } else { 1.0 };
    let scale_text = if (scale - scale.round()).abs() < 0.01 {
        format!("{}x", scale.round() as u32)
    } else {
        format!("{scale:.2}x")
    };
    format!("{points_w} x {points_h} points at ({origin_x}, {origin_y}), {pixels_w} x {pixels_h} pixels ({scale_text})")
}

/// True when `mode` (`[points_w, points_h, pixels_w, pixels_h]`) matches the requested logical
/// size at 2x HiDPI backing resolution.
fn is_hidpi_mode(mode: [usize; 4], (width, height): (u32, u32)) -> bool {
    mode == [width as usize, height as usize, width as usize * 2, height as usize * 2]
}

/// Parses the `mode PW PH PXW PXH` line from `--display-mode`.
fn parse_mode_line(line: &str) -> Option<[usize; 4]> {
    let mut parts = line.trim().strip_prefix("mode ")?.split_whitespace();
    let mode = [parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?];
    parts.next().is_none().then_some(mode)
}

pub struct VirtualDisplay {
    _display: Retained<AnyObject>,
    _queue: DispatchRetained<DispatchQueue>,
    pub id: u32,
    /// Actual macOS `[points_w, points_h, pixels_w, pixels_h]` verified in a fresh process after
    /// display creation (the RunLoop-less host's own CoreGraphics cache stays stale for new displays).
    mode: Option<[usize; 4]>,
    /// Where each display sat before this one became the main display
    saved_origins: Option<Vec<(u32, i32, i32)>>,
}

// The display object is only kept alive; no call goes to it after creation.
unsafe impl Send for VirtualDisplay {}

impl VirtualDisplay {
    /// A display of `width` x `height` points, HiDPI, at `refresh_rate`. It goes to the right of
    /// the displays there are, as an extra screen: macOS by itself made a new display the main
    /// one and mirrored the others to it, which changed their resolution.
    pub fn create(width: u32, height: u32, refresh_rate: f64) -> Result<Self, String> {
        Self::create_numbered(width, height, refresh_rate, 1, CONFIGURE_FOR_APP_ONLY)
    }

    /// Like `create`. macOS tells displays apart by `serial`, so each display at a time needs its
    /// own. `option` says how long the arrangement lasts.
    fn create_numbered(width: u32, height: u32, refresh_rate: f64, serial: u32, option: u32) -> Result<Self, String> {
        let before: Vec<(u32, CGRect)> = active_displays().into_iter().map(|d| (d, unsafe { CGDisplayBounds(d) })).collect();
        let modes: Vec<(u32, DisplayMode)> = before.iter().filter_map(|&(d, _)| DisplayMode::current(d).map(|m| (d, m))).collect();
        let mut display = Self::create_display(width, height, refresh_rate, serial)?;
        // The display comes online a moment after its settings
        for _ in 0..40 {
            if active_displays().contains(&display.id) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        // macOS keeps settings for each set of displays. For a set with this display it may bring
        // back an old mode of a display that was there: a TV set to 3840 x 2160 at 1x went back
        // to the scaled 3008 x 1692 mode it had with this display before. Each display gets its
        // mode back.
        let changed = |modes: &[(u32, DisplayMode)]| -> Vec<(u32, *const c_void)> {
            modes
                .iter()
                .filter(|(d, m)| DisplayMode::current(*d).is_some_and(|now| now.size() != m.size()))
                .map(|(d, m)| (*d, m.0))
                .collect()
        };
        for _ in 0..10 {
            if !changed(&modes).is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let restore = changed(&modes);
        let right = before.iter().map(|(_, b)| (b.origin.x + b.size.x) as i32).max().unwrap_or(0);
        let mut layout: Vec<(u32, i32, i32)> = before.iter().map(|(d, b)| (*d, b.origin.x as i32, b.origin.y as i32)).collect();
        layout.push((display.id, right, 0));
        // A display that macOS does not let us arrange may mirror the main display, and the main
        // display then drops to the virtual display's size: the display goes again
        // A mode that macOS refuses must not cost the new display
        apply(&layout, true, &restore, option).or_else(|_| apply(&layout, true, &[], option))?;
        display.mode = query_and_ensure_mode(display.id, width, height);
        Ok(display)
    }

    fn create_display(width: u32, height: u32, refresh_rate: f64, serial: u32) -> Result<Self, String> {
        let mode_sizes = requested_modes(width, height)?;
        let (pixels_wide, pixels_high) = mode_sizes[0];
        let class = |name: &CStr| AnyClass::get(name).ok_or_else(|| format!("this macOS has no {}", name.to_string_lossy()));
        let descriptor_class = class(c"CGVirtualDisplayDescriptor")?;
        let display_class = class(c"CGVirtualDisplay")?;
        let settings_class = class(c"CGVirtualDisplaySettings")?;
        let mode_class = class(c"CGVirtualDisplayMode")?;
        let queue = DispatchQueue::new("cranvr.virtual-display", None);
        unsafe {
            let descriptor: Retained<AnyObject> = msg_send![descriptor_class, new];
            let queue_object = DispatchRetained::as_ptr(&queue).as_ptr() as *mut AnyObject;
            // The setter's name differs between macOS versions
            let set_queue: bool = msg_send![&*descriptor, respondsToSelector: objc2::sel!(setQueue:)];
            if set_queue {
                let _: () = msg_send![&*descriptor, setQueue: queue_object];
            } else {
                let _: () = msg_send![&*descriptor, setDispatchQueue: queue_object];
            }
            let name = NSString::from_str("cranvr");
            let _: () = msg_send![&*descriptor, setName: &*name];
            let _: () = msg_send![&*descriptor, setMaxPixelsWide: pixels_wide];
            let _: () = msg_send![&*descriptor, setMaxPixelsHigh: pixels_high];
            // A 27-inch monitor's size: macOS uses it for the default scale
            let _: () = msg_send![&*descriptor, setSizeInMillimeters: NSSize::new(597.0, 336.0)];
            let _: () = msg_send![&*descriptor, setVendorID: 0x6372u32];
            let _: () = msg_send![&*descriptor, setProductID: 0x7672u32];
            let _: () = msg_send![&*descriptor, setSerialNum: serial];

            let allocated: *mut AnyObject = msg_send![display_class, alloc];
            let display: *mut AnyObject = msg_send![allocated, initWithDescriptor: &*descriptor];
            let display = Retained::from_raw(display).ok_or("macOS did not create the virtual display")?;

            let modes: Vec<Retained<AnyObject>> = mode_sizes
                .into_iter()
                .filter_map(|(w, h)| {
                    let allocated: *mut AnyObject = msg_send![mode_class, alloc];
                    let mode: *mut AnyObject = msg_send![allocated, initWithWidth: w, height: h, refreshRate: refresh_rate];
                    Retained::from_raw(mode)
                })
                .collect();
            let settings: Retained<AnyObject> = msg_send![settings_class, new];
            let _: () = msg_send![&*settings, setHiDPI: 1u32];
            let modes = NSArray::from_retained_slice(&modes);
            let _: () = msg_send![&*settings, setModes: &*modes];
            let applied: bool = msg_send![&*display, applySettings: &*settings];
            if !applied {
                return Err("macOS refused the virtual display's modes".into());
            }
            let id: u32 = msg_send![&*display, displayID];
            if id == 0 {
                return Err("the virtual display has no ID".into());
            }
            Ok(Self { _display: display, _queue: queue, id, mode: None, saved_origins: None })
        }
    }

    /// The display's size in points, backing pixels and scale, as macOS set it up.
    pub fn describe(&self) -> String {
        let bounds = unsafe { CGDisplayBounds(self.id) };
        if let Some([pw, ph, pxw, pxh]) = self.mode.or_else(|| DisplayMode::current(self.id).map(|m| m.size())) {
            return format_description(pw, ph, bounds.origin.x, bounds.origin.y, pxw, pxh);
        }
        format!("{} x {} points at ({}, {}), mode unavailable", bounds.size.x, bounds.size.y, bounds.origin.x, bounds.origin.y)
    }

    /// Whether `make_main` moved the displays and `restore` has not put them back yet.
    pub fn is_main(&self) -> bool {
        self.saved_origins.is_some()
    }

    /// Makes this display the main one: it moves to the origin, the others keep their places
    /// around it.
    pub fn make_main(&mut self) -> Result<(), String> {
        if unsafe { CGMainDisplayID() } == self.id {
            return Ok(());
        }
        let displays = active_displays();
        let own = unsafe { CGDisplayBounds(self.id) }.origin;
        let saved: Vec<(u32, i32, i32)> = displays
            .iter()
            .map(|&d| {
                let o = unsafe { CGDisplayBounds(d) }.origin;
                (d, o.x as i32, o.y as i32)
            })
            .collect();
        let moved: Vec<(u32, i32, i32)> = saved.iter().map(|&(d, x, y)| (d, x - own.x as i32, y - own.y as i32)).collect();
        configure(&moved)?;
        self.saved_origins.get_or_insert(saved);
        Ok(())
    }

    /// Puts every display back where it was before `make_main`.
    pub fn restore(&mut self) -> Result<(), String> {
        match self.saved_origins.take() {
            Some(saved) => configure(&saved),
            None => Ok(()),
        }
    }
}

pub fn active_displays() -> Vec<u32> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    ids[..count as usize].to_vec()
}

fn configure(origins: &[(u32, i32, i32)]) -> Result<(), String> {
    apply(origins, false, &[], CONFIGURE_FOR_APP_ONLY)
}

/// Moves the displays to `origins` and sets the `modes`; with `unmirror` every display also stops
/// mirroring.
fn apply(origins: &[(u32, i32, i32)], unmirror: bool, modes: &[(u32, *const c_void)], option: u32) -> Result<(), String> {
    unsafe {
        let mut config = std::ptr::null_mut();
        if CGBeginDisplayConfiguration(&mut config) != 0 {
            return Err("macOS refused a display configuration".into());
        }
        for &(display, mode) in modes {
            if CGConfigureDisplayWithDisplayMode(config, display, mode, std::ptr::null()) != 0 {
                CGCancelDisplayConfiguration(config);
                return Err(format!("macOS refused the earlier mode of display {display}"));
            }
        }
        if unmirror {
            for &(display, _, _) in origins {
                // kCGNullDirectDisplay as the master: no mirroring
                CGConfigureDisplayMirrorOfDisplay(config, display, 0);
            }
        }
        for &(display, x, y) in origins {
            if CGConfigureDisplayOrigin(config, display, x, y) != 0 {
                CGCancelDisplayConfiguration(config);
                return Err(format!("macOS refused to move display {display}"));
            }
        }
        match CGCompleteDisplayConfiguration(config, option) {
            0 => Ok(()),
            e => Err(format!("macOS refused the display arrangement ({e})")),
        }
    }
}


/// Whether this macOS has the classes of virtual displays.
pub fn is_supported() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        [c"CGVirtualDisplayDescriptor", c"CGVirtualDisplay", c"CGVirtualDisplaySettings", c"CGVirtualDisplayMode"].iter().all(|name| AnyClass::get(name).is_some())
    })
}

/// A virtual display in a helper process: `cranvr-host --display-helper W H SERIAL`.
///
/// A process sees the displays as they were when it first asked, and macOS does not update that
/// view in the host, whose main thread runs no event loop. The host's second display then failed
/// to arrange, and macOS mirrored the main display onto it at the virtual display's size. A new
/// process sees the current displays, so each added display gets its own. The display lives as
/// long as the helper: dropping this ends the helper, and macOS removes the display at once.
pub struct DisplayProcess {
    child: std::process::Child,
    pub id: u32,
}

impl DisplayProcess {
    pub fn start(width: u32, height: u32, serial: u32) -> Result<Self, String> {
        use std::{
            io::{BufRead, BufReader},
            process::{Command, Stdio},
        };
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut child = Command::new(exe)
            .args(["--display-helper", &width.to_string(), &height.to_string(), &serial.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("no display helper: {e}"))?;
        let stdout = child.stdout.take().ok_or("the display helper has no output")?;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(stdout).read_line(&mut line).ok();
            sender.send(line).ok();
        });
        let line = receiver.recv_timeout(std::time::Duration::from_secs(10)).unwrap_or_default();
        match line.trim().strip_prefix("display ").and_then(|id| id.parse().ok()) {
            Some(id) => Ok(Self { child, id }),
            None => {
                child.kill().ok();
                child.wait().ok();
                Err(line.trim().strip_prefix("error ").unwrap_or("the display helper did not answer").to_string())
            }
        }
    }

    /// The display's size in points and its place, for the log.
    pub fn describe(&self) -> String {
        let bounds = unsafe { CGDisplayBounds(self.id) };
        format!("{} x {} points at ({}, {})", bounds.size.x, bounds.size.y, bounds.origin.x, bounds.origin.y)
    }
}

impl Drop for DisplayProcess {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

/// The ID of the main display.
pub fn main_display_id() -> u32 {
    unsafe { CGMainDisplayID() }
}

/// The size of a display in points.
pub fn points_of(display: u32) -> [u32; 2] {
    let bounds = unsafe { CGDisplayBounds(display) };
    [bounds.size.x.round() as u32, bounds.size.y.round() as u32]
}

/// The helper's side: makes the display, says its number on stdout and keeps it until stdin
/// closes, as when the host ends.
pub fn helper_main(args: &[String]) -> ! {
    use std::io::{Read, Write};
    let number = |i: usize| args.get(i).and_then(|a| a.parse::<u32>().ok());
    let (Some(width), Some(height), Some(serial)) = (number(0), number(1), number(2)) else {
        println!("error usage: --display-helper WIDTH HEIGHT SERIAL");
        std::process::exit(2);
    };
    match VirtualDisplay::create_numbered(width, height, 60.0, serial, CONFIGURE_FOR_SESSION) {
        Ok(display) => {
            println!("display {}", display.id);
            std::io::stdout().flush().ok();
            let mut rest = Vec::new();
            std::io::stdin().read_to_end(&mut rest).ok();
            drop(display);
            std::process::exit(0)
        }
        Err(e) => {
            println!("error {e}");
            std::process::exit(1)
        }
    }
}

/// Queries a newly created virtual display's real mode in a fresh process (the RunLoop-less host's
/// own CoreGraphics cache stays stale for displays added after startup) and switches it to the
/// requested `width` x `height` 2x HiDPI mode if macOS defaulted to another mode.
fn query_and_ensure_mode(id: u32, width: u32, height: u32) -> Option<[usize; 4]> {
    let exe = std::env::current_exe().ok()?;
    let out = std::process::Command::new(exe)
        .args(["--display-mode", &id.to_string(), &width.to_string(), &height.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().find_map(parse_mode_line)
}

/// Helper entry for `--display-mode ID WIDTH HEIGHT`: verifies the virtual display runs at
/// `WIDTH x HEIGHT` points with `2x` backing pixels, switching to that mode if needed, and prints
/// `mode PW PH PXW PXH` on stdout.
pub fn mode_helper_main(args: &[String]) -> ! {
    let number = |i: usize| args.get(i).and_then(|a| a.parse::<u32>().ok());
    let (Some(id), Some(width), Some(height)) = (number(0), number(1), number(2)) else {
        eprintln!("usage: --display-mode ID WIDTH HEIGHT");
        std::process::exit(2);
    };
    let mut current = None;
    for _ in 0..10 {
        current = DisplayMode::current(id).map(|m| m.size());
        if current.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if !current.is_some_and(|m| is_hidpi_mode(m, (width, height))) {
        let desired_points = (width as usize, height as usize);
        let desired_pixels = (width as usize * 2, height as usize * 2);
        if let Some(target) = DisplayMode::find(id, desired_points, desired_pixels) {
            let _ = apply(&[], false, &[(id, target.0)], CONFIGURE_FOR_SESSION);
            current = DisplayMode::current(id).map(|m| m.size());
        }
    }
    if let Some([pw, ph, pxw, pxh]) = current {
        println!("mode {pw} {ph} {pxw} {pxh}");
        std::process::exit(0);
    }
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_modes_build_requested_hidpi_size_without_hardcoded_list() {
        assert_eq!(requested_modes(1920, 1080).unwrap(), [(3840, 2160), (1920, 1080)]);
        assert_eq!(requested_modes(2560, 1440).unwrap(), [(5120, 2880), (2560, 1440)]);
        assert_eq!(requested_modes(1600, 900).unwrap(), [(3200, 1800), (1600, 900)]);
        assert!(requested_modes(0, 1080).is_err());
        assert!(requested_modes(1920, 0).is_err());
    }

    #[test]
    fn hidpi_mode_check_rejects_1x_and_accepts_2x() {
        assert!(is_hidpi_mode([1920, 1080, 3840, 2160], (1920, 1080)));
        assert!(is_hidpi_mode([2560, 1440, 5120, 2880], (2560, 1440)));
        assert!(!is_hidpi_mode([1920, 1080, 1920, 1080], (1920, 1080)));
        assert!(!is_hidpi_mode([2560, 1440, 2560, 1440], (2560, 1440)));
        assert_eq!(parse_mode_line("mode 1920 1080 3840 2160\n"), Some([1920, 1080, 3840, 2160]));
        assert_eq!(parse_mode_line("garbage"), None);
    }

    #[test]
    fn description_reports_backing_pixels_and_scale() {
        assert_eq!(
            format_description(1920, 1080, 3840.0, 0.0, 3840, 2160),
            "1920 x 1080 points at (3840, 0), 3840 x 2160 pixels (2x)"
        );
        assert_eq!(
            format_description(2560, 1440, 3840.0, 0.0, 5120, 2880),
            "2560 x 1440 points at (3840, 0), 5120 x 2880 pixels (2x)"
        );
        assert_eq!(
            format_description(3840, 2160, 0.0, 0.0, 3840, 2160),
            "3840 x 2160 points at (0, 0), 3840 x 2160 pixels (1x)"
        );
    }

    /// Creates real virtual displays on this Mac for a moment and verifies each reports 2x HiDPI
    /// backing pixels (fails on 1x). Run by hand when no game runs:
    /// `cargo test -p cranvr-host virtual_display::tests::virtual_display_reports_2x_hidpi -- --ignored`
    #[test]
    #[ignore]
    fn virtual_display_reports_2x_hidpi() {
        let host = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/release/cranvr-host");
        for (width, height) in [(1920u32, 1080u32), (2560, 1440)] {
            let display = VirtualDisplay::create(width, height, 60.0).expect("creates virtual display");
            let out = std::process::Command::new(&host)
                .args(["--display-mode", &display.id.to_string(), &width.to_string(), &height.to_string()])
                .output()
                .expect("runs --display-mode");
            assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
            let mode = String::from_utf8_lossy(&out.stdout).lines().find_map(parse_mode_line).expect("mode line");
            assert!(is_hidpi_mode(mode, (width, height)), "expected {width}x{height} at 2x, got {mode:?}");
        }
    }
}
