//! Native Rust Steam / Wine / OpenComposite / SteamVR launcher for Linux and CranOS containers.
//!
//! Replaces fragile shell glue (`steam.sh`) with shared `cranvr-host-core::openvr` logic,
//! RAII `openvrpaths.vrpath` restoration, host Steam library mounting, headless Steamworks
//! session readiness, and supervised `cranvr-nvenc-host` streaming.

use cranvr_host_core::openvr::{
    fs_ops, opencomposite_vrpath, register_library_folder_vdf, steam_logon_ready,
    steam_wants_offline_mode, steamvr_vrpath, system_reg_has_active_runtime, SteamVr,
    CRANOS_RUNTIME,
};
use std::{
    collections::BTreeMap,
    env, fs, io,
    os::unix::fs::{FileTypeExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const OPENXR_BASALT_JSON: &str = r"C:\cranvr\basalt\basalt_openxr.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectedRuntime {
    OpenComposite,
    SteamVr,
    None,
}

struct VrPathLockGuard {
    dir: PathBuf,
    file: PathBuf,
    locked: bool,
}

impl VrPathLockGuard {
    fn lock_ro(dir: PathBuf, file: PathBuf) -> io::Result<Self> {
        let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o444));
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o555));
        Ok(Self { dir, file, locked: true })
    }
}

impl Drop for VrPathLockGuard {
    fn drop(&mut self) {
        if self.locked {
            let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o755));
            let _ = fs::set_permissions(&self.file, fs::Permissions::from_mode(0o644));
        }
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn is_char_device(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.file_type().is_char_device())
}

fn is_unix_socket(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.file_type().is_socket())
}

fn env_nonempty(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.is_empty())
}

fn same_device_inode(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
        _ => false,
    }
}

const DIRECT_LAUNCH_KEYS: [&str; 9] = [
    "CRANVR_LAUNCH_APPID",
    "CRANVR_LAUNCH_NAME",
    "CRANVR_LAUNCH_INSTALLDIR",
    "CRANVR_LAUNCH_EXE",
    "CRANVR_EYE_PER_PASS",
    "CRANVR_LAUNCH_ARGS",
    "CRANVR_DLL_OVERRIDES",
    "CRANVR_RENDER_SCALE",
    "CRANVR_OPENVR",
];

fn parse_direct_launch_env_text(text: &str, out: &mut BTreeMap<String, String>) {
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            if DIRECT_LAUNCH_KEYS.contains(&k) {
                out.insert(String::from(k), String::from(v.trim_end_matches('\r')));
            }
        }
    }
}

fn merge_dll_overrides(existing: Option<&str>, added: &str) -> String {
    let added = added.trim();
    match existing.map(str::trim).filter(|s| !s.is_empty()) {
        Some(prev) if !added.is_empty() => format!("{prev};{added}"),
        Some(prev) => prev.to_owned(),
        None => added.to_owned(),
    }
}

fn print_log_tail(path: &Path, max_lines: usize) {
    let Ok(bytes) = fs::read(path) else {
        return;
    };
    const MAX_TAIL_BYTES: usize = 16 * 1024;
    let start = bytes.len().saturating_sub(MAX_TAIL_BYTES);
    let text = String::from_utf8_lossy(&bytes[start..]);
    let lines: Vec<&str> = text.lines().collect();
    let tail_start = lines.len().saturating_sub(max_lines);
    if tail_start < lines.len() {
        eprintln!("cranvr launch: tail of {}:", path.display());
        for line in &lines[tail_start..] {
            eprintln!("  {line}");
        }
    }
}

fn select_vr_runtime(prefix: &Path, requested: &str) -> Result<SelectedRuntime, String> {
    let steamvr_dir = prefix.join("drive_c/Program Files (x86)/Steam/steamapps/common/SteamVR");
    let has_direct = fs_ops::installed(prefix)
        && prefix.join("drive_c/cranvr/basalt/basalt_openxr.json").is_file()
        && prefix.join("drive_c/cranvr/basalt/basalt_openxr.dll").is_file();
    let has_steamvr = fs_ops::driver_installed(prefix) && steamvr_dir.is_dir();

    match requested {
        "" | "auto" => Ok(if has_direct {
            SelectedRuntime::OpenComposite
        } else if has_steamvr {
            SelectedRuntime::SteamVr
        } else {
            SelectedRuntime::None
        }),
        "opencomposite" => {
            if !has_direct {
                return Err(String::from(
                    "CRANVR_OPENVR=opencomposite requires C:\\cranvr\\opencomposite and C:\\cranvr\\basalt",
                ));
            }
            Ok(SelectedRuntime::OpenComposite)
        }
        "steamvr" => {
            if !has_steamvr {
                return Err(String::from(
                    "CRANVR_OPENVR=steamvr requires SteamVR and C:\\cranvr\\steamvr",
                ));
            }
            Ok(SelectedRuntime::SteamVr)
        }
        "off" => Ok(SelectedRuntime::None),
        other => Err(format!(
            "invalid CRANVR_OPENVR='{other}' (expected auto, opencomposite, steamvr, or off)"
        )),
    }
}

