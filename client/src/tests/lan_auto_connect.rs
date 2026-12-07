use super::{auto_connect_candidate, FoundHost};
use cranvr_proto::PROTOCOL_VERSION;

fn found(name: &str, ip: [u8; 4], port: u16, fingerprint: u8, paired: bool, version: u16) -> FoundHost {
    FoundHost {
        name: name.into(),
        address: (ip, port).into(),
        fingerprint: [fingerprint; 8],
        version,
        paired,
    }
}

#[test]
fn selects_only_when_single_paired_compatible_mac_answers() {
    assert_eq!(auto_connect_candidate(&[]), None);

    let unpaired = found("Guest Mac", [198, 51, 100, 2], 9950, 1, false, PROTOCOL_VERSION);
    assert_eq!(auto_connect_candidate(std::slice::from_ref(&unpaired)), None);

    let outdated = found("Old Mac", [198, 51, 100, 3], 9950, 2, true, PROTOCOL_VERSION - 1);
    assert_eq!(auto_connect_candidate(std::slice::from_ref(&outdated)), None);

    let mine = found("Studio Mac", [198, 51, 100, 4], 9950, 3, true, PROTOCOL_VERSION);
    // Unpaired and incompatible neighbors do not block auto-connect to the lone paired host
    let mixed = [unpaired.clone(), outdated.clone(), mine.clone()];
    assert_eq!(auto_connect_candidate(&mixed), Some(&mine));

    // Same Mac answering over two interfaces (Ethernet + Wi-Fi) counts as one candidate
    let mine_wifi = found("Studio Mac", [198, 51, 100, 5], 9950, 3, true, PROTOCOL_VERSION);
    assert_eq!(auto_connect_candidate(&[mine.clone(), mine_wifi]), Some(&mine));

    // Two distinct paired Macs stay ambiguous so the user chooses
    let second = found("Laptop Mac", [198, 51, 100, 6], 9950, 4, true, PROTOCOL_VERSION);
    assert_eq!(auto_connect_candidate(&[mine.clone(), second]), None);

    // Same fingerprint on two ports (e.g. a second host instance) stays ambiguous
    let second_port = found("Studio Mac", [198, 51, 100, 4], 9961, 3, true, PROTOCOL_VERSION);
    assert_eq!(auto_connect_candidate(&[mine, second_port]), None);
}

#[test]
fn lan_auto_connect_waits_for_usb_probe_and_stays_off_after_disconnect() {
    let hub: &'static crate::hub::Hub = Box::leak(Box::new(crate::hub::Hub::new()));
    let mine = found("Studio Mac", [198, 51, 100, 4], 9950, 3, true, PROTOCOL_VERSION);
    // Desktop test hub is not live, and before usb probe completes LAN auto-connect stays idle
    assert!(!hub.try_auto_connect_lan(std::slice::from_ref(&mine)));
    hub.attach_phone();
    assert!(!hub.try_auto_connect_lan(std::slice::from_ref(&mine)), "must wait for first USB probe");
    hub.note_usb_probed();
    // Manual disconnect suppresses LAN auto-connect for the rest of the launch
    hub.disconnect();
    assert!(!hub.try_auto_connect_lan(&[mine]), "manual disconnect must suppress auto-connect");
}
