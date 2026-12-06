use super::*;

fn temp_dir(name: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("cranvr-update-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn version_parses_with_or_without_v_and_orders_numerically() {
    let v019 = Version::parse("0.1.9").unwrap();
    let v0116 = Version::parse("v0.1.16").unwrap();
    let v020 = Version::parse(" 0.2.0\n").unwrap();
    let v100 = Version::parse("v1.0.0").unwrap();
    assert!(v019 < v0116);
    assert!(v0116 < v020);
    assert!(v020 < v100);
    assert_eq!(v0116.to_string(), "0.1.16");

    assert_eq!(Version::parse("0.1"), None);
    assert_eq!(Version::parse("0.1.2.3"), None);
    assert_eq!(Version::parse("v0.1.16-beta.1"), None);
    assert_eq!(Version::parse(""), None);
}

#[test]
fn plist_reads_bundle_short_version_string() {
    let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>dev.cranvr.cranvr</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.16</string>
    <key>CFBundleVersion</key><string>0.1.16</string>
</dict>
</plist>"#;
    assert_eq!(version_from_plist(plist), Some(Version { major: 0, minor: 1, patch: 16 }));
    let dev_plist = plist.replace("0.1.16", "0.2.3-dev");
    assert_eq!(version_from_plist(&dev_plist), Some(Version { major: 0, minor: 2, patch: 3 }));
    assert_eq!(version_from_plist("<dict></dict>"), None);
}

#[test]
fn bundle_root_recognizes_macos_app_bundle_only() {
    assert_eq!(
        bundle_root(Path::new("/Applications/cranvr.app/Contents/MacOS/cranvr")),
        Some(PathBuf::from("/Applications/cranvr.app"))
    );
    assert_eq!(bundle_root(Path::new("/Users/example/cranvr/target/debug/cranvr")), None);
    assert_eq!(bundle_root(Path::new("/Applications/cranvr/Contents/MacOS/cranvr")), None);
}

#[test]
fn parse_release_accepts_valid_github_release_and_rejects_untrusted_or_prerelease() {
    let json = r#"{
        "tag_name": "v0.1.17",
        "draft": false,
        "prerelease": false,
        "html_url": "https://github.com/samoylenkodmitry/cranvr/releases/tag/v0.1.17",
        "assets": [
            {
                "name": "cranvr-client-0.1.17.apk",
                "browser_download_url": "https://github.com/samoylenkodmitry/cranvr/releases/download/v0.1.17/cranvr-client-0.1.17.apk"
            },
            {
                "name": "cranvr-0.1.17.dmg",
                "browser_download_url": "https://github.com/samoylenkodmitry/cranvr/releases/download/v0.1.17/cranvr-0.1.17.dmg"
            }
        ]
    }"#;
    let release = parse_release(json).unwrap();
    assert_eq!(release.version, Version { major: 0, minor: 1, patch: 17 });
    assert_eq!(release.page_url, "https://github.com/samoylenkodmitry/cranvr/releases/tag/v0.1.17");
    assert_eq!(
        release.dmg_url.as_deref(),
        Some("https://github.com/samoylenkodmitry/cranvr/releases/download/v0.1.17/cranvr-0.1.17.dmg")
    );

    // Draft and prerelease stay hidden
    assert!(parse_release(&json.replace("\"draft\": false", "\"draft\": true")).is_none());
    assert!(parse_release(&json.replace("\"prerelease\": false", "\"prerelease\": true")).is_none());

    // Untrusted release URL is rejected; untrusted asset URL is ignored
    assert!(parse_release(&json.replace("https://github.com/samoylenkodmitry/cranvr/releases/tag/v0.1.17", "https://evil.example/tag")).is_none());
    let untrusted_asset = parse_release(&json.replace(
        "https://github.com/samoylenkodmitry/cranvr/releases/download/v0.1.17/cranvr-0.1.17.dmg",
        "https://evil.example/cranvr.dmg",
    ))
    .unwrap();
    assert_eq!(untrusted_asset.dmg_url, None);
}

#[test]
fn detect_install_uses_homebrew_only_for_applications_bundle_with_caskroom_and_brew() {
    let dir = temp_dir("install");
    let caskroom = dir.join("Caskroom/cranvr");
    let brew = dir.join("bin/brew");
    fs::create_dir_all(&caskroom).unwrap();
    fs::create_dir_all(brew.parent().unwrap()).unwrap();
    fs::write(&brew, "#!/bin/sh\n").unwrap();

    let app_exe = Path::new("/Applications/cranvr.app/Contents/MacOS/cranvr");
    assert_eq!(
        detect_install(app_exe, std::slice::from_ref(&caskroom), std::slice::from_ref(&brew)),
        InstallKind::Homebrew { brew: brew.clone() }
    );
    // Running outside /Applications uses the disk image flow
    assert_eq!(
        detect_install(
            Path::new("/Users/example/Desktop/cranvr.app/Contents/MacOS/cranvr"),
            std::slice::from_ref(&caskroom),
            std::slice::from_ref(&brew)
        ),
        InstallKind::DiskImage
    );
    // Missing caskroom falls back to disk image
    assert_eq!(
        detect_install(app_exe, &[dir.join("missing")], std::slice::from_ref(&brew)),
        InstallKind::DiskImage
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn banner_shows_for_available_and_active_install_states_unless_dismissed() {
    let release = Release {
        version: Version { major: 0, minor: 1, patch: 17 },
        page_url: "https://github.com/samoylenkodmitry/cranvr/releases/tag/v0.1.17".into(),
        dmg_url: None,
    };
    let mut status = Status::default();
    assert!(!status.show_banner());
    status.state = State::UpToDate;
    assert!(!status.show_banner());
    status.state = State::Available(release.clone());
    assert!(status.show_banner());
    status.dismissed = true;
    assert!(!status.show_banner());
    status.dismissed = false;
    status.state = State::HomebrewInstalled(release);
    assert!(status.show_banner());
}