fn write_vrpath_guarded(
    prefix: &Path,
    expected: &str,
    lock_ro: bool,
) -> io::Result<Option<VrPathLockGuard>> {
    let user_dir = fs_ops::user_folder(prefix)
        .unwrap_or_else(|| prefix.join("drive_c/users/app"));
    let openvr_dir = user_dir.join("AppData/Local/openvr");
    let vrpath = openvr_dir.join("openvrpaths.vrpath");
    let _ = fs::set_permissions(&openvr_dir, fs::Permissions::from_mode(0o755));
    let _ = fs::set_permissions(&vrpath, fs::Permissions::from_mode(0o644));
    fs::create_dir_all(&openvr_dir)?;
    if fs::read_to_string(&vrpath).ok().as_deref() != Some(expected) {
        fs::write(&vrpath, expected)?;
    }
    if lock_ro {
        Ok(Some(VrPathLockGuard::lock_ro(openvr_dir, vrpath)?))
    } else {
        Ok(None)
    }
}

fn user_reg_has_alsa_audio(raw: &str) -> bool {
    let mut in_drivers = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_drivers = trimmed.starts_with("[Software\\\\Wine\\\\Drivers]");
            continue;
        }
        if in_drivers && trimmed.eq_ignore_ascii_case("\"Audio\"=\"alsa\"") {
            return true;
        }
    }
    false
}

