use super::{address, should_auto_connect, UsbMac, Way};
use cranvr_proto::{identity::KEY_LEN, PROTOCOL_VERSION};

fn mac(way: Way, wifi_only: bool, version: u16) -> UsbMac {
    UsbMac { address: address(), key: Some([7; KEY_LEN]), version, way, wifi_only }
}

#[test]
fn auto_connect_runs_only_for_paired_compatible_usb_mac() {
    assert!(should_auto_connect(&mac(Way::UsbNetwork, false, PROTOCOL_VERSION), true));
    assert!(should_auto_connect(&mac(Way::AdbReverse, false, PROTOCOL_VERSION), true));
    assert!(!should_auto_connect(&mac(Way::UsbNetwork, false, PROTOCOL_VERSION), false), "unpaired Mac waits for user press");
    assert!(!should_auto_connect(&mac(Way::UsbNetwork, true, PROTOCOL_VERSION), true), "Wi-Fi-only Mac declines USB");
    assert!(!should_auto_connect(&mac(Way::UsbNetwork, false, PROTOCOL_VERSION + 1), true), "protocol mismatch declines auto-connect");
}
