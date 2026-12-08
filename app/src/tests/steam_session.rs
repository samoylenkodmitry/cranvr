use super::*;
use std::io::Write;

fn temp_steam_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cranvr-steam-session-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("logs")).unwrap();
    dir
}

fn wait_cfg(connection: u64, webhelper: u64, login: Option<steam_cloud::Login>, timeout: Duration, webhelper_timeout: Option<Duration>) -> SteamWait {
    SteamWait {
        offsets: SteamLogOffsets { connection, webhelper },
        login,
        timeout,
        webhelper_timeout,
    }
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
    assert_eq!(wait_for_steam_user(&dir, wait_cfg(offset, 0, login, Duration::from_millis(10), None), || true, || false), SteamSession::TimedOut);

    {
        let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
        writeln!(f, "[2026-01-01 00:01:05] [Logging On, 4, 7] [U:1:4242] RecvMsgClientLogOnResponse() : [U:1:4242] 'OK'").unwrap();
    }
    assert_eq!(wait_for_steam_user(&dir, wait_cfg(offset, 0, login, Duration::from_secs(1), None), || true, || false), SteamSession::Ready);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wait_for_steam_user_handles_offline_account_failure_rotation_and_exit() {
    let dir = temp_steam_dir("modes");
    let log = dir.join(STEAM_CONNECTION_LOG);
    let offline = Some(steam_cloud::Login { account: 777, offline: true });
    fs::write(&log, "[2026-01-01 00:00:01] CCMInterface::SetSteamID( [U:1:0] )\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, wait_cfg(0, 0, offline, Duration::from_millis(10), None), || true, || false), SteamSession::TimedOut);
    fs::write(&log, "[2026-01-01 00:00:02] CCMInterface::SetSteamID( [U:1:777] )\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, wait_cfg(0, 0, offline, Duration::from_secs(1), None), || true, || false), SteamSession::Ready);

    // Logon failure returns early instead of burning the full timeout.
    let online = Some(steam_cloud::Login { account: 777, offline: false });
    fs::write(&log, "[2026-01-01 00:00:03] RecvMsgClientLogOnResponse() : [I:0:0] 'Service Unavailable'\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, wait_cfg(0, 0, online, Duration::from_secs(5), None), || true, || false), SteamSession::Failed);

    // Log rotation (shorter than previous offset) still detects fresh OK line.
    fs::write(&log, "RecvMsgClientLogOnResponse() : [U:1:777] 'OK'\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, wait_cfg(10_000, 0, online, Duration::from_secs(1), None), || true, || false), SteamSession::Ready);

    // Unknown login (no loginusers.vdf) accepts any non-zero account OK and stops when Steam exits or cancels.
    fs::write(&log, "RecvMsgClientLogOnResponse() : [U:1:0] 'OK'\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, wait_cfg(0, 0, None, Duration::from_secs(5), None), || false, || false), SteamSession::Ended);
    assert_eq!(wait_for_steam_user(&dir, wait_cfg(0, 0, None, Duration::from_secs(5), None), || true, || true), SteamSession::Ended);
    fs::write(&log, "RecvMsgClientLogOnResponse() : [U:1:99] 'OK'\n").unwrap();
    assert_eq!(wait_for_steam_user(&dir, wait_cfg(0, 0, None, Duration::from_secs(1), None), || true, || false), SteamSession::Ready);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wait_for_steam_user_detects_webhelper_stall_after_offset_only_without_message_loop() {
    let dir = temp_steam_dir("webhelper");
    let helper = dir.join(STEAM_WEBHELPER_LOG);
    // An older hung launch before this attempt's offset must not trigger a stall.
    fs::write(&helper, "[2026-12-08 10:00:00] Startup - webhelper launched pid: 100\n").unwrap();
    let offset = fs::metadata(&helper).unwrap().len();
    assert_eq!(
        wait_for_steam_user(&dir, wait_cfg(0, offset, None, Duration::from_millis(60), Some(Duration::from_millis(20))), || true, || false),
        SteamSession::TimedOut
    );

    // A fresh web helper that stops before entering its message loop reports WebHelperStalled early.
    {
        let mut f = fs::OpenOptions::new().append(true).open(&helper).unwrap();
        writeln!(f, "[2026-12-08 10:48:47] Startup - webhelper launched pid: 324").unwrap();
        writeln!(f, "[2026-12-08 10:48:47] NVIDIA AA/sharpening profile checked in 0.2ms (changed: no)").unwrap();
    }
    assert_eq!(
        wait_for_steam_user(&dir, wait_cfg(0, offset, None, Duration::from_secs(5), Some(Duration::from_millis(20))), || true, || false),
        SteamSession::WebHelperStalled
    );

    // Once the message loop starts, wait continues until full logon timeout instead of falsely stalling.
    {
        let mut f = fs::OpenOptions::new().append(true).open(&helper).unwrap();
        writeln!(f, "[2026-12-08 10:49:22] Starting message loop").unwrap();
    }
    assert_eq!(
        wait_for_steam_user(&dir, wait_cfg(0, offset, None, Duration::from_millis(60), Some(Duration::from_millis(20))), || true, || false),
        SteamSession::TimedOut
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn start_steam_session_restarts_once_on_stall_or_timeout_and_respects_cancel() {
    // WebHelperStalled -> fast stop + single retry (without webhelper early cutoff) -> Ready.
    let mut starts = 0u64;
    let mut stopped_reasons = Vec::new();
    let mut seen_waits = Vec::new();
    let mut logs = Vec::new();
    let state = start_steam_session(
        || {
            starts += 1;
            Ok(starts * 100)
        },
        |token, detect_stall| {
            seen_waits.push((token, detect_stall));
            if token == 100 { SteamSession::WebHelperStalled } else { SteamSession::Ready }
        },
        |reason| stopped_reasons.push(reason),
        || false,
        |line| logs.push(line),
    )
    .unwrap();
    assert_eq!(state, SteamSession::Ready);
    assert_eq!(starts, 2);
    assert_eq!(stopped_reasons, vec![SteamSession::WebHelperStalled]);
    assert_eq!(seen_waits, vec![(100, true), (200, false)]);
    assert_eq!(logs.len(), 1);
    assert!(logs[0].contains("web helper"));

    // Double TimedOut stops after one restart and logs both events.
    let (mut starts, mut stops, mut logs) = (0u32, 0u32, Vec::new());
    let state = start_steam_session(
        || {
            starts += 1;
            Ok(())
        },
        |(), _| SteamSession::TimedOut,
        |_| stops += 1,
        || false,
        |line| logs.push(line),
    )
    .unwrap();
    assert_eq!(state, SteamSession::TimedOut);
    assert_eq!((starts, stops), (2, 1));
    assert_eq!(logs.len(), 2);

    // Ready, Failed and Ended do not restart Steam.
    for immediate in [SteamSession::Ready, SteamSession::Failed, SteamSession::Ended] {
        let (mut starts, mut stops) = (0u32, 0u32);
        let state = start_steam_session(
            || {
                starts += 1;
                Ok(())
            },
            |(), _| immediate,
            |_| stops += 1,
            || false,
            |_| panic!("unexpected log for {immediate:?}"),
        )
        .unwrap();
        assert_eq!(state, immediate);
        assert_eq!((starts, stops), (1, 0));
    }

    // Cancellation during stop_once aborts before spawning the retry Steam instance.
    let cancelled = AtomicBool::new(false);
    let mut starts = 0u32;
    let state = start_steam_session(
        || {
            starts += 1;
            Ok(())
        },
        |(), _| SteamSession::WebHelperStalled,
        |_| cancelled.store(true, Ordering::Release),
        || cancelled.load(Ordering::Acquire),
        |_| {},
    )
    .unwrap();
    assert_eq!(state, SteamSession::Ended);
    assert_eq!(starts, 1);

    // Error during the retry start propagates cleanly.
    let mut starts = 0u32;
    let err = start_steam_session(
        || {
            starts += 1;
            if starts == 1 { Ok(()) } else { Err("spawn failed".into()) }
        },
        |(), _| SteamSession::TimedOut,
        |_| {},
        || false,
        |_| {},
    )
    .unwrap_err();
    assert_eq!(err, "spawn failed");
}
