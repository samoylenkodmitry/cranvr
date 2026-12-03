use super::is_capture_folder;

#[test]
fn capture_folder_filter_matches_quest_and_android_capture_paths() {
    assert!(is_capture_folder("Oculus/Screenshots/"));
    assert!(is_capture_folder("Oculus/VideoShots/"));
    assert!(is_capture_folder("/storage/emulated/0/Oculus/VideoShots/clip.mp4"));
    assert!(is_capture_folder("Pictures/Screenshots/"));
    assert!(is_capture_folder("Movies/Screenrecordings/"));
    assert!(!is_capture_folder("Download/"));
    assert!(!is_capture_folder("DCIM/Camera/"));
}
