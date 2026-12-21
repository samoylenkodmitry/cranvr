//! Checks GitHub releases for a newer Mac build and runs the update.
//!
//! A bundled app reads its version from `Contents/Info.plist`, because `Cargo.toml` stays at `0.1.0`
//! and `scripts/bundle-app.sh` writes the release tag into the bundle. An unbundled run falls back
//! to `CARGO_PKG_VERSION` and skips the automatic check at startup.
//!
//! A Mac that installed cranvr through Homebrew upgrades in place with `brew upgrade --cask`. A Mac
//! that copied the app from a disk image downloads the release `.dmg` into `Downloads` and opens it
//! in Finder.

use std::{
    env, fmt, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, OnceLock},
    thread,
};

const LATEST_RELEASE_API: &str = "https://api.github.com/repos/samoylenkodmitry/cranvr/releases/latest";
const RELEASE_URL_PREFIX: &str = "https://github.com/samoylenkodmitry/cranvr/releases/";
const DOWNLOAD_URL_PREFIX: &str = "https://github.com/samoylenkodmitry/cranvr/releases/download/";
const HOMEBREW_CASK: &str = "samoylenkodmitry/cranvr/cranvr";

/// A semantic version `MAJOR.MINOR.PATCH`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let bare = text.trim().strip_prefix('v').unwrap_or(text.trim());
        let mut parts = bare.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self { major, minor, patch })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The newest published GitHub release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub page_url: String,
    pub dmg_url: Option<String>,
}

/// How this Mac installed cranvr.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallKind {
    Homebrew { brew: PathBuf },
    DiskImage,
}

/// What the update check or installer does now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Installing(Release),
    HomebrewInstalled(Release),
    DiskImageOpened {
        release: Release,
        path: PathBuf,
    },
    CheckFailed(String),
    InstallFailed {
        release: Release,
        reason: String,
    },
}

/// Snapshot of the update state for the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub current: Version,
    pub bundled: bool,
    pub install: InstallKind,
    pub state: State,
    pub dismissed: bool,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            current: Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version { major: 0, minor: 1, patch: 0 }),
            bundled: false,
            install: InstallKind::DiskImage,
            state: State::Idle,
            dismissed: false,
        }
    }
}

impl Status {
    /// Whether the window shows the top update banner.
    #[cfg(test)]
    pub fn show_banner(&self) -> bool {
        !self.dismissed
            && matches!(
                self.state,
                State::Available(_)
                    | State::Installing(_)
                    | State::HomebrewInstalled(_)
                    | State::DiskImageOpened { .. }
                    | State::InstallFailed { .. }
            )
    }
}

struct Store {
    status: Status,
    auto_started: bool,
}

static STORE: OnceLock<Mutex<Store>> = OnceLock::new();

fn store() -> &'static Mutex<Store> {
    STORE.get_or_init(|| {
        let exe = env::current_exe().ok();
        let bundled = exe.as_deref().and_then(bundle_root).is_some();
        let current = exe.as_deref().and_then(current_version_from_exe).unwrap_or_else(fallback_version);
        let install = exe
            .as_deref()
            .map(|path| detect_install(path, &default_caskrooms(), &default_brews()))
            .unwrap_or(InstallKind::DiskImage);
        Mutex::new(Store {
            status: Status { current, bundled, install, state: State::Idle, dismissed: false },
            auto_started: false,
        })
    })
}

fn fallback_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version { major: 0, minor: 1, patch: 0 })
}

/// The `.app` bundle directory containing `exe`, when `exe` lives at `.../*.app/Contents/MacOS/<bin>`.
pub fn bundle_root(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    if macos.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents = macos.parent()?;
    if contents.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let app = contents.parent()?;
    let name = app.file_name()?.to_str()?;
    name.ends_with(".app").then(|| app.to_path_buf())
}

/// Reads `CFBundleShortVersionString` from a bundle's `Info.plist` XML text.
/// Ignores a trailing `-prerelease` tag (such as `0.2.3-dev` on local dev bundles) so a dev build
/// reports its base version instead of falling back to `0.1.0` and offering a downgrade.
pub fn version_from_plist(xml: &str) -> Option<Version> {
    const KEY: &str = "<key>CFBundleShortVersionString</key>";
    let after_key = xml.split_once(KEY)?.1;
    let after_open = after_key.split_once("<string>")?.1;
    let value = after_open.split_once("</string>")?.0.trim();
    let base = value.split_once('-').map_or(value, |(v, _)| v);
    Version::parse(base)
}

