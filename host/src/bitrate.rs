//! The eye stream's bitrate controller (issue #97), shared via `cranvr-host-core`.

#[allow(unused_imports)]
pub use cranvr_host_core::bitrate::{
    start_for, Change, Control, Second, FLOOR_BPS, NETWORK_START_FRAME_BITS, TICK,
};

/// The log line of one second of the link: what the headset reported, what the host sent, and the
/// target with its change.
pub fn describe(
    w: &crate::headset::LinkWindow,
    encoded: u32,
    queued: crate::send_queue::Counts,
    change: Option<Change>,
    target: u64,
) -> String {
    let per = |sum: f64, n: u32| sum / f64::from(n.max(1));
    let change = match change {
        Some(Change::Cut { from, to, share }) => {
            format!(
                "; the target falls from {} to {} Mbps: {:.1}% of the frames missed their point",
                from / 1_000_000,
                to / 1_000_000,
                share * 100.0
            )
        }
        Some(Change::Raise { from, to }) => format!(
            "; the target rises from {} to {} Mbps: the link stayed calm",
            from / 1_000_000,
            to / 1_000_000
        ),
        Some(Change::Unseen { from, to }) => {
            format!(
                "; the target falls from {} to {} Mbps: the headset shows no stream",
                from / 1_000_000,
                to / 1_000_000
            )
        }
        Some(Change::Seen { from, to }) => format!(
            "; the target goes from {} to {} Mbps: the headset shows the stream again",
            from / 1_000_000,
            to / 1_000_000
        ),
        None => String::new(),
    };
    format!(
        "Eye stream link: {encoded} frames encoded, {} dropped before the send (up to {} waited), {} reported, {} late, {} replaced; pose to display {:.1} ms; network {:.2} ms (most {:.2}); {} frames sent, {:.1} KB a frame, send {:.2} ms (most {:.2}), {} sends refused; target {} Mbps{change}",
        queued.dropped,
        queued.most,
        w.frames,
        w.late,
        w.replaced,
        per(w.display_ms, w.display_frames),
        per(w.network_ms, w.network_frames),
        w.network_max_ms,
        w.sent_frames,
        w.sent_bytes as f64 / f64::from(w.sent_frames.max(1)) / 1000.0,
        per(w.send_ms, w.sent_frames),
        w.send_max_ms,
        w.refused_sends,
        target / 1_000_000,
    )
}

#[cfg(test)]
#[path = "tests/bitrate.rs"]
mod tests;
