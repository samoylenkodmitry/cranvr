//! Wine crash dialog suppression for 64-bit and 32-bit Windows programs.
//!
//! Wine launches `winedbg` with a modal "Program Error" window on an unhandled exception unless
//! both registry views clear `AeDebug\Debugger` and `WineDbg\ShowCrashDialog` is zero. 32-bit
//! WoW64 programs (such as Steam's bootstrapper or `SteamService.exe`) read the `Wow6432Node`
//! view, which stayed on `winedbg` in older prefixes.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{LazyLock, Mutex},
};

const AEDEBUG_64: &str = r"Software\\Microsoft\\Windows NT\\CurrentVersion\\AeDebug";
const AEDEBUG_32: &str = r"Software\\Wow6432Node\\Microsoft\\Windows NT\\CurrentVersion\\AeDebug";
const WINEDBG: &str = r"Software\\Wine\\WineDbg";

const REG_COMMANDS: [&[&str]; 3] = [
    &["reg.exe", "add", r"HKLM\Software\Microsoft\Windows NT\CurrentVersion\AeDebug", "/v", "Debugger", "/t", "REG_SZ", "/d", "", "/f", "/reg:64"],
    &["reg.exe", "add", r"HKLM\Software\Microsoft\Windows NT\CurrentVersion\AeDebug", "/v", "Debugger", "/t", "REG_SZ", "/d", "", "/f", "/reg:32"],
    &["reg.exe", "add", r"HKCU\Software\Wine\WineDbg", "/v", "ShowCrashDialog", "/t", "REG_DWORD", "/d", "0", "/f"],
];

static APPLIED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Disables Wine crash dialogs in `prefix` when its registry still allows them.
/// Returns `Ok(true)` when this call updated the prefix, `Ok(false)` when it already matched.
pub fn ensure_disabled(prefix: &Path, engine: &Path) -> Result<bool, String> {
    if is_disabled(prefix) || APPLIED.lock().unwrap().contains(prefix) {
        return Ok(false);
    }
    let wine = engine.join("bin/wine");
    for args in REG_COMMANDS {
        let status = Command::new(&wine)
            .args(args)
            .env("WINEPREFIX", prefix)
            .env("WINEARCH", "win64")
            .env("WINEDEBUG", "-all")
            .env("MVK_CONFIG_LOG_LEVEL", "0")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("cranvr could not start Wine reg.exe: {e}"))?;
        if !status.success() {
            return Err(format!("Wine reg.exe exited with {status}"));
        }
    }
    APPLIED.lock().unwrap().insert(prefix.to_owned());
    Ok(true)
}

/// Whether `prefix`'s saved registry files disable both 64-bit and 32-bit crash dialogs.
pub fn is_disabled(prefix: &Path) -> bool {
    let Ok(system) = fs::read_to_string(prefix.join("system.reg")) else {
        return false;
    };
    let Ok(user) = fs::read_to_string(prefix.join("user.reg")) else {
        return false;
    };
    reg_value(&system, AEDEBUG_64, "Debugger").as_deref() == Some("\"\"")
        && reg_value(&system, AEDEBUG_32, "Debugger").as_deref() == Some("\"\"")
        && reg_value(&user, WINEDBG, "ShowCrashDialog").as_deref() == Some("dword:00000000")
}

/// Reads the last value assigned to `name` inside `section` of a Wine `.reg` file.
fn reg_value(reg: &str, section: &str, name: &str) -> Option<String> {
    let key_prefix = format!("\"{name}\"=");
    let mut in_section = false;
    let mut found = None;
    for line in reg.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('[') {
            in_section = rest.split_once(']').is_some_and(|(header, _)| header.eq_ignore_ascii_case(section));
            continue;
        }
        if !in_section {
            continue;
        }
        if trimmed.len() >= key_prefix.len() && trimmed[..key_prefix.len()].eq_ignore_ascii_case(&key_prefix) {
            found = Some(trimmed[key_prefix.len()..].trim().to_owned());
        }
    }
    found
}

#[cfg(test)]
#[path = "tests/wine_crash.rs"]
mod tests;
