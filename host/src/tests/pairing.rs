use super::*;
use cranvr_proto::identity::Identity;

fn dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cranvr-pairing-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::remove_file(dir.join(FILE)).ok();
    dir
}

fn key(seed: u8) -> [u8; 32] {
    Identity::from_seed([seed; 32]).public_key()
}

fn ip() -> IpAddr {
    [192, 168, 1, 30].into()
}

#[test]
fn the_host_makes_its_key_once_and_keeps_it_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = dir("host-key");
    std::fs::remove_file(dir.join(HOST_KEY_FILE)).ok();
    let first = host_identity(&dir);
    let again = host_identity(&dir);
    assert_eq!(first.public_key(), again.public_key());
    let mode = std::fs::metadata(dir.join(HOST_KEY_FILE)).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0, "only the user reads the host's seed");
    // A damaged file gives a new key. The host does not crash.
    std::fs::write(dir.join(HOST_KEY_FILE), "not a key").unwrap();
    assert_ne!(host_identity(&dir).public_key(), first.public_key());
}

#[test]
fn the_list_names_the_paired_headsets_with_their_keys() {
    let dir = dir("summary");
    let headset = key(4);
    let pairings = Pairings::load(&dir);
    assert!(pairings.paired().is_empty());
    pairings.add(&headset, "Meta Quest 3");
    assert_eq!(pairings.paired(), [Paired { key: headset, name: "Meta Quest 3".into() }]);
    // A line without a name shows the start of the key
    std::fs::write(dir.join(FILE), format!("{} \n", to_hex(&headset))).unwrap();
    assert_eq!(Pairings::load(&dir).paired(), [Paired { key: headset, name: to_hex(&headset[..4]) }]);
}

#[test]
fn a_forgotten_headset_goes_from_memory_and_the_file_while_others_stay() {
    let dir = dir("forget");
    let (first, second, unknown) = (key(6), key(7), key(8));
    let pairings = Pairings::load(&dir);
    pairings.add(&first, "Meta Quest 3");
    pairings.add(&second, "Second Quest");
    assert_eq!(pairings.forget(&unknown), None);
    assert_eq!(pairings.paired().len(), 2);

    assert_eq!(pairings.forget(&first).as_deref(), Some("Meta Quest 3"));
    assert!(!pairings.contains(&first));
    assert!(pairings.contains(&second));
    assert_eq!(pairings.paired(), [Paired { key: second, name: "Second Quest".into() }]);
    let reloaded = Pairings::load(&dir);
    assert!(!reloaded.contains(&first) && reloaded.contains(&second));

    assert_eq!(pairings.forget(&second).as_deref(), Some("Second Quest"));
    assert!(pairings.paired().is_empty());
    assert!(Pairings::load(&dir).paired().is_empty());
    assert_eq!(std::fs::read_to_string(dir.join(FILE)).unwrap(), "");
}

#[test]
fn a_request_takes_the_answer_of_its_own_key_only() {
    let pairings = Pairings::load(&dir("request"));
    let (headset, other) = (key(1), key(2));
    assert!(pairings.ask(headset, "Meta Quest 3", ip(), 123_456));
    let waiting = pairings.waiting();
    assert_eq!(waiting.len(), 1);
    assert_eq!((waiting[0].name.as_str(), waiting[0].code, waiting[0].ip), ("Meta Quest 3", 123_456, ip()));
    // An answer that names another key does nothing
    assert!(!pairings.answer(&other, true));
    assert_eq!(pairings.answered(&headset), None);
    assert!(pairings.answer(&headset, false));
    assert_eq!(pairings.answered(&headset), Some(false));
    assert_eq!(pairings.answered(&other), None);
    // Withdrawing another key's request does nothing, and withdrawing its own ends it
    pairings.withdraw(&other);
    assert_eq!(pairings.waiting().len(), 1);
    pairings.withdraw(&headset);
    assert!(pairings.waiting().is_empty());
    // A late answer for a request that ended does nothing
    assert!(!pairings.answer(&headset, true));
    assert_eq!(pairings.answered(&headset), None);
}

#[test]
fn one_request_waits_at_a_time() {
    let pairings = Pairings::load(&dir("one"));
    assert!(pairings.ask(key(1), "First", ip(), 1));
    assert!(!pairings.ask(key(2), "Second", ip(), 2));
    assert_eq!(pairings.waiting()[0].name, "First");
    pairings.withdraw(&key(1));
    assert!(pairings.ask(key(2), "Second", ip(), 2));
}

#[test]
fn an_allowed_headset_stays_paired_after_a_restart() {
    let dir = dir("allowed");
    let pairings = Pairings::load(&dir);
    let headset = key(5);
    pairings.add(&headset, "Meta Quest 3");
    // A second add of the same key adds no second line
    pairings.add(&headset, "Meta Quest 3");
    assert_eq!(std::fs::read_to_string(dir.join(FILE)).unwrap().lines().count(), 1);
    assert!(Pairings::load(&dir).contains(&headset));
}

#[test]
fn the_name_of_a_headset_is_short_and_has_no_control_characters() {
    assert_eq!(display_name("Meta Quest 3"), "Meta Quest 3");
    assert_eq!(display_name("\n\u{7}"), "A headset");
    assert_eq!(display_name(""), "A headset");
    assert!(display_name(&"x".repeat(5000)).len() <= 40);
}

#[test]
fn a_name_with_a_line_break_keeps_the_file_to_one_line_for_each_headset() {
    let dir = dir("name");
    let headset = key(3);
    Pairings::load(&dir).add(&headset, "a\nb");
    let text = std::fs::read_to_string(dir.join(FILE)).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(Pairings::load(&dir).contains(&headset));
}
