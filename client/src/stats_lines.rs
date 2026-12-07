//! Formats the client's stream counters into labeled lines with semantic levels.
//! Both the headset's Stats panel (`ui.rs`) and the counters page sent to the Mac
//! (`headset_page.rs`) read these lines, so both apps show the same numbers.

use crate::{
    hub::{DecoderView, Device, Snapshot, Stats},
    phone,
};
use cranvr_common::menu::Tone;

/// How a counter line should be emphasized.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Normal,
    Muted,
    Good,
    Warn,
    Bad,
}

impl Level {
    /// Maps the emphasis onto the shared menu tones used by `cranvr_common::menu`.
    pub fn tone(self) -> Tone {
        match self {
            Self::Normal => Tone::Normal,
            Self::Muted => Tone::Muted,
            Self::Good => Tone::Good,
            Self::Warn | Self::Bad => Tone::Warn,
        }
    }
}

/// The headset's own stream counters for a connected stream, without the Link/Stream header lines
/// that the Mac window already prints from the host.
pub fn counter_lines(
    snap: &Snapshot,
    device: Device,
    extra: &[(&'static str, String)],
) -> Vec<(&'static str, String, Level)> {
    let mut lines = Vec::new();
    // While the app has no input focus the host sends no pictures. The line says why numbers stop.
    if !snap.focus.is_focused() {
        lines.push((
            "Focus",
            format!("{}. The stream pauses and goes on when the focus returns.", crate::focus::describe(snap.focus)),
            Level::Warn,
        ));
    }
    let Some(stream) = &snap.stream else {
        return lines;
    };
    let stats = &snap.stats;
    let level = if device == Device::Headset && stats.shown_fps == 0.0 && stats.decoded_fps > 0.0 {
        Level::Normal
    } else {
        fps_level(stats.decoded_fps, stream.refresh_hz)
    };
    lines.push(("Frames", frames_text(stats, stream.refresh_hz, device), level));
    let (decoder, decoder_level) = decoder_text(stats);
    lines.push(("Decoder", decoder, decoder_level));
    lines.push(("Loss", loss_text(stats), if stats.units_lost > 0 { Level::Bad } else { Level::Normal }));
    lines.push((
        "FEC",
        format!("{} units recovered, {} packets restored", stats.units_recovered, stats.packets_recovered),
        Level::Normal,
    ));
    lines.push(("Latency", latency_text(stats), Level::Normal));
    lines.push(("Key frames", format!("{} requested", stats.key_requests), Level::Normal));
    lines.push(("Sealing", crypto_text(stats), if stats.packets_rejected > 0 { Level::Warn } else { Level::Normal }));
    lines.push(tracking_line(stats, device));
    if device == Device::Phone {
        lines.push((
            "Host's pose",
            stats.rendered_orientation.map_or("no frame yet".to_string(), |q| {
                format!("the newest frame was rendered for looking {:.2?}", phone::forward(q))
            }),
            Level::Normal,
        ));
    }
    lines.push(("Haptics", format!("{} pulses received", stats.haptic_pulses), Level::Normal));
    for (label, value) in extra {
        lines.push((*label, value.clone(), Level::Normal));
    }
    lines
}

fn tracking_line(stats: &Stats, device: Device) -> (&'static str, String, Level) {
    let (text, level) = match (device, stats.tracking_live) {
        (Device::Phone, true) => (
            format!(
                "from the phone's motion sensors, looking {}",
                stats.head_orientation.map_or("nowhere".to_string(), |q| format!("{:.2?}", phone::forward(q)))
            ),
            Level::Good,
        ),
        (Device::Phone, false) => ("no frames from the screen".to_string(), Level::Warn),
        (_, true) => ("from the headset".to_string(), Level::Good),
        (_, false) => ("placeholder values: no frames from a headset".to_string(), Level::Warn),
    };
    ("Tracking", text, level)
}

fn crypto_text(stats: &Stats) -> String {
    format!(
        "opening took {:.0} us a frame ({:.2} us a packet, {:.1}% of a core), {} packets refused",
        stats.open_us_per_frame, stats.open_us_per_packet, stats.open_core_pct, stats.packets_rejected
    )
}

fn fps_level(fps: f32, target: f32) -> Level {
    if fps >= target * 0.9 {
        Level::Good
    } else if fps >= target * 0.6 {
        Level::Warn
    } else {
        Level::Bad
    }
}

fn frames_text(stats: &Stats, target_hz: f32, device: Device) -> String {
    let received = format!("{:.1} fps decoded of {:.0}, {:.1} received, {:.1} Mbps", stats.decoded_fps, target_hz, stats.received_fps, stats.received_mbps);
    if device == Device::Phone {
        // The picture of a phone draws the newest frame. Cranpose counts nothing for it.
        return format!("{received}. The screen runs at {:.1} frames a second", stats.headset_fps);
    }
    format!(
        "{received}. The scene showed {:.1} a second, skipped {:.1} and repeated {:.1} of {:.1} headset frames",
        stats.shown_fps, stats.skipped_fps, stats.repeated_fps, stats.headset_fps
    )
}

fn decoder_text(stats: &Stats) -> (String, Level) {
    match &stats.decoder {
        DecoderView::Idle => ("waiting for the stream".into(), Level::Muted),
        DecoderView::NoHeadset => ("none: this window is not a headset, so nothing decodes".into(), Level::Warn),
        DecoderView::Failed(message) => (message.clone(), Level::Bad),
        DecoderView::Running => (
            format!(
                "{:.2} ms mean, {:.2} ms last, {:.2} ms longest, {} dropped",
                stats.decode_mean_ms, stats.decode_last_ms, stats.decode_max_ms, stats.decoder_dropped
            ),
            Level::Normal,
        ),
    }
}

fn loss_text(stats: &Stats) -> String {
    let lost = stats.packets_expected.saturating_sub(stats.packets_received);
    let percent = 100.0 * lost as f64 / stats.packets_expected.max(1) as f64;
    format!("{percent:.2}% of {} packets, {} frames lost", stats.packets_expected, stats.units_lost)
}

fn latency_text(stats: &Stats) -> String {
    let ms = |value: Option<f32>| value.map_or("-".to_string(), |v| format!("{v:.1}"));
    format!(
        "round trip {} ms, network {} ms, pose to decode {} ms, pose to display {} ms",
        ms(stats.rtt_ms),
        ms(stats.network_ms),
        ms(stats.sample_to_decode_ms),
        ms(stats.sample_to_display_ms)
    )
}
