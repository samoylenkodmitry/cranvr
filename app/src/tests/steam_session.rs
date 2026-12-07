use super::*;
use std::io::Write;

fn temp_steam_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cranvr-steam-session-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("logs")).unwrap();
    dir
}

#[test]
fn wait_for_steam_user_detects_online_logon_after_offset_and_ignores_zero_id() {
    let dir = temp_steam_dir("online");
    let log = dir.join(STEAM_CONNECTION_LOG);
    // Older line before this Steam launch must be ignored via `log_from`.
    fs::write(&log, "[2026-01-01 00:00:01] RecvMsgClientLogOnResponse() : [U:1:4242] 'OK'\n").unwrap();
    let offset = fs::metadata(&log).unwrap().len();

    let login = Some(steam_cloud::Login { account: 4242, offline: false });
    {
        let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(f, "[2026-01-01 00:01:00] [Logged Off, 0, 0] [U:1:0] CCMInterface::SetSteamID( [U:1:0] )").unwrap();
    }
    assert_eq!(wait_for_steam_user(&dir, offset, login, Duration::from_millis(10), || true), SteamSession::TimedOut);

    {
        let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(f, "[2026-01-01 00:01:05] [Logging On, 4, 7] [U:1:4242] RecvMsgClientLogOnResponse() : [U:1:4242] 'OK'").unwrap();
    }
    assert_eq!(wait_for_steam_user(&dir, offset, login, Duration::from_secs(1), || true), SteamSession::Ready);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wait_for_steam_user_handles_offline_account_failure_rotation_and_exit() {
    let dir = temp_steam_dir("modes");
    let log = dir.join(STEAM_CONNECTION_LOG);
    let offline = Some(steam_cloud::Login { account: 777, offline: true });
    fs::write(&log, "[2026-01-01 00:00:01] CCMInterface::SetSteamID( [U:1:0] )\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, 0, offline, Duration::from_millis(10), || true), SteamSession::TimedOut);
    fs::write(&log, "[2026-01-01 00:00:02] CCMInterface::SetSteamID( [U:1:777] )\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, 0, offline, Duration::from_secs(1), || true), SteamSession::Ready);

    // Logon failure returns early instead of burning the full timeout.
    let online = Some(steam_cloud::Login { account: 777, offline: false });
    fs::write(&log, "[2026-01-01 00:00:03] RecvMsgClientLogOnResponse() : [I:0:0] 'Service Unavailable'\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, 0, online, Duration::from_secs(5), || true), SteamSession::Failed);

    // Log rotation (shorter than previous offset) still detects fresh OK line.
    fs::write(&log, "RecvMsgClientLogOnResponse() : [U:1:777] 'OK'\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, 10_000, online, Duration::from_secs(1), || true), SteamSession::Ready);

    // Unknown login (no loginusers.vdf) accepts any non-zero account OK and stops when Steam exits.
    fs::write(&log, "RecvMsgClientLogOnResponse() : [U:1:0] 'OK'\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, 0, None, Duration::from_secs(5), || false), SteamSession::Ended);
    fs::write(&log, "RecvMsgClientLogOnResponse() : [U:1:99] 'OK'\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, 0, None, Duration::from_secs(1), || true), SteamSession::Ready);
    let _ = fs::remove_dir_all(&dir);
}
