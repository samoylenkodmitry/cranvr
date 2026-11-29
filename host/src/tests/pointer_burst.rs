use super::{is_older_seq, next_mouse};
use cranvr_common::controls::mouse::LEFT;
use cranvr_proto::message::Mouse;
use std::{sync::mpsc, time::Duration};

fn mouse(seq: u32, hit: [f32; 2], buttons: u8) -> Mouse {
    Mouse { seq, sent: 0, hit: Some(hit), buttons, scroll: [0.0; 2] }
}

fn drain_all(events: &[Mouse]) -> Vec<Mouse> {
    let (sender, receiver) = mpsc::channel();
    for event in events {
        sender.send(*event).unwrap();
    }
    let mut pending = None;
    let mut last_seq = None;
    let mut last_buttons = 0u8;
    let mut out = Vec::new();
    while let Ok(Some(message)) = next_mouse(&receiver, &mut pending, last_seq, last_buttons, Duration::ZERO) {
        if is_older_seq(last_seq, message.seq) {
            continue;
        }
        last_seq = Some(message.seq);
        last_buttons = message.buttons;
        out.push(message);
    }
    out
}

#[test]
fn burst_coalescing_keeps_quick_press_and_release_while_collapsing_moves() {
    let burst = [
        mouse(1, [0.1, 0.1], 0),
        mouse(2, [0.2, 0.2], 0),
        mouse(3, [0.2, 0.2], LEFT),
        mouse(4, [0.2, 0.2], 0),
    ];
    let got = drain_all(&burst);
    let summary: Vec<(u32, u8)> = got.iter().map(|m| (m.seq, m.buttons)).collect();
    assert_eq!(summary, vec![(2, 0), (3, LEFT), (4, 0)]);
}

#[test]
fn burst_coalescing_preserves_press_point_collapses_drags_and_drops_stale_udp_packets() {
    let burst = [
        mouse(10, [0.3, 0.3], LEFT),
        mouse(11, [0.4, 0.4], LEFT),
        mouse(9, [0.1, 0.1], 0),
        mouse(12, [0.5, 0.5], LEFT),
        mouse(13, [0.5, 0.5], 0),
    ];
    let got = drain_all(&burst);
    let summary: Vec<(u32, u8)> = got.iter().map(|m| (m.seq, m.buttons)).collect();
    assert_eq!(summary, vec![(10, LEFT), (12, LEFT), (13, 0)]);
}
