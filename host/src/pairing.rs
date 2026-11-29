//! The headsets that the user paired with the native protocol.
//!
//! A headset has a key (see `cranvr_proto::identity`). The host keeps the keys of the paired
//! headsets in a file in its config folder, one line for each: the public key in hex, a space and
//! the headset's name.
//!
//! A headset that the host does not know waits. The host keeps one [`Request`]
//! at a time: the headset's name and the code that both screens show (see
//! `cranvr_proto::secure::approval_code`). The cranvr app lists the request in the host's status
//! line and sends the user's answer back (`allow KEY` or `deny KEY` on the host's input). An
//! answer for a headset that no request names does nothing. An allowed headset is paired until the
//! user forgets it (`forget KEY` on the host's input).
//!
//! The host has a key of its own, in `host-identity.txt` beside the file of the paired headsets.
//! The headset remembers it when the host accepted the headset the first time. A host with another
//! key is refused afterwards. Keep the file. A host without it gets a new key. The paired headsets
//! then refuse it until their user forgets the old one.

use log::{info, warn};
use cranvr_proto::{
    discovery::clean_name,
    identity::{from_hex, to_hex, Identity, KEY_LEN},
};
use std::{net::IpAddr, path::PathBuf, sync::Mutex};

const FILE: &str = "paired-headsets.txt";
const HOST_KEY_FILE: &str = "host-identity.txt";

/// What the host shows and saves of a headset's name: the headset chose it, so it has no control
/// characters (a name with a line break would break the file's lines) and it is short. A headset
/// without a name is "A headset".
pub fn display_name(name: &str) -> String {
    Some(clean_name(name)).filter(|name| !name.is_empty()).unwrap_or_else(|| "A headset".to_owned())
}

/// The name of this Mac as its user knows it, such as "Dmitry's MacBook Pro". The headset lists
/// the Mac by it.
pub fn mac_name() -> String {
    let ask = |program: &str, args: &[&str]| {
        std::process::Command::new(program)
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|text| clean_name(&text))
            .filter(|name| !name.is_empty())
    };
    ask("scutil", &["--get", "ComputerName"]).or_else(|| ask("hostname", &[])).unwrap_or_else(|| "This Mac".to_owned())
}

/// The host's key. It comes from `host-identity.txt` in `config_dir`. A host that has none makes a key and
/// saves it there, readable by the user alone. When the file cannot be written the key lasts for
/// this run only. The headsets that paired with the old key then refuse the host.
pub fn host_identity(config_dir: &std::path::Path) -> Identity {
    let path = config_dir.join(HOST_KEY_FILE);
    if let Some(seed) = std::fs::read_to_string(&path).ok().and_then(|text| from_hex(&text)) {
        return Identity::from_seed(seed);
    }
    let identity = Identity::generate().expect("random numbers for the host's key");
    let saved = crate::private_file::write(&path, format!("{}\n", to_hex(&identity.seed())).as_bytes());
    match saved {
        Ok(()) => info!("Native protocol: made the host's key in {}", path.display()),
        Err(e) => warn!("Native protocol: the host's key was not saved to {}: {e}. Paired headsets refuse the host at its next start.", path.display()),
    }
    identity
}

/// A headset that the user paired with this host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paired {
    pub key: [u8; KEY_LEN],
    pub name: String,
}

/// A headset that waits for the user's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub key: [u8; KEY_LEN],
    pub name: String,
    pub ip: IpAddr,
    /// The code that the headset shows too
    pub code: u32,
    /// The user's answer, once given
    answer: Option<bool>,
}

pub struct Pairings {
    path: PathBuf,
    keys: Mutex<Vec<([u8; KEY_LEN], String)>>,
    request: Mutex<Option<Request>>,
}

