use super::*;

fn temp_prefix(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cranvr-wine-crash-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn detects_disabled_crash_dialogs_across_both_registry_views() {
    let dir = temp_prefix("complete");
    fs::write(
        dir.join("system.reg"),
        "[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\AeDebug] 1796117330\n\
         #time=1dd81765fcd0d44\n\
         \"Auto\"=\"1\"\n\
         \"Debugger\"=\"\"\n\n\
         [Software\\\\Wow6432Node\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\AeDebug] 1796117335\n\
         #time=1dd817663117350\n\
         \"Auto\"=\"1\"\n\
         \"Debugger\"=\"\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("user.reg"),
        "[Software\\\\Wine\\\\WineDbg] 1796117340\n\
         \"ShowCrashDialog\"=dword:00000000\n",
    )
    .unwrap();

    assert!(is_disabled(&dir));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_prefix_when_wow64_debugger_or_crash_dialog_stays_enabled() {
    let dir = temp_prefix("incomplete");
    let old_system = "[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\AeDebug] 1\n\
                      \"Debugger\"=\"\"\n\n\
                      [Software\\\\Wow6432Node\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\AeDebug] 1\n\
                      \"Debugger\"=\"winedbg --auto %ld %ld\"\n";
    let ok_user = "[Software\\\\Wine\\\\WineDbg] 1\n\"ShowCrashDialog\"=dword:00000000\n";
    fs::write(dir.join("system.reg"), old_system).unwrap();
    fs::write(dir.join("user.reg"), ok_user).unwrap();
    assert!(!is_disabled(&dir), "Wow6432Node still points to winedbg");

    let ok_system = "[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\AeDebug] 1\n\
                     \"Debugger\"=\"\"\n\n\
                     [Software\\\\Wow6432Node\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\AeDebug] 1\n\
                     \"Debugger\"=\"\"\n";
    fs::write(dir.join("system.reg"), ok_system).unwrap();
    fs::write(dir.join("user.reg"), "[Software\\\\Wine] 1\n").unwrap();
    assert!(!is_disabled(&dir), "ShowCrashDialog is missing");

    fs::write(dir.join("user.reg"), "[Software\\\\Wine\\\\WineDbg] 1\n\"ShowCrashDialog\"=dword:00000001\n").unwrap();
    assert!(!is_disabled(&dir), "ShowCrashDialog is still 1");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_missing_registry_files() {
    let dir = temp_prefix("empty");
    assert!(!is_disabled(&dir));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ensure_disabled_updates_prefix_once_and_skips_when_already_configured() {
    use std::os::unix::fs::PermissionsExt;

    let prefix = temp_prefix("apply");
    let engine = temp_prefix("engine");
    fs::create_dir_all(engine.join("bin")).unwrap();
    let log = prefix.join("calls.log");
    let fake_wine = engine.join("bin/wine");
    fs::write(
        &fake_wine,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_wine, fs::Permissions::from_mode(0o755)).unwrap();

    // First call runs reg.exe for both AeDebug views and WineDbg ShowCrashDialog.
    assert_eq!(ensure_disabled(&prefix, &engine), Ok(true));
    let calls = fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].contains("AeDebug") && lines[0].contains("/reg:64"));
    assert!(lines[1].contains("AeDebug") && lines[1].contains("/reg:32"));
    assert!(lines[2].contains("WineDbg") && lines[2].contains("ShowCrashDialog"));

    // Second call skips reg.exe because the prefix was already updated in this process.
    assert_eq!(ensure_disabled(&prefix, &engine), Ok(false));
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 3);

    let _ = fs::remove_dir_all(&prefix);
    let _ = fs::remove_dir_all(&engine);
}