fn current_version_from_exe(exe: &Path) -> Option<Version> {
    let plist = bundle_root(exe)?.join("Contents/Info.plist");
    let xml = fs::read_to_string(plist).ok()?;
    version_from_plist(&xml)
}

fn default_caskrooms() -> [PathBuf; 2] {
    [PathBuf::from("/opt/homebrew/Caskroom/cranvr"), PathBuf::from("/usr/local/Caskroom/cranvr")]
}

fn default_brews() -> [PathBuf; 2] {
    [PathBuf::from("/opt/homebrew/bin/brew"), PathBuf::from("/usr/local/bin/brew")]
}

/// Chooses Homebrew when this app runs from `/Applications/cranvr.app` and a Homebrew caskroom plus
/// `brew` binary exist on the Mac.
pub fn detect_install(exe: &Path, caskrooms: &[PathBuf], brews: &[PathBuf]) -> InstallKind {
    let Some(app) = bundle_root(exe) else {
        return InstallKind::DiskImage;
    };
    if app != Path::new("/Applications/cranvr.app") {
        return InstallKind::DiskImage;
    }
    if !caskrooms.iter().any(|dir| dir.is_dir()) {
        return InstallKind::DiskImage;
    }
    if let Some(brew) = brews.iter().find(|path| path.is_file()) {
        InstallKind::Homebrew { brew: brew.clone() }
    } else {
        InstallKind::DiskImage
    }
}

/// Parses GitHub's `/releases/latest` JSON into a validated release.
pub fn parse_release(json: &str) -> Option<Release> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    if value["draft"].as_bool() == Some(true) || value["prerelease"].as_bool() == Some(true) {
        return None;
    }
    let version = Version::parse(value["tag_name"].as_str()?)?;
    let page_url = value["html_url"].as_str()?;
    if !page_url.starts_with(RELEASE_URL_PREFIX) {
        return None;
    }
    let dmg_url = value["assets"].as_array().and_then(|assets| {
        assets.iter().find_map(|asset| {
            let name = asset["name"].as_str()?;
            let url = asset["browser_download_url"].as_str()?;
            (name.ends_with(".dmg") && url.starts_with(DOWNLOAD_URL_PREFIX)).then(|| url.to_string())
        })
    });
    Some(Release { version, page_url: page_url.to_string(), dmg_url })
}

/// Returns the current snapshot for the window.
pub fn view() -> Status {
    store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).status.clone()
}

/// Runs one startup check for bundled apps. Unbundled dev runs skip it so tests stay offline.
pub fn start_auto_check() {
    let should_start = {
        let mut guard = store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.auto_started || !guard.status.bundled {
            false
        } else {
            guard.auto_started = true;
            true
        }
    };
    if should_start {
        spawn_check(false);
    }
}

/// Triggers an update check when idle, for instance after a newer headset connects.
pub fn check_if_idle() {
    let idle = {
        let guard = store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        matches!(guard.status.state, State::Idle)
    };
    if idle {
        spawn_check(true);
    }
}

/// Checks GitHub releases now and shows the banner again if an update exists.
pub fn check_now() {
    spawn_check(true);
}

/// Hides the top update banner for this session. Settings still shows the available version.
pub fn dismiss() {
    let mut guard = store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.status.dismissed = true;
}

fn spawn_check(user_initiated: bool) {
    let current = {
        let mut guard = store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(guard.status.state, State::Checking | State::Installing(_)) {
            return;
        }
        if user_initiated {
            guard.status.dismissed = false;
        }
        guard.status.state = State::Checking;
        guard.status.current
    };
    thread::Builder::new()
        .name("cranvr-update-check".into())
        .spawn(move || {
            let outcome = fetch_latest_release();
            let mut guard = store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match outcome {
                Ok(release) if release.version > current => {
                    guard.status.state = State::Available(release);
                }
                Ok(_) => {
                    guard.status.state = State::UpToDate;
                }
                Err(reason) => {
                    // A failed startup check stays silent so offline Macs see no warning banner.
                    guard.status.state = if user_initiated { State::CheckFailed(reason) } else { State::Idle };
                }
            }
        })
        .ok();
}

