use super::*;
use crate::window_list::{Rect, WindowInfo};

fn display_1() -> DisplayRect {
    DisplayRect {
        stream: DESKTOP_STREAM,
        display_id: 1,
        bounds: Rect { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0 },
        pixels: [3840, 2160],
    }
}

fn tracked(id: u32, crop_index: u8) -> TrackedWindow {
    TrackedWindow {
        window_id: id,
        pid: 42,
        parent_stream: DESKTOP_STREAM,
        crop_stream: window_stream(crop_index),
        title: format!("Window {id}"),
        bounds_uv: [0.1, 0.1, 0.5, 0.5],
        size_px: [1536, 864],
        points: [768, 432],
    }
}

fn window_info(id: u32, x: f64, y: f64, w: f64, h: f64) -> WindowInfo {
    WindowInfo {
        id,
        pid: 42,
        title: format!("Window {id}"),
        bounds: Rect { x, y, w, h },
        layer: 0,
        alpha: 1.0,
    }
}

fn wish(enabled: bool) -> DesktopWish {
    DesktopWish { enabled, max_width: 1920, max_fps: 60 }
}

#[test]
fn lifted_windows_do_not_poll_when_both_parent_and_crop_are_hidden() {
    let mut windows = LiftedWindows::default();
    assert!(!windows.any_shown(&[DESKTOP_STREAM]), "no lifted windows -> no poll");

    windows.entries.push(tracked(100, 0));
    assert!(!windows.any_shown(&[]), "hidden parent and no crop wish -> no poll");

    windows.wishes[0] = Some(wish(false));
    assert!(!windows.any_shown(&[]), "disabled crop wish and hidden parent -> no poll");

    assert!(windows.any_shown(&[DESKTOP_STREAM]), "running parent display polls the window");

    windows.wishes[0] = Some(wish(true));
    assert!(windows.any_shown(&[]), "enabled crop wish polls the window even when parent is hidden");
}

#[test]
fn hidden_window_refreshes_moved_bounds_and_drops_if_closed_on_reshow() {
    let displays = [display_1()];
    let mut windows = LiftedWindows::default();
    windows.entries.push(tracked(100, 0));
    windows.entries.push(tracked(200, 1));

    // Only window 100 has its crop wish on while display 1 is hidden; window 200 stays hidden and
    // is not dropped even if absent from the snapshot until it shows again.
    windows.wishes[0] = Some(wish(true));
    let moved_100 = window_info(100, 384.0, 216.0, 960.0, 540.0);
    let proto = windows.apply_poll(&[moved_100], &displays, &[]).expect("moved shown window emits update");
    assert_eq!(proto.len(), 2, "hidden window 200 stays untouched while hidden");
    assert_eq!(proto[0].window_id, 100);
    assert!((proto[0].bounds_uv[0] - 0.2).abs() < 1e-4 && (proto[0].bounds_uv[2] - 0.7).abs() < 1e-4);
    assert_eq!(proto[1].window_id, 200);

    // When window 200's crop wish turns on (or its parent display shows again), the immediate
    // refresh removes it since it closed while hidden, and clears its wish.
    windows.wishes[1] = Some(wish(true));
    let proto = windows.apply_poll(&[window_info(100, 384.0, 216.0, 960.0, 540.0)], &displays, &[]).expect("closed window removed on reshow");
    assert_eq!(proto.len(), 1);
    assert_eq!(proto[0].window_id, 100);
    assert!(windows.wishes[1].is_none(), "removed window clears its crop wish");
}
