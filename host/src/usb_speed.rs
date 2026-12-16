//! Reads the negotiated USB speed of a cabled headset from macOS IOKit.
//!
//! A headset connected over `adb reverse` (`127.0.0.1`) has no USB network interface, so Android
//! reports no link speed in `ClientCaps::link_kbps`. macOS still knows the exact negotiated USB
//! bus speed (`Device Speed`) on the headset's `IOUSBHostDevice` registry entry. Reading it lets
//! `StreamCodec::Auto` and the recommended-settings test distinguish USB 3 / Thunderbolt cables
//! (5 Gbps and above) from USB 2.0 cables (480 Mbps).

use std::ffi::{c_char, c_void, CStr};

/// Known XR headset USB vendor IDs used as fallback when the USB product string differs from the
/// headset name reported in `ClientCaps`.
const HEADSET_VENDORS: &[u32] = &[
    0x2833, // Meta / Oculus (Quest 2, Quest Pro, Quest 3, Quest 3S)
    0x2d40, // Pico / ByteDance
    0x0bb4, // HTC Vive
    0x28de, // Valve
];

/// Summary of one active macOS `IOUSBHostDevice` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
struct UsbDevice {
    vendor_id: u32,
    product_name: String,
    kbps: u32,
}

/// Converts Apple's IOKit `Device Speed` enum (`kUSBDeviceSpeed*`) to kilobits per second.
fn speed_code_to_kbps(code: i64) -> Option<u32> {
    match code {
        0 => Some(1_500),      // USB 1.0 Low Speed (1.5 Mbps)
        1 => Some(12_000),     // USB 1.1 Full Speed (12 Mbps)
        2 => Some(480_000),    // USB 2.0 High Speed (480 Mbps)
        3 => Some(5_000_000),  // USB 3.0 / 3.2 Gen 1 SuperSpeed (5 Gbps)
        4 => Some(10_000_000), // USB 3.1 / 3.2 Gen 2 SuperSpeedPlus (10 Gbps)
        5 => Some(20_000_000), // USB 3.2 Gen 2x2 SuperSpeedPlus2 (20 Gbps)
        _ => None,
    }
}

/// Picks the negotiated USB speed for `client_name` from active USB devices.
///
/// Prefers devices whose USB product name matches `client_name`, then falls back to known XR
/// headset vendor IDs. Returns the fastest matching speed when multiple entries match.
fn pick_device_kbps(devices: &[UsbDevice], client_name: &str) -> Option<u32> {
    let needle = client_name.trim().to_ascii_lowercase();
    if !needle.is_empty() {
        let matched = devices
            .iter()
            .filter(|dev| {
                let prod = dev.product_name.trim().to_ascii_lowercase();
                !prod.is_empty() && (prod == needle || prod.contains(&needle) || needle.contains(&prod))
            })
            .map(|dev| dev.kbps)
            .max();
        if matched.is_some() {
            return matched;
        }
    }
    devices
        .iter()
        .filter(|dev| HEADSET_VENDORS.contains(&dev.vendor_id))
        .map(|dev| dev.kbps)
        .max()
}

/// Returns the negotiated USB bus speed in kbps of the connected headset on this Mac, or `None`
/// when no matching USB device is attached.
pub fn headset_usb_kbps(client_name: &str) -> Option<u32> {
    let devices = enumerate_usb_devices();
    pick_device_kbps(&devices, client_name)
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(main_port: u32, matching: *mut c_void, existing: *mut u32) -> i32;
    fn IOIteratorNext(iterator: u32) -> u32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IORegistryEntryCreateCFProperty(entry: u32, key: *const c_void, allocator: *const c_void, options: u32) -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *mut c_void);
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;
    fn CFStringCreateWithBytes(
        alloc: *const c_void,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external: u8,
    ) -> *const c_void;
    fn CFStringGetCString(the_string: *const c_void, buffer: *mut c_char, buffer_size: isize, encoding: u32) -> u8;
}

const CF_NUMBER_SINT64_TYPE: isize = 4;
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

struct IoGuard(u32);

impl Drop for IoGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                IOObjectRelease(self.0);
            }
        }
    }
}

struct CfGuard(*const c_void);

impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CFRelease(self.0.cast_mut());
            }
        }
    }
}

fn cf_string(text: &str) -> Option<CfGuard> {
    let ptr = unsafe {
        CFStringCreateWithBytes(
            std::ptr::null(),
            text.as_ptr(),
            text.len() as isize,
            CF_STRING_ENCODING_UTF8,
            0,
        )
    };
    (!ptr.is_null()).then_some(CfGuard(ptr))
}

fn entry_i64(entry: u32, key: &CfGuard) -> Option<i64> {
    let raw = unsafe { IORegistryEntryCreateCFProperty(entry, key.0, std::ptr::null(), 0) };
    if raw.is_null() {
        return None;
    }
    let guard = CfGuard(raw);
    if unsafe { CFGetTypeID(guard.0) != CFNumberGetTypeID() } {
        return None;
    }
    let mut value: i64 = 0;
    let ok = unsafe {
        CFNumberGetValue(guard.0, CF_NUMBER_SINT64_TYPE, std::ptr::from_mut(&mut value).cast())
    };
    (ok != 0).then_some(value)
}

fn entry_string(entry: u32, key: &CfGuard) -> Option<String> {
    let raw = unsafe { IORegistryEntryCreateCFProperty(entry, key.0, std::ptr::null(), 0) };
    if raw.is_null() {
        return None;
    }
    let guard = CfGuard(raw);
    if unsafe { CFGetTypeID(guard.0) != CFStringGetTypeID() } {
        return None;
    }
    let mut buf = [0u8; 256];
    let ok = unsafe {
        CFStringGetCString(
            guard.0,
            buf.as_mut_ptr().cast::<c_char>(),
            buf.len() as isize,
            CF_STRING_ENCODING_UTF8,
        )
    };
    if ok == 0 {
        return None;
    }
    let cstr = CStr::from_bytes_until_nul(&buf).ok()?;
    Some(cstr.to_string_lossy().into_owned())
}

fn enumerate_usb_devices() -> Vec<UsbDevice> {
    let matching = unsafe { IOServiceMatching(c"IOUSBHostDevice".as_ptr()) };
    if matching.is_null() {
        return Vec::new();
    }
    let mut iter: u32 = 0;
    let kr = unsafe { IOServiceGetMatchingServices(0, matching, &mut iter) };
    if kr != 0 || iter == 0 {
        return Vec::new();
    }
    let _iter_guard = IoGuard(iter);
    let (Some(speed_key), Some(vendor_key), Some(name_key), Some(alt_name_key)) = (
        cf_string("Device Speed"),
        cf_string("idVendor"),
        cf_string("USB Product Name"),
        cf_string("kUSBProductString"),
    ) else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    loop {
        let service = unsafe { IOIteratorNext(iter) };
        if service == 0 {
            break;
        }
        let _service_guard = IoGuard(service);
        let Some(speed_code) = entry_i64(service, &speed_key) else {
            continue;
        };
        let Some(kbps) = speed_code_to_kbps(speed_code) else {
            continue;
        };
        let vendor_id = entry_i64(service, &vendor_key)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let product_name = entry_string(service, &name_key)
            .or_else(|| entry_string(service, &alt_name_key))
            .unwrap_or_default();
        devices.push(UsbDevice { vendor_id, product_name, kbps });
    }
    devices
}

#[cfg(test)]
#[path = "tests/usb_speed.rs"]
mod tests;