fn configure_wine_alsa(prefix: &Path) {
    let user_reg = prefix.join("user.reg");
    if fs::read_to_string(&user_reg).is_ok_and(|raw| user_reg_has_alsa_audio(&raw)) {
        return;
    }
    let _ = Command::new("wine")
        .args([
            "reg",
            "add",
            r"HKCU\Software\Wine\Drivers",
            "/v",
            "Audio",
            "/t",
            "REG_SZ",
            "/d",
            "alsa",
            "/f",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn should_spawn_vr_audio(
    audio_disabled: bool,
    cranos_unified_audio: bool,
    custom_capture_dev: bool,
) -> bool {
    !audio_disabled && (!cranos_unified_audio || custom_capture_dev)
}

fn configure_openxr_direct(prefix: &Path) -> io::Result<Option<VrPathLockGuard>> {
    let rt_path = fs_ops::opencomposite_runtime_path(prefix).unwrap_or(CRANOS_RUNTIME);
    let expected = opencomposite_vrpath(rt_path);
    let guard = write_vrpath_guarded(prefix, &expected, true)?;
    let sys_reg = prefix.join("system.reg");
    let has_basalt = fs::read_to_string(&sys_reg)
        .is_ok_and(|raw| system_reg_has_active_runtime(&raw, OPENXR_BASALT_JSON));
    if !has_basalt {
        let _ = Command::new("wine")
            .args([
                "reg",
                "add",
                r"HKLM\SOFTWARE\Khronos\OpenXR\1",
                "/v",
                "ActiveRuntime",
                "/t",
                "REG_SZ",
                "/d",
                OPENXR_BASALT_JSON,
                "/f",
            ])
            .stdout(Stdio::null())
            .status();
    }
    Ok(guard)
}

fn configure_steamvr(prefix: &Path) -> io::Result<()> {
    let steam_dir = prefix.join("drive_c/Program Files (x86)/Steam");
    let steamvr_dir = steam_dir.join("steamapps/common/SteamVR");
    if fs_ops::driver_installed(prefix) && steamvr_dir.is_dir() {
        let sv = SteamVr {
            runtime: r"C:\Program Files (x86)\Steam\steamapps\common\SteamVR".into(),
            config: r"C:\Program Files (x86)\Steam\config".into(),
            log: r"C:\Program Files (x86)\Steam\logs".into(),
        };
        let _ = write_vrpath_guarded(prefix, &steamvr_vrpath(&sv), false)?;
        let sys_reg = prefix.join("system.reg");
        if fs::read_to_string(&sys_reg)
            .is_ok_and(|raw| system_reg_has_active_runtime(&raw, OPENXR_BASALT_JSON))
        {
            if steamvr_dir.join("steamxr_win64.json").is_file() {
                let _ = Command::new("wine")
                    .args([
                        "reg",
                        "add",
                        r"HKLM\SOFTWARE\Khronos\OpenXR\1",
                        "/v",
                        "ActiveRuntime",
                        "/t",
                        "REG_SZ",
                        "/d",
                        r"C:\Program Files (x86)\Steam\steamapps\common\SteamVR\steamxr_win64.json",
                        "/f",
                    ])
                    .stdout(Stdio::null())
                    .status();
            } else {
                let _ = Command::new("wine")
                    .args([
                        "reg",
                        "delete",
                        r"HKLM\SOFTWARE\Khronos\OpenXR\1",
                        "/v",
                        "ActiveRuntime",
                        "/f",
                    ])
                    .stdout(Stdio::null())
                    .status();
            }
        }
    }
    let _ = fs_ops::unblock_driver(&steam_dir.join("config/steamvr.vrsettings"));
    Ok(())
}

fn mount_host_steam_libraries(prefix: &Path, host_root: &Path) {
    if !host_root.is_dir() {
        return;
    }
    let steam_dir = prefix.join("drive_c/Program Files (x86)/Steam");
    let dosdevices = prefix.join("dosdevices");
    let mut dirs: Vec<PathBuf> = fs::read_dir(host_root)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("steamapps").is_dir())
        .collect();
    dirs.sort();

    for (idx, dir) in dirs.into_iter().take(8).enumerate() {
        let lower = (b'd' + idx as u8) as char;
        let upper = (b'D' + idx as u8) as char;
        let _ = fs::create_dir_all(&dosdevices);
        let link_path = dosdevices.join(format!("{lower}:"));
        let _ = fs::remove_file(&link_path);
        let _ = symlink(&dir, &link_path);
        let win_path = format!(r"{upper}:\");
        for rel in ["steamapps/libraryfolders.vdf", "config/libraryfolders.vdf"] {
            let vdf = steam_dir.join(rel);
            if let Some(parent) = vdf.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let existing = fs::read_to_string(&vdf).ok();
            if let Some(updated) =
                register_library_folder_vdf(existing.as_deref(), &win_path, "Host NTFS")
            {
                let _ = fs::write(&vdf, updated);
            }
        }
    }
}

fn load_direct_launch_env() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for key in DIRECT_LAUNCH_KEYS {
        if let Some(v) = env_nonempty(key) {
            out.insert(String::from(key), v);
        }
    }
    if out.contains_key("CRANVR_LAUNCH_APPID") {
        return out;
    }
    let src = env_nonempty("CRANOS_OPEN_FILE")
        .map(PathBuf::from)
        .filter(|p| p.file_name().is_some_and(|n| n == "cranvr_launch.env") && p.is_file())
        .or_else(|| {
            let esp = PathBuf::from("/host/esp/CRANVR.ENV");
            esp.is_file().then_some(esp)
        });
    if let Some(path) = src {
        if let Ok(text) = fs::read_to_string(path) {
            parse_direct_launch_env_text(&text, &mut out);
        }
    }
    out
}

fn resolve_direct_vr_exe(prefix: &Path, host_root: &Path, install_dir: &str, exe_rel: &str) -> Option<PathBuf> {
    let local = prefix
        .join("drive_c/Program Files (x86)/Steam/steamapps/common")
        .join(install_dir)
        .join(exe_rel);
    if local.is_file() {
        return Some(local);
    }
    if let Ok(entries) = fs::read_dir(host_root) {
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for dir in dirs {
            let cand = dir.join("steamapps/common").join(install_dir).join(exe_rel);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn wait_for_steam_logon(steam_dir: &Path, start_offset: usize, timeout: Duration) -> bool {
    let offline = fs::read_to_string(steam_dir.join("config/loginusers.vdf"))
        .is_ok_and(|raw| steam_wants_offline_mode(&raw));
    let conn_log = steam_dir.join("logs/connection_log.txt");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(bytes) = fs::read(&conn_log) {
            let off = if bytes.len() < start_offset { 0 } else { start_offset };
            let tail = String::from_utf8_lossy(&bytes[off..]);
            if steam_logon_ready(&tail, offline) {
                return true;
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    false
}

fn offline_eye_width(explicit_width: Option<&str>, render_scale: Option<&str>) -> String {
    if let Some(w) = explicit_width {
        return String::from(w);
    }
    if let Some(pct) = render_scale.and_then(|s| s.trim().parse::<u32>().ok()) {
        let clamped = pct.clamp(40, 125);
        let w = (((1680 * clamped + 50) / 100).clamp(64, 2048)) & !1;
        return w.to_string();
    }
    String::from("1024")
}

/// Runs the native Rust Steam / VR game launcher (invoked as `cranvr-nvenc-host launch`).
pub fn run_launch() -> i32 {
    let prefix = PathBuf::from(
        env_nonempty("WINEPREFIX").unwrap_or_else(|| String::from("/tmp/home/.wine")),
    );
    let steam_dir = prefix.join("drive_c/Program Files (x86)/Steam");
    let host_root = PathBuf::from(
        env_nonempty("CRANOS_HOST_MOUNTS_ROOT").unwrap_or_else(|| String::from("/host")),
    );

    if let Err(err) = env::set_current_dir(&steam_dir) {
        eprintln!("cranvr launch: cannot enter {}: {err}", steam_dir.display());
        return 78;
    }

    // 1. Validate VR backend & transport.
    let mut backend_args: Vec<String> = Vec::new();
    let cranos_nvenc_dev = env_nonempty("CRANOS_NVENC_DEVICE").map(PathBuf::from);
    if let Some(ref dev) = cranos_nvenc_dev {
        if is_char_device(dev) {
            backend_args.extend([
                String::from("--cranos-nvenc-device"),
                dev.to_string_lossy().into_owned(),
                String::from("--drm-node"),
                String::from("/dev/dri/renderD128"),
            ]);
        }
    }
    if backend_args.is_empty() && env_nonempty("CRANOS_DIRECT_GPU").as_deref() == Some("1") {
        if let Some(sock) = env_nonempty("CRANOS_NVENC_SOCKET").map(PathBuf::from) {
            if is_unix_socket(&sock) {
                backend_args.extend([
                    String::from("--nvenc-socket"),
                    sock.to_string_lossy().into_owned(),
                ]);
            }
        }
    }

    let mut transport_args: Vec<String> = Vec::new();
    let wants_vrbus = env_nonempty("CRANOS_VR_BUS").as_deref() == Some("1")
        || env_nonempty("CRANOS_VR_BUS_DEVICE").is_some();
    if wants_vrbus {
        let bus_dev = env_nonempty("CRANOS_VR_BUS_DEVICE").map(PathBuf::from);
        let valid = bus_dev.as_ref().is_some_and(|b| is_char_device(b))
            && cranos_nvenc_dev.as_ref().is_some_and(|n| is_char_device(n))
            && !same_device_inode(bus_dev.as_ref().unwrap(), cranos_nvenc_dev.as_ref().unwrap())
            && env_nonempty("CRANOS_VR_PORT").is_none();
        if !valid {
            eprintln!("cranvr launch: invalid CranOS VR bus or encoder device");
            return 78;
        }
        transport_args.extend([
            String::from("--cranos-vr-bus"),
            bus_dev.unwrap().to_string_lossy().into_owned(),
        ]);
    } else if !backend_args.is_empty() {
        if let Some(port) = env_nonempty("CRANOS_VR_PORT") {
            transport_args.extend([String::from("--port"), port]);
        }
    }

    let direct = load_direct_launch_env();
    let requested_openvr_env = direct
        .get("CRANVR_OPENVR")
        .filter(|v| !v.is_empty())
        .cloned();
    if transport_args.is_empty() && requested_openvr_env.is_some() {
        eprintln!("cranvr launch: CRANVR_OPENVR requires a valid VR encoder and transport");
        return 78;
    }

    let mut _vr_host_guard = ChildGuard(None);
    let mut _vr_audio_guard = ChildGuard(None);
    let mut _vrpath_lock: Option<VrPathLockGuard> = None;

    let mut extra_env: BTreeMap<String, String> = BTreeMap::new();
    let mut vr_host_log: Option<PathBuf> = None;

    if !transport_args.is_empty() {
        let requested_rt = requested_openvr_env.unwrap_or_else(|| String::from("auto"));
        let vr_runtime = match select_vr_runtime(&prefix, &requested_rt) {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("cranvr launch: {e}");
                return 78;
            }
        };

        let slot_sock_env = env_nonempty("CRANVR_SLOT_SOCKET");
        let ctrl_file_env = env_nonempty("CRANVR_CONTROL_FILE");
        let slot_sock = PathBuf::from(
            slot_sock_env
                .clone()
                .unwrap_or_else(|| String::from("/tmp/cranvr-slots.sock")),
        );
        let ctrl_file = PathBuf::from(
            ctrl_file_env
                .clone()
                .unwrap_or_else(|| String::from("/tmp/cranvr-control.txt")),
        );
        if slot_sock_env.is_none() {
            let _ = fs::remove_file(&slot_sock);
        }
        if ctrl_file_env.is_none() {
            let _ = fs::remove_file(&ctrl_file);
        }
        let ready_polls: u32 = match env_nonempty("CRANVR_READY_POLLS") {
            None => 50,
            Some(s) => match s.parse::<u32>() {
                Ok(n) if n > 0 => n,
                _ => {
                    eprintln!("cranvr launch: invalid CRANVR_READY_POLLS='{s}'");
                    return 78;
                }
            },
        };

        let mut host_args = Vec::new();
        host_args.extend(backend_args);
        host_args.extend([
            String::from("--slot-socket"),
            slot_sock.to_string_lossy().into_owned(),
            String::from("--control-file"),
            ctrl_file.to_string_lossy().into_owned(),
        ]);
        host_args.extend(transport_args);
        let fallback_eye_w = offline_eye_width(
            env_nonempty("CRANVR_EYE_WIDTH").as_deref(),
            direct.get("CRANVR_RENDER_SCALE").map(String::as_str),
        );
        host_args.extend([
            String::from("--fps"),
            env_nonempty("CRANVR_FPS").unwrap_or_else(|| String::from("90")),
            String::from("--eye-width"),
            fallback_eye_w,
            String::from("--mbps"),
            env_nonempty("CRANVR_MBPS").unwrap_or_else(|| String::from("80")),
        ]);
        if let Some(eh) = env_nonempty("CRANVR_EYE_HEIGHT") {
            host_args.extend([String::from("--eye-height"), eh]);
        }

        // When CranOS unified audio (`CRANOS_AUDIO=1`) is active, `launch.sh` already owns
        // `hw:Loopback,1,0` (`pcm_substreams=1`) via `/mnt/vr_audio --speakers` and routes mixed
        // PCM to local speakers and/or the Quest headset according to CranOS Audio Hub policy.
        // Spawning a second `vr_audio` on the same loopback substream fails with `-EBUSY`.
        let audio_disabled = matches!(
            env_nonempty("CRANVR_AUDIO").as_deref(),
            Some("0" | "off" | "false" | "disabled")
        ) || env_nonempty("CRANVR_DISABLE_AUDIO").as_deref() == Some("1");
        let cranos_unified_audio = env_nonempty("CRANOS_AUDIO").as_deref() == Some("1");
        let custom_capture_dev = env_nonempty("CRANVR_AUDIO_CAPTURE_DEV").is_some()
            || env_nonempty("CRANVR_AUDIO_ALSA_DEV").is_some();
        let audio_bin = PathBuf::from(
            env_nonempty("CRANVR_AUDIO_BIN").unwrap_or_else(|| String::from("/mnt/vr_audio")),
        );
        let audio_dev = PathBuf::from(
            env_nonempty("CRANVR_AUDIO_CAPTURE_DEV")
                .unwrap_or_else(|| String::from("/dev/snd/pcmC0D1c")),
        );
        let audio_sock = if should_spawn_vr_audio(
            audio_disabled,
            cranos_unified_audio,
            custom_capture_dev,
        ) && audio_bin.is_file()
            && is_char_device(&audio_dev)
        {
            let sock_env = env_nonempty("CRANVR_AUDIO_SOCKET");
            let sock = PathBuf::from(
                sock_env
                    .clone()
                    .unwrap_or_else(|| String::from("/tmp/cranvr-audio.sock")),
            );
            if sock_env.is_none() {
                let _ = fs::remove_file(&sock);
            }
            host_args.extend([
                String::from("--audio-socket"),
                sock.to_string_lossy().into_owned(),
            ]);
            Some(sock)
        } else {
            None
        };

        let log_path = if Path::new("/tmp/home").is_dir() {
            PathBuf::from("/tmp/home/cranvr-nvenc-host.log")
        } else {
            PathBuf::from("/tmp/cranvr-nvenc-host.log")
        };
        vr_host_log = Some(log_path.clone());
        let self_exe = env::current_exe().unwrap_or_else(|_| PathBuf::from("/usr/bin/cranvr-nvenc-host"));
        let log_file = fs::File::create(&log_path).ok();
        let mut cmd = Command::new(self_exe);
        cmd.args(&host_args);
        if let Some(f) = log_file {
            if let Ok(f2) = f.try_clone() {
                cmd.stdout(Stdio::from(f)).stderr(Stdio::from(f2));
            }
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("cranvr launch: failed to spawn cranvr-nvenc-host: {e}");
                return 78;
            }
        };

        let mut ready = false;
        for _ in 0..ready_polls {
            if is_unix_socket(&slot_sock)
                && fs::metadata(&ctrl_file).is_ok_and(|m| m.len() > 0)
                && child.try_wait().ok().flatten().is_none()
            {
                ready = true;
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                eprintln!(
                    "cranvr launch: cranvr-nvenc-host exited ({status}) before initializing {}",
                    slot_sock.display()
                );
                print_log_tail(&log_path, 40);
                return 78;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            eprintln!(
                "cranvr launch: timed out waiting for cranvr-nvenc-host socket {}",
                slot_sock.display()
            );
            print_log_tail(&log_path, 40);
            return 78;
        }
        _vr_host_guard.0 = Some(child);

        if let Some(ref sock) = audio_sock {
            let alsa_dev =
                env_nonempty("CRANVR_AUDIO_ALSA_DEV").unwrap_or_else(|| String::from("hw:Loopback,1,0"));
            if let Ok(ac) = Command::new(&audio_bin)
                .arg(sock)
                .arg(alsa_dev)
                .spawn()
            {
                _vr_audio_guard.0 = Some(ac);
            }
        }

        extra_env.insert(String::from("CRANVR_VK_LAYER"), String::from("1"));
        extra_env.insert(
            String::from("CRANVR_SLOT_SOCKET"),
            slot_sock.to_string_lossy().into_owned(),
        );
        extra_env.insert(
            String::from("BASALT_CONTROL"),
            format!("Z:{}", ctrl_file.to_string_lossy().replace('/', r"\")),
        );

        let existing_dxvk = env_nonempty("DXVK_CONFIG");
        let vr_dxvk = match vr_runtime {
            SelectedRuntime::OpenComposite => {
                match configure_openxr_direct(&prefix) {
                    Ok(g) => _vrpath_lock = g,
                    Err(e) => eprintln!("cranvr launch: openxr config warning: {e}"),
                }
                extra_env.insert(String::from("CRANVR_DXVK_SLOTS"), String::from("1"));
                extra_env.insert(String::from("XR_RUNTIME_JSON"), String::from(OPENXR_BASALT_JSON));
                let overrides = match env_nonempty("WINEDLLOVERRIDES") {
                    Some(prev) => format!("{prev};gameoverlayrenderer64=d;gameoverlayrenderer=d"),
                    None => String::from("gameoverlayrenderer64=d;gameoverlayrenderer=d"),
                };
                extra_env.insert(String::from("WINEDLLOVERRIDES"), overrides);
                match existing_dxvk {
                    Some(prev) => format!("{prev};dxvk.enableDebugUtils=True"),
                    None => String::from("dxvk.enableDebugUtils=True"),
                }
            }
            SelectedRuntime::SteamVr | SelectedRuntime::None => {
                if vr_runtime == SelectedRuntime::SteamVr {
                    let _ = configure_steamvr(&prefix);
                } else {
                    let _ = fs_ops::unblock_driver(&steam_dir.join("config/steamvr.vrsettings"));
                }
                match existing_dxvk {
                    Some(prev) => format!("{prev};[vrserver.exe];dxvk.enableDebugUtils=True"),
                    None => String::from("[vrserver.exe];dxvk.enableDebugUtils=True"),
                }
            }
        };
        if vr_dxvk.len() < 260 {
            extra_env.insert(String::from("DXVK_CONFIG"), vr_dxvk);
        } else if env_nonempty("DXVK_DEBUG").is_none() {
            extra_env.insert(String::from("DXVK_DEBUG"), String::from("markers"));
        }
    }

    mount_host_steam_libraries(&prefix, &host_root);
    configure_wine_alsa(&prefix);
    extra_env
        .entry(String::from("SDL_AUDIODRIVER"))
        .or_insert_with(|| String::from("alsa"));
    if env_nonempty("WINEFSYNC").is_none() {
        extra_env.insert(String::from("WINEFSYNC"), String::from("1"));
    }
    if env_nonempty("WINEESYNC").is_none() {
        extra_env.insert(String::from("WINEESYNC"), String::from("1"));
    }
    if env_nonempty("DXVK_STATE_CACHE_PATH").is_none() {
        let cache_dir = prefix.join("dxvk-cache");
        let _ = fs::create_dir_all(&cache_dir);
        extra_env.insert(
            String::from("DXVK_STATE_CACHE_PATH"),
            cache_dir.to_string_lossy().into_owned(),
        );
    }

    let mut steam_opts = vec![
        String::from("-cef-disable-gpu"),
        String::from("-language"),
        String::from("english"),
    ];
    if Path::new("/mnt/steam-no-cef-sandbox").is_file() {
        steam_opts.push(String::from("-no-cef-sandbox"));
    }
    let desktop_size = env_nonempty("CRANOS_X11_GEOMETRY").unwrap_or_else(|| {
        if env_nonempty("CRANOS_WAYLAND").as_deref() == Some("1") {
            String::from("1024x640")
        } else {
            String::from("1120x700")
        }
    });

    // 2. Direct VR game launch if staged by CranVR Play tab.
    let direct_target = match (
        direct.get("CRANVR_LAUNCH_APPID"),
        direct.get("CRANVR_LAUNCH_INSTALLDIR"),
        direct.get("CRANVR_LAUNCH_EXE"),
    ) {
        (Some(appid), Some(install_dir), Some(exe_rel)) => {
            match resolve_direct_vr_exe(&prefix, &host_root, install_dir, exe_rel) {
                Some(exe) => Some((appid, exe_rel, exe)),
                None => {
                    eprintln!(
                        "cranvr launch: executable not found for app {appid} ({install_dir}/{exe_rel})"
                    );
                    if let Some(ref log_path) = vr_host_log {
                        print_log_tail(log_path, 40);
                    }
                    return 78;
                }
            }
        }
        _ => None,
    };
    if let Some((appid, exe_rel, game_unix)) = direct_target {
        if direct.get("CRANVR_EYE_PER_PASS").map(String::as_str) == Some("1") {
            extra_env.insert(String::from("BASALT_MAX_ARRAY_SIZE"), String::from("1"));
        }
        if let Some(name) = direct.get("CRANVR_LAUNCH_NAME").filter(|v| !v.is_empty()) {
            extra_env.insert(String::from("CRANVR_LAUNCH_NAME"), name.clone());
        }
        if let Some(scale) = direct.get("CRANVR_RENDER_SCALE").filter(|v| !v.is_empty()) {
            extra_env.insert(String::from("CRANVR_RENDER_SCALE"), scale.clone());
        }
        if let Some(added) = direct.get("CRANVR_DLL_OVERRIDES").filter(|v| !v.trim().is_empty()) {
            let base = extra_env
                .get("WINEDLLOVERRIDES")
                .cloned()
                .or_else(|| env_nonempty("WINEDLLOVERRIDES"));
            let merged = merge_dll_overrides(base.as_deref(), added);
            if !merged.is_empty() {
                extra_env.insert(String::from("WINEDLLOVERRIDES"), merged);
            }
        }
        let _ = fs::remove_file(steam_dir.join(".crash"));
        let conn_off = fs::metadata(steam_dir.join("logs/connection_log.txt"))
            .map_or(0, |m| m.len() as usize);

        let mut bg_cmd = Command::new("wine");
        bg_cmd
            .arg(r"C:\Program Files (x86)\Steam\steam.exe")
            .args(["-silent", "-no-browser", "-nofriendsui", "-nobigpicture"])
            .args(&steam_opts)
            .envs(&extra_env);
        if let Ok(f) = fs::File::create("/tmp/steam-bg.log") {
            if let Ok(f2) = f.try_clone() {
                bg_cmd.stdout(Stdio::from(f)).stderr(Stdio::from(f2));
            }
        }
        let _steam_bg = bg_cmd.spawn().ok();
        if wait_for_steam_logon(&steam_dir, conn_off, Duration::from_secs(40)) {
            thread::sleep(Duration::from_secs(1));
        }

        let mut game_args: Vec<String> = Vec::new();
        let data_dir = format!(
            "{}_Data",
            game_unix
                .to_string_lossy()
                .strip_suffix(".exe")
                .unwrap_or(&game_unix.to_string_lossy())
        );
        if Path::new(&data_dir).is_dir() {
            game_args.extend([
                String::from("-screen-fullscreen"),
                String::from("0"),
                String::from("-screen-width"),
                String::from("640"),
                String::from("-screen-height"),
                String::from("360"),
            ]);
        }
        if let Some(extra_args) = direct.get("CRANVR_LAUNCH_ARGS") {
            game_args.extend(extra_args.split_whitespace().map(str::to_owned));
        }

        let mut game_cmd = Command::new("wine");
        if let Some(parent) = game_unix.parent() {
            game_cmd.current_dir(parent);
        }
        game_cmd
            .arg(&game_unix)
            .args(&game_args)
            .envs(&extra_env)
            .env("WINEDEBUG", "-all")
            .env("CRANVR_GAME", exe_rel)
            .env("SteamAppId", appid)
            .env("SteamGameId", appid);
        let rc = match game_cmd.status() {
            Ok(s) => s.code().unwrap_or(1),
            Err(e) => {
                eprintln!("cranvr launch: failed to run {}: {e}", game_unix.display());
                1
            }
        };
        if rc != 0 {
            eprintln!(
                "cranvr launch: game {} exited with code {rc}",
                game_unix.display()
            );
            if let Some(ref log_path) = vr_host_log {
                print_log_tail(log_path, 40);
            }
        }

        let _ = Command::new("wine")
            .args([r"C:\Program Files (x86)\Steam\steam.exe", "-shutdown"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("wineserver").arg("-w").status();
        return rc;
    }

    // 3. Interactive Steam desktop fallback.
    let status = Command::new("wine")
        .arg("explorer.exe")
        .arg(format!("/desktop=Games,{desktop_size}"))
        .arg(r"C:\Program Files (x86)\Steam\steam.exe")
        .args(&steam_opts)
        .envs(&extra_env)
        .status();
    let _ = Command::new("wineserver").arg("-w").status();
    let rc = match status {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("cranvr launch: failed to start Steam desktop: {e}");
            1
        }
    };
    if rc != 0 {
        eprintln!("cranvr launch: Steam desktop exited with code {rc}");
        if let Some(ref log_path) = vr_host_log {
            print_log_tail(log_path, 40);
        }
    }
    rc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_vr_runtime_respects_auto_and_explicit_overrides() {
        let dir = env::temp_dir().join(format!("cranvr-launcher-rt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("drive_c/cranvr/opencomposite/bin")).unwrap();
        fs::write(dir.join("drive_c/cranvr/opencomposite/bin/vrclient_x64.dll"), b"x").unwrap();
        fs::create_dir_all(dir.join("drive_c/cranvr/basalt")).unwrap();
        fs::write(dir.join("drive_c/cranvr/basalt/basalt_openxr.json"), b"{}").unwrap();
        fs::write(dir.join("drive_c/cranvr/basalt/basalt_openxr.dll"), b"x").unwrap();
        fs::create_dir_all(dir.join("drive_c/cranvr/steamvr")).unwrap();
        fs::write(dir.join("drive_c/cranvr/steamvr/driver.vrdrivermanifest"), b"{}").unwrap();
        fs::create_dir_all(dir.join("drive_c/Program Files (x86)/Steam/steamapps/common/SteamVR")).unwrap();

        assert_eq!(select_vr_runtime(&dir, "auto").unwrap(), SelectedRuntime::OpenComposite);
        assert_eq!(select_vr_runtime(&dir, "opencomposite").unwrap(), SelectedRuntime::OpenComposite);
        assert_eq!(select_vr_runtime(&dir, "steamvr").unwrap(), SelectedRuntime::SteamVr);
        assert_eq!(select_vr_runtime(&dir, "off").unwrap(), SelectedRuntime::None);
        assert!(select_vr_runtime(&dir, "bogus").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_direct_launch_env_accepts_all_nine_keys_and_merges_dll_overrides() {
        let mut out = BTreeMap::new();
        let raw = "\
CRANVR_LAUNCH_APPID=620980\r\n\
CRANVR_LAUNCH_NAME=Beat Saber\n\
CRANVR_LAUNCH_INSTALLDIR=Beat Saber\n\
CRANVR_LAUNCH_EXE=Beat Saber.exe\n\
CRANVR_EYE_PER_PASS=1\n\
CRANVR_LAUNCH_ARGS=-vrmode openvr fpfc\n\
CRANVR_DLL_OVERRIDES=winhttp=n,b\n\
CRANVR_RENDER_SCALE=85\n\
CRANVR_OPENVR=steamvr\n\
UNRELATED=ignored\n";
        parse_direct_launch_env_text(raw, &mut out);
        assert_eq!(out.len(), 9);
        assert_eq!(out.get("CRANVR_LAUNCH_APPID").map(String::as_str), Some("620980"));
        assert_eq!(out.get("CRANVR_LAUNCH_NAME").map(String::as_str), Some("Beat Saber"));
        assert_eq!(out.get("CRANVR_LAUNCH_INSTALLDIR").map(String::as_str), Some("Beat Saber"));
        assert_eq!(out.get("CRANVR_LAUNCH_EXE").map(String::as_str), Some("Beat Saber.exe"));
        assert_eq!(out.get("CRANVR_EYE_PER_PASS").map(String::as_str), Some("1"));
        assert_eq!(out.get("CRANVR_LAUNCH_ARGS").map(String::as_str), Some("-vrmode openvr fpfc"));
        assert_eq!(out.get("CRANVR_DLL_OVERRIDES").map(String::as_str), Some("winhttp=n,b"));
        assert_eq!(out.get("CRANVR_RENDER_SCALE").map(String::as_str), Some("85"));
        assert_eq!(out.get("CRANVR_OPENVR").map(String::as_str), Some("steamvr"));
        assert_eq!(
            merge_dll_overrides(Some("gameoverlayrenderer64=d"), "winhttp=n,b"),
            "gameoverlayrenderer64=d;winhttp=n,b"
        );
        assert_eq!(merge_dll_overrides(None, "winhttp=n,b"), "winhttp=n,b");
    }

    #[test]
    fn audio_spawn_avoids_loopback_contention_under_cranos_unified_audio() {
        assert!(should_spawn_vr_audio(false, false, false));
        assert!(!should_spawn_vr_audio(false, true, false));
        assert!(should_spawn_vr_audio(false, true, true));
        assert!(!should_spawn_vr_audio(true, false, true));
        assert!(user_reg_has_alsa_audio(
            "[Software\\\\Wine\\\\Drivers] 1234\n\"Audio\"=\"alsa\"\n"
        ));
        assert!(!user_reg_has_alsa_audio(
            "[Software\\\\Wine\\\\Drivers] 1234\n\"Audio\"=\"pulse\"\n"
        ));
    }

    #[test]
    fn offline_eye_width_honors_explicit_width_or_render_scale() {
        assert_eq!(offline_eye_width(Some("1428"), Some("85")), "1428");
        assert_eq!(offline_eye_width(None, Some("125")), "2048");
        assert_eq!(offline_eye_width(None, Some("85")), "1428");
        assert_eq!(offline_eye_width(None, Some("50")), "840");
        assert_eq!(offline_eye_width(None, None), "1024");
    }
}
