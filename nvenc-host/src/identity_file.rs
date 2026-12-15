//! Persistent host Ed25519 identity file (`0o600` hex seed) so Quest headsets keep trusting
//! `cranvr-nvenc-host` and auto-connect across restarts without re-pairing.

use cranvr_proto::identity::{from_hex, to_hex, Identity};
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

const PRIVATE_MODE: u32 = 0o600;

/// Loads an existing 32-byte hex Ed25519 seed from `path`, or generates and atomically writes
/// a new `0o600` identity file when `path` does not exist.
///
/// An existing file whose contents are malformed returns `ErrorKind::InvalidData` rather than
/// silently rotating the host key and breaking paired headsets.
pub fn load_or_create_identity(path: &Path) -> io::Result<Identity> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let seed = from_hex(&text).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("malformed host identity seed in {}", path.display()),
                )
            })?;
            Ok(Identity::from_seed(seed))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let identity = Identity::generate()?;
            let mut tmp = path.as_os_str().to_owned();
            tmp.push(".new");
            let tmp_path = Path::new(&tmp);
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(PRIVATE_MODE)
                .open(tmp_path)?;
            file.set_permissions(Permissions::from_mode(PRIVATE_MODE))?;
            file.write_all(format!("{}\n", to_hex(&identity.seed())).as_bytes())?;
            file.sync_all()?;
            fs::rename(tmp_path, path)?;
            Ok(identity)
        }
        Err(err) => Err(err),
    }
}
