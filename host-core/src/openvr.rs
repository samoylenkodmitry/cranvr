//! Shared OpenVR / OpenComposite / SteamVR runtime configuration, Steam VDF library helpers,
//! and Steam logon detection reused by macOS `cranvr-app`, Linux `cranvr-nvenc-host`, and CranOS.

#[cfg(feature = "std-fs")]
use crate::launch::OpenVr;

/// Default OpenComposite folder inside a Wine prefix (macOS layout).
pub const RUNTIME: &str = r"C:\opencomposite";
/// OpenComposite folder used under CranOS / Linux container prefixes.
pub const CRANOS_RUNTIME: &str = r"C:\cranvr\opencomposite";
/// CranVR's SteamVR driver folder inside the prefix.
pub const DRIVER: &str = r"C:\cranvr\steamvr";
/// Name of CranVR's SteamVR driver in its hello message.
pub const STEAMVR_DRIVER: &str = "SteamVR (cranvr driver)";

/// Where SteamVR lives inside the prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteamVr {
    pub runtime: String,
    pub config: String,
    pub log: String,
}

fn json_str(path: &str) -> String {
    format!("\"{}\"", path.replace('\\', r"\\"))
}

/// Formats `openvrpaths.vrpath` pointing to an OpenComposite directory (`runtime_win_path`).
pub fn opencomposite_vrpath(runtime_win_path: &str) -> String {
    format!(r#"{{"jsonid": "vrpathreg", "runtime": [{}], "version": 1}}"#, json_str(runtime_win_path))
}

/// Formats `openvrpaths.vrpath` pointing to SteamVR with CranVR's external driver registered.
pub fn steamvr_vrpath(steamvr: &SteamVr) -> String {
    format!(
        r#"{{"config": [{}], "external_drivers": [{}], "jsonid": "vrpathreg", "log": [{}], "runtime": [{}], "version": 1}}"#,
        json_str(&steamvr.config),
        json_str(DRIVER),
        json_str(&steamvr.log),
        json_str(&steamvr.runtime),
    )
}

/// Returns whether a `openvrpaths.vrpath` text currently selects OpenComposite.
pub fn names_opencomposite(text: &str) -> bool {
    text.contains(&RUNTIME.replace('\\', r"\\"))
        || text.contains(&CRANOS_RUNTIME.replace('\\', r"\\"))
}

/// Removes `"blocked_by_safe_mode": true` from `"driver_cranvr"` in `steamvr.vrsettings`,
/// returning the updated JSON text when a change was required.
pub fn unblock_driver_json(text: &str) -> Option<String> {
    let mut values = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let driver = values.get_mut("driver_cranvr").and_then(|d| d.as_object_mut())?;
    if driver.remove("blocked_by_safe_mode").is_none_or(|v| v != serde_json::Value::Bool(true)) {
        return None;
    }
    if driver.is_empty() {
        if let Some(all) = values.as_object_mut() {
            all.remove("driver_cranvr");
        }
    }
    serde_json::to_string_pretty(&values).ok()
}

/// Adds `win_path` (e.g. `D:\\`) to a Steam `libraryfolders.vdf` string when not already present,
/// returning the updated VDF text or `None` if already registered.
pub fn register_library_folder_vdf(existing: Option<&str>, win_path: &str, label: &str) -> Option<String> {
    let escaped = win_path.replace('\\', r"\\");
    match existing {
        None => Some(format!(
            "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"C:\\\\Program Files (x86)\\\\Steam\"\n\t\t\"label\"\t\t\"\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{escaped}\"\n\t\t\"label\"\t\t\"{label}\"\n\t}}\n}}\n"
        )),
        Some(content) => {
            let bare = win_path.trim_end_matches('\\');
            if content.contains(&escaped) || content.contains(&format!("\"{bare}\"")) {
                return None;
            }
            let mut next_idx = 1usize;
            while content
                .lines()
                .any(|line| line.trim() == format!("\"{next_idx}\""))
            {
                next_idx += 1;
            }
            let close_pos = content.rfind('}')?;
            let prefix = &content[..close_pos];
            Some(format!(
                "{prefix}\t\"{next_idx}\"\n\t{{\n\t\t\"path\"\t\t\"{escaped}\"\n\t\t\"label\"\t\t\"{label}\"\n\t}}\n}}\n"
            ))
        }
    }
}

/// Returns whether a Steam `loginusers.vdf` indicates offline mode.
pub fn steam_wants_offline_mode(loginusers_vdf: &str) -> bool {
    loginusers_vdf.lines().any(|line| {
        let mut parts = line.split('"');
        let _ = parts.next();
        let key = parts.next();
        let _ = parts.next();
        let val = parts.next();
        key == Some("WantsOfflineMode") && val == Some("1")
    })
}

/// Returns whether new bytes appended to Steam's `connection_log.txt` show an authenticated user session.
pub fn steam_logon_ready(log_tail: &str, offline: bool) -> bool {
    if offline {
        log_tail.lines().any(|l| l.contains("CCMInterface::SetSteamID( [U:1:"))
    } else {
        log_tail
            .lines()
            .any(|l| l.contains("RecvMsgClientLogOnResponse() : [U:1:") && l.contains("'OK'"))
    }
}

/// Checks whether Wine's `system.reg` already sets `HKLM\SOFTWARE\Khronos\OpenXR\1` `ActiveRuntime`
/// to `expected_runtime_path`.
pub fn system_reg_has_active_runtime(sys_reg: &str, expected_runtime_path: &str) -> bool {
    let target_line = format!("\"ActiveRuntime\"=\"{}\"", expected_runtime_path.replace('\\', r"\\"));
    let mut seen_section = false;
    let mut in_section = false;
    for raw in sys_reg.lines() {
        let line = raw.trim_end_matches('\r');
        if line.starts_with("#arch=win32") {
            if !seen_section {
                return false;
            }
            in_section = false;
            continue;
        }
        if line.starts_with('[') {
            seen_section = true;
            let lower = line.to_ascii_lowercase();
            in_section = lower.starts_with(r"[software\\khronos\\openxr\\1]");
            continue;
        }
        if in_section && line == target_line {
            return true;
        }
    }
    false
}

#[cfg(feature = "std-fs")]
pub mod fs_ops {
    use super::*;
    use std::{
        fs, io,
        path::{Path, PathBuf},
    };

    /// Checks whether OpenComposite's DLL exists inside `prefix` (either `C:\opencomposite` or `C:\cranvr\opencomposite`).
    pub fn opencomposite_runtime_path(prefix: &Path) -> Option<&'static str> {
        if prefix.join("drive_c/opencomposite/bin/vrclient_x64.dll").is_file() {
            Some(RUNTIME)
        } else if prefix.join("drive_c/cranvr/opencomposite/bin/vrclient_x64.dll").is_file() {
            Some(CRANOS_RUNTIME)
        } else {
            None
        }
    }

    pub fn installed(prefix: &Path) -> bool {
        opencomposite_runtime_path(prefix).is_some()
    }

    pub fn driver_installed(prefix: &Path) -> bool {
        prefix.join("drive_c/cranvr/steamvr/driver.vrdrivermanifest").is_file()
    }

    pub fn user_folder(prefix: &Path) -> Option<PathBuf> {
        let users = prefix.join("drive_c/users");
        let own = ["USER", "LOGNAME"]
            .iter()
            .filter_map(|name| std::env::var(name).ok())
            .map(|name| users.join(name))
            .find(|dir| dir.is_dir());
        own.or_else(|| {
            let app_dir = users.join("app");
            if app_dir.is_dir() {
                return Some(app_dir);
            }
            let mut folders: Vec<PathBuf> = fs::read_dir(&users)
                .ok()?
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .is_some_and(|n| n != "Public" && n != "Default")
                })
                .collect();
            folders.sort();
            folders.into_iter().next()
        })
    }

    pub fn path_file(prefix: &Path) -> Option<PathBuf> {
        Some(user_folder(prefix)?.join("AppData/Local/openvr/openvrpaths.vrpath"))
    }

    pub fn opencomposite_log(prefix: &Path) -> Option<PathBuf> {
        Some(user_folder(prefix)?.join("AppData/Local/OpenComposite/logs/opencomposite.log"))
    }

    fn idle_text(prefix: &Path, steamvr: Option<&SteamVr>) -> Option<String> {
        steamvr.filter(|_| driver_installed(prefix)).map(steamvr_vrpath)
    }

    fn read_opt(file: &Path) -> io::Result<Option<String>> {
        match fs::read_to_string(file) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn write_opt(file: &Path, text: Option<&str>) -> io::Result<()> {
        let now = read_opt(file)?;
        if now.as_deref() == text {
            return Ok(());
        }
        match text {
            Some(text) => {
                if let Some(folder) = file.parent() {
                    fs::create_dir_all(folder)?;
                }
                fs::write(file, text)
            }
            None => fs::remove_file(file),
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Saved(pub Option<String>);

    pub fn begin(prefix: &Path, choice: OpenVr, steamvr: Option<&SteamVr>) -> io::Result<Saved> {
        let missing = |what: &str| io::Error::new(io::ErrorKind::NotFound, what.to_owned());
        let text = match choice {
            OpenVr::OpenComposite => {
                let rt = opencomposite_runtime_path(prefix)
                    .ok_or_else(|| missing("the game support has no OpenComposite"))?;
                Some(opencomposite_vrpath(rt))
            }
            OpenVr::SteamVr if !driver_installed(prefix) => {
                return Err(missing("the game support has no SteamVR driver"));
            }
            OpenVr::SteamVr => match steamvr {
                Some(steamvr) => Some(steamvr_vrpath(steamvr)),
                None => {
                    return Err(missing(
                        "SteamVR is not installed: install SteamVR from your Steam library",
                    ));
                }
            },
            OpenVr::Off => None,
        };
        let Some(file) = path_file(prefix) else {
            return if text.is_some() {
                Err(missing("the prefix has no Windows user folder"))
            } else {
                Ok(Saved(None))
            };
        };
        let before = read_opt(&file)?;
        let saved = Saved(if before.as_deref().is_some_and(names_opencomposite) {
            idle_text(prefix, steamvr)
        } else {
            before
        });
        write_opt(&file, text.as_deref())?;
        Ok(saved)
    }

    pub fn end(prefix: &Path, saved: &Saved) -> io::Result<()> {
        match path_file(prefix) {
            Some(file) => write_opt(&file, saved.0.as_deref()),
            None => Ok(()),
        }
    }

    pub fn settle(prefix: &Path, steamvr: Option<&SteamVr>) -> io::Result<bool> {
        let Some(file) = path_file(prefix) else { return Ok(false) };
        if !read_opt(&file)?.as_deref().is_some_and(names_opencomposite) {
            return Ok(false);
        }
        write_opt(&file, idle_text(prefix, steamvr).as_deref())?;
        Ok(true)
    }

    pub fn unblock_driver(settings: &Path) -> io::Result<bool> {
        let Ok(text) = fs::read_to_string(settings) else {
            return Ok(false);
        };
        let Some(updated) = unblock_driver_json(&text) else {
            return Ok(false);
        };
        fs::write(settings, updated)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vdf_and_reg_and_logon_helpers_work_without_shell() {
        let created = register_library_folder_vdf(None, r"D:\", "Host NTFS").unwrap();
        assert!(created.contains(r"D:\\"));
        assert!(register_library_folder_vdf(Some(&created), r"D:\", "Host NTFS").is_none());
        let added_e = register_library_folder_vdf(Some(&created), r"E:\", "Host NTFS").unwrap();
        assert!(added_e.contains("\"2\"") && added_e.contains(r"E:\\"));

        let reg = "[Software\\\\Khronos\\\\OpenXR\\\\1] 1234\n\"ActiveRuntime\"=\"C:\\\\cranvr\\\\basalt\\\\basalt_openxr.json\"\n";
        assert!(system_reg_has_active_runtime(reg, r"C:\cranvr\basalt\basalt_openxr.json"));
        assert!(!system_reg_has_active_runtime(reg, r"C:\other\xr.json"));

        assert!(steam_wants_offline_mode("\t\"WantsOfflineMode\"\t\t\"1\"\n"));
        assert!(!steam_wants_offline_mode("\t\"WantsOfflineMode\"\t\t\"0\"\n"));
        assert!(steam_logon_ready("RecvMsgClientLogOnResponse() : [U:1:12345] 'OK'\n", false));
        assert!(steam_logon_ready("CCMInterface::SetSteamID( [U:1:12345] )\n", true));
    }
}