impl Pairings {
    /// Reads the file in `config_dir`.
    pub fn load(config_dir: &std::path::Path) -> Self {
        let path = config_dir.join(FILE);
        let keys: Vec<_> = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let (key, name) = line.split_once(' ').unwrap_or((line, ""));
                Some((from_hex(key)?, name.trim().to_owned()))
            })
            .collect();
        if !keys.is_empty() {
            info!("Native protocol: {} paired headsets in {}", keys.len(), path.display());
        }
        Self { path, keys: Mutex::new(keys), request: Mutex::new(None) }
    }

    /// What the `native` status line says about pairing: each paired headset with its key and name
    /// (the start of the key for a headset without a name).
    pub fn paired(&self) -> Vec<Paired> {
        self
            .keys
            .lock()
            .unwrap()
            .iter()
            .map(|(key, name)| Paired { key: *key, name: if name.is_empty() { to_hex(&key[..4]) } else { name.clone() } })
            .collect()
    }

    pub fn contains(&self, key: &[u8; KEY_LEN]) -> bool {
        self.keys.lock().unwrap().iter().any(|(known, _)| known == key)
    }

    /// Starts a request for the headset with `key`. It fails while another headset waits: the
    /// user sees one request at a time.
    pub fn ask(&self, key: [u8; KEY_LEN], name: &str, ip: IpAddr, code: u32) -> bool {
        let mut request = self.request.lock().unwrap();
        if request.is_some() {
            return false;
        }
        *request = Some(Request { key, name: display_name(name), ip, code, answer: None });
        true
    }

    /// The headsets that wait for the user's answer
    pub fn waiting(&self) -> Vec<Request> {
        self.request.lock().unwrap().iter().cloned().collect()
    }

    /// Records the user's answer for the headset with `key`. It returns whether a request for that
    /// key waited. The key names the request, so a late click on an old card cannot allow the
    /// headset of a newer request.
    pub fn answer(&self, key: &[u8; KEY_LEN], allow: bool) -> bool {
        match self.request.lock().unwrap().as_mut().filter(|request| request.key == *key) {
            Some(request) => {
                request.answer = Some(allow);
                true
            }
            None => false,
        }
    }

    /// The user's answer for the request of `key`, if it came
    pub fn answered(&self, key: &[u8; KEY_LEN]) -> Option<bool> {
        self.request.lock().unwrap().as_ref().filter(|request| request.key == *key).and_then(|request| request.answer)
    }

    /// Ends the request of `key`, whatever became of it
    pub fn withdraw(&self, key: &[u8; KEY_LEN]) {
        let mut request = self.request.lock().unwrap();
        if request.as_ref().is_some_and(|request| request.key == *key) {
            *request = None;
        }
    }

    /// Writes all paired headsets to `paired-headsets.txt` through a new file that replaces it.
    fn save(&self, keys: &[([u8; KEY_LEN], String)]) -> std::io::Result<()> {
        let mut text = String::new();
        for (key, name) in keys {
            if name.is_empty() {
                text.push_str(&format!("{}\n", to_hex(key)));
            } else {
                text.push_str(&format!("{} {name}\n", to_hex(key)));
            }
        }
        crate::private_file::write(&self.path, text.as_bytes())
    }

    /// Remembers a headset in memory and in the file.
    pub fn add(&self, key: &[u8; KEY_LEN], name: &str) {
        let mut keys = self.keys.lock().unwrap();
        if keys.iter().any(|(known, _)| known == key) {
            return;
        }
        let name = display_name(name);
        keys.push((*key, name.clone()));
        if let Err(e) = self.save(&keys) {
            warn!("Native protocol: the pairing of {name} was not saved to {}: {e}", self.path.display());
        }
    }

    /// Forgets a paired headset in memory and in the file. Returns its name when it was paired.
    pub fn forget(&self, key: &[u8; KEY_LEN]) -> Option<String> {
        let mut keys = self.keys.lock().unwrap();
        let name = keys
            .iter()
            .find(|(known, _)| known == key)
            .map(|(known, name)| if name.is_empty() { to_hex(&known[..4]) } else { name.clone() })?;
        keys.retain(|(known, _)| known != key);
        if let Err(e) = self.save(&keys) {
            warn!("Native protocol: the removal of {name} was not saved to {}: {e}", self.path.display());
        }
        Some(name)
    }
}

#[cfg(test)]
mod tests {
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
}
