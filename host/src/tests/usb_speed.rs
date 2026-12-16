use super::{headset_usb_kbps, pick_device_kbps, speed_code_to_kbps, UsbDevice};

#[test]
fn iokit_usb_query_completes_cleanly() {
    // Exercises live macOS IOKit enumeration and CoreFoundation cleanup without requiring hardware.
    let _ = headset_usb_kbps("Quest 3");
}

#[test]
fn speed_codes_map_usb_generations_to_kbps() {
    assert_eq!(speed_code_to_kbps(0), Some(1_500));
    assert_eq!(speed_code_to_kbps(1), Some(12_000));
    assert_eq!(speed_code_to_kbps(2), Some(480_000));
    assert_eq!(speed_code_to_kbps(3), Some(5_000_000));
    assert_eq!(speed_code_to_kbps(4), Some(10_000_000));
    assert_eq!(speed_code_to_kbps(5), Some(20_000_000));
    assert_eq!(speed_code_to_kbps(-1), None);
    assert_eq!(speed_code_to_kbps(99), None);
}

#[test]
fn picks_client_by_product_name_before_vendor_fallback() {
    let devices = vec![
        UsbDevice { vendor_id: 0x04e8, product_name: "SAMSUNG_Android".into(), kbps: 5_000_000 },
        UsbDevice { vendor_id: 0x2833, product_name: "Quest 3".into(), kbps: 5_000_000 },
        UsbDevice { vendor_id: 0x2188, product_name: "USB3.2 Hub".into(), kbps: 10_000_000 },
    ];
    assert_eq!(pick_device_kbps(&devices, "Quest 3"), Some(5_000_000));
    // Matches by Oculus vendor ID even when client reports a custom hostname.
    assert_eq!(pick_device_kbps(&devices, "My Headset"), Some(5_000_000));
    // USB 2.0 Quest cable stays at 480 Mbps instead of picking an unrelated USB 3 hub.
    let usb2_devices = vec![
        UsbDevice { vendor_id: 0x2833, product_name: "Quest 3".into(), kbps: 480_000 },
        UsbDevice { vendor_id: 0x2188, product_name: "USB3.2 Hub".into(), kbps: 10_000_000 },
    ];
    assert_eq!(pick_device_kbps(&usb2_devices, "Quest 3"), Some(480_000));
    // Returns None when only unrelated USB devices are attached.
    let hubs_only = vec![
        UsbDevice { vendor_id: 0x2188, product_name: "USB3.2 Hub".into(), kbps: 10_000_000 },
    ];
    assert_eq!(pick_device_kbps(&hubs_only, "Quest 3"), None);
}
