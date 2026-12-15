use super::*;
use cranvr_host_core::window_geometry::clip_to_display;

fn display(stream: u8, x: f64, y: f64, w: f64, h: f64, pixels: [u32; 2]) -> DisplayRect {
    DisplayRect { stream, display_id: u32::from(stream), bounds: Rect { x, y, w, h }, pixels }
}

fn win(id: u32, x: f64, y: f64, w: f64, h: f64, title: &str) -> WindowInfo {
    WindowInfo { id, pid: 100 + id as i32, layer: 0, alpha: 1.0, bounds: Rect { x, y, w, h }, title: title.into() }
}

#[test]
fn only_windows_smaller_than_the_display_are_offered_for_lifting() {
    let d = display(1, 0.0, 0.0, 1920.0, 1080.0, [3840, 2160]);
    // 800 x 500 points (1600 x 1000 px on 2x HiDPI): 41.7% wide -> liftable.
    let small = win(10, 560.0, 290.0, 800.0, 500.0, "Terminal");
    let only_small = [small.clone()];
    let (picked, clipped) = pick_at(&only_small, &d, [0.5, 0.5]).expect("small window should lift");
    assert_eq!(picked.id, 10);
    assert_eq!(clipped.size_px, [1600, 1000]);
    assert_eq!(clipped.points, [800, 500]);
    assert_eq!(clipped.crop_px, [1120, 580, 1600, 1000]);
    assert!((clipped.bounds_uv[0] - 560.0 / 1920.0).abs() < 1e-5);

    // Full-width window (1920 pt) gains nothing -> never offered.
    let full = win(11, 0.0, 0.0, 1920.0, 1080.0, "Browser");
    assert!(pick_at(std::slice::from_ref(&full), &d, [0.5, 0.5]).is_none());

    // Near-full-width window (>= 95% of display width) -> not offered.
    let wide = win(12, 20.0, 40.0, 1880.0, 900.0, "Wide");
    assert!(pick_at(&[wide], &d, [0.5, 0.5]).is_none());

    // Full-width window in front of a small window must NOT let the ray punch through to the hidden window.
    assert!(pick_at(&[full, small], &d, [0.5, 0.5]).is_none());

    // Tiny degenerate sliver (< 64 pt) -> not offered.
    let tiny = win(13, 940.0, 520.0, 40.0, 40.0, "Sliver");
    assert!(pick_at(&[tiny], &d, [0.5, 0.5]).is_none());
}

#[test]
fn overlays_and_transparent_windows_do_not_steal_hits() {
    let d = display(1, 0.0, 0.0, 1920.0, 1080.0, [3840, 2160]);
    let overlay = WindowInfo { layer: 24, ..win(1, 0.0, 0.0, 1920.0, 1080.0, "MenuBar") };
    let invisible = WindowInfo { alpha: 0.0, ..win(2, 0.0, 0.0, 1920.0, 1080.0, "Hidden") };
    let editor = win(3, 200.0, 100.0, 900.0, 700.0, "Editor");
    let windows = [overlay, invisible, editor];
    let (picked, _) = pick_at(&windows, &d, [0.3, 0.3]).expect("normal window below overlays");
    assert_eq!(picked.id, 3);
}

#[test]
fn window_partially_off_display_clips_to_even_pixels_inside_bounds() {
    let d = display(1, 1920.0, 0.0, 1920.0, 1080.0, [3840, 2160]);
    // Overhangs left edge of display 2 by 100 points and bottom by 50 points.
    let w = win(20, 1820.0, 730.0, 700.0, 400.0, "Notes");
    let clipped = clip_to_display(w.bounds, d.bounds, d.pixels).expect("visible intersection");
    assert_eq!(clipped.points, [600, 350]);
    assert_eq!(clipped.crop_px, [0, 1460, 1200, 700]);
    assert_eq!(clipped.crop_px[0] % 2, 0);
    assert_eq!(clipped.crop_px[1] % 2, 0);
    assert_eq!(clipped.crop_px[2] % 2, 0);
    assert_eq!(clipped.crop_px[3] % 2, 0);
    assert!(clipped.crop_px[0] + clipped.crop_px[2] <= 3840);
    assert!(clipped.crop_px[1] + clipped.crop_px[3] <= 2160);
    assert!(clipped.bounds_uv[0] >= 0.0 && clipped.bounds_uv[2] <= 1.0);
    assert!(clipped.bounds_uv[1] >= 0.0 && clipped.bounds_uv[3] <= 1.0);
}

#[test]
fn locate_follows_window_across_displays_and_drops_when_closed() {
    let displays = [
        display(1, 0.0, 0.0, 1920.0, 1080.0, [3840, 2160]),
        display(2, 1920.0, 0.0, 1920.0, 1080.0, [3840, 2160]),
    ];
    let on_second = vec![win(5, 2100.0, 200.0, 800.0, 500.0, "Moved")];
    let (_, disp, clipped) = locate_window(&on_second, 5, &displays, 1).expect("found on display 2");
    assert_eq!(disp.stream, 2);
    assert_eq!(clipped.size_px, [1600, 1000]);

    // Window disappears from window list -> closed -> None.
    assert!(locate_window(&[], 5, &displays, 2).is_none());
}

#[test]
fn crop_rect_for_capture_always_produces_even_in_bounds_rect() {
    let rect = crop_rect_for_capture([0.251, 0.333, 0.668, 0.796], [3840, 2160]).expect("valid rect");
    assert!(rect.iter().all(|v| v % 2 == 0), "{rect:?}");
    assert!(rect[0] + rect[2] <= 3840 && rect[1] + rect[3] <= 2160, "{rect:?}");
    assert!(rect[2] >= 64 && rect[3] >= 64, "{rect:?}");
}

#[test]
fn format_title_falls_back_from_window_name_to_owner_to_id() {
    assert_eq!(format_title(Some("  Docs  "), Some("Safari"), 7), "Docs");
    assert_eq!(format_title(Some("   "), Some("Terminal"), 7), "Terminal");
    assert_eq!(format_title(None, None, 7), "Window 7");
}