fn fetch_latest_release() -> Result<Release, String> {
    let output = Command::new("/usr/bin/curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--connect-timeout",
            "5",
            "--max-time",
            "10",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: cranvr-mac",
            LATEST_RELEASE_API,
        ])
        .output()
        .map_err(|e| format!("Could not run curl: {e}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() {
            format!("GitHub returned status {}", output.status)
        } else {
            detail
        });
    }
    let body = String::from_utf8(output.stdout).map_err(|_| "GitHub response was not UTF-8".to_string())?;
    parse_release(&body).ok_or_else(|| "GitHub returned no valid cranvr release".to_string())
}

/// Runs the one-click update for the currently available release.
pub fn start_install() {
    let (release, install) = {
        let mut guard = store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let release = match &guard.status.state {
            State::Available(r) | State::InstallFailed { release: r, .. } => r.clone(),
            _ => return,
        };
        guard.status.dismissed = false;
        guard.status.state = State::Installing(release.clone());
        (release, guard.status.install.clone())
    };
    thread::Builder::new()
        .name("cranvr-update-install".into())
        .spawn(move || {
            let next = match install {
                InstallKind::Homebrew { brew } => run_homebrew_upgrade(&brew, release),
                InstallKind::DiskImage => download_and_open_dmg(release),
            };
            let mut guard = store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.status.state = next;
        })
        .ok();
}

fn run_homebrew_upgrade(brew: &Path, release: Release) -> State {
    let output = Command::new(brew).args(["upgrade", "--cask", HOMEBREW_CASK]).output();
    match output {
        Ok(out) if out.status.success() => State::HomebrewInstalled(release),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let reason = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                format!("Homebrew exited with status {}", out.status)
            };
            State::InstallFailed { release, reason }
        }
        Err(e) => State::InstallFailed { release, reason: format!("Could not run Homebrew: {e}") },
    }
}

fn download_and_open_dmg(release: Release) -> State {
    let Some(url) = release.dmg_url.clone() else {
        open_url(&release.page_url);
        return State::Available(release);
    };
    let dest = downloads_dir().join(format!("cranvr-{}.dmg", release.version));
    let part = dest.with_extension("dmg.part");
    let output = Command::new("/usr/bin/curl")
        .args(["-fL", "--proto", "=https", "--tlsv1.2", "--connect-timeout", "10", "--max-time", "300", "-o"])
        .arg(&part)
        .arg(&url)
        .output();
    match output {
        Ok(out) if out.status.success() => {
            if let Err(e) = fs::rename(&part, &dest) {
                let _ = fs::remove_file(&part);
                return State::InstallFailed { release, reason: format!("Could not save disk image: {e}") };
            }
            if let Err(e) = Command::new("open").arg(&dest).spawn() {
                return State::InstallFailed { release, reason: format!("The disk image downloaded. macOS could not open it: {e}") };
            }
            State::DiskImageOpened { release, path: dest }
        }
        Ok(out) => {
            let _ = fs::remove_file(&part);
            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let reason = if detail.is_empty() { format!("Download failed with status {}", out.status) } else { detail };
            State::InstallFailed { release, reason }
        }
        Err(e) => {
            let _ = fs::remove_file(&part);
            State::InstallFailed { release, reason: format!("Could not run curl: {e}") }
        }
    }
}

fn downloads_dir() -> PathBuf {
    if let Some(home) = env::var_os("HOME") {
        let dir = PathBuf::from(home).join("Downloads");
        if dir.is_dir() {
            return dir;
        }
    }
    env::temp_dir()
}

pub fn open_url(url: &str) {
    let _ = Command::new("open").arg(url).spawn();
}

/// Stops the host and launches the updated bundle in a new process.
pub fn relaunch_app() {
    let target = env::current_exe()
        .ok()
        .and_then(|exe| bundle_root(&exe))
        .unwrap_or_else(|| PathBuf::from("/Applications/cranvr.app"));
    crate::stop_at_exit();
    let _ = Command::new("open").arg("-n").arg(&target).spawn();
    std::process::exit(0);
}

#[cfg(test)]
#[path = "tests/update.rs"]
mod tests;
