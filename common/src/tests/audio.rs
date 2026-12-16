use super::AudioOutput;

#[test]
fn audio_output_modes_roundtrip_and_expose_routing_flags() {
    for mode in AudioOutput::ALL {
        assert_eq!(AudioOutput::parse(mode.name()), Some(mode));
        assert!(!mode.label().is_empty());
    }
    assert_eq!(AudioOutput::parse("unknown"), None);

    assert!(AudioOutput::HeadsetOnly.sends_to_headset());
    assert!(AudioOutput::HeadsetOnly.mutes_mac());
    assert!(AudioOutput::HeadsetOnly.needs_tap());

    assert!(AudioOutput::Both.sends_to_headset());
    assert!(!AudioOutput::Both.mutes_mac());
    assert!(AudioOutput::Both.needs_tap());

    assert!(!AudioOutput::MacOnly.sends_to_headset());
    assert!(!AudioOutput::MacOnly.mutes_mac());
    assert!(!AudioOutput::MacOnly.needs_tap());

    assert!(!AudioOutput::Muted.sends_to_headset());
    assert!(AudioOutput::Muted.mutes_mac());
    assert!(AudioOutput::Muted.needs_tap());
}
