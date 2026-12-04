//! VideoToolbox Long-Term Reference (LTR) frame tracking for packet-loss recovery without IDR
//! bitrate spikes.
//!
//! Apple Silicon's VideoToolbox HEVC encoder supports `kVTCompressionPropertyKey_EnableLTR` when
//! `EnableLowLatencyRateControl` (`strict_rate`) is active. Each encoded frame carries a unique
//! acknowledgement token (`kVTSampleAttachmentKey_RequireLTRAcknowledgementToken`). Once the
//! headset confirms that it decoded and displayed a frame (`FrameTiming`), the host feeds that
//! frame's token back to VideoToolbox via `kVTEncodeFrameOptionKey_AcknowledgedLTRTokens`.
//!
//! On subsequent packet loss (`RequestKeyFrame`), the host asks VideoToolbox for an LTR refresh
//! (`kVTEncodeFrameOptionKey_ForceLTRRefresh`) instead of a full IDR. VideoToolbox encodes a
//! smaller P-frame referencing an acknowledged LTR frame still held in the headset decoder's DPB.
//! If a second recovery request arrives before a post-refresh frame is confirmed (within
//! [`IDR_FALLBACK_WINDOW`]), or before any LTR frame has been confirmed, recovery falls back
//! automatically to a full IDR.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Maximum encoded stereo pixel count (width * height) where UDP streams automatically enable
/// low-latency rate control + LTR. Measured on Apple M5: 1984x928 (1.84 MP) encodes at 266 fps
/// (3.72 ms mean) and 2432x1152 (2.80 MP) at 187 fps (5.31 ms mean) with zero LTR overhead,
/// leaving large 120 Hz headroom while keeping unfoveated >3 MP streams on 2-frame overlap.
pub const LTR_MAX_PIXELS: u64 = 3_000_000;

/// If another recovery request arrives within this window after an LTR refresh without a
/// confirmed post-refresh frame, fall back to a full IDR so the decoder can never stay stuck.
const IDR_FALLBACK_WINDOW: Duration = Duration::from_millis(500);

/// Sent LTR frames retained while waiting for `FrameTiming` confirmation.
const SENT_CAP: usize = 64;

/// Decides `(strict_rate, enable_ltr)` for the eye stream encoder.
///
/// VideoToolbox requires `EnableLowLatencyRateControl` (`strict_rate`) to enable LTR. Explicit
/// `--strict-rate` always enables LTR. Otherwise UDP links (Wi-Fi / USB network, where packet
/// loss occurs) enable `strict_rate` + LTR when the foveated frame fits within [`LTR_MAX_PIXELS`].
/// TCP links (`adb reverse`, zero packet loss) keep `strict_rate = false` unless requested.
pub fn eye_stream_ltr_mode(strict_rate: bool, udp: bool, eye_w: u32, eye_h: u32) -> (bool, bool) {
    if strict_rate {
        return (true, true);
    }
    let pixels = u64::from(eye_w) * 2 * u64::from(eye_h);
    if udp && pixels <= LTR_MAX_PIXELS {
        (true, true)
    } else {
        (false, false)
    }
}

/// Which recovery frame the encoder should emit after a client `RequestKeyFrame`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    LtrRefresh,
    Idr,
}

#[derive(Default)]
pub struct LtrTracker {
    sent: VecDeque<(u32, i64, Instant)>,
    pending_acks: Vec<i64>,
    acknowledged_count: u64,
    last_refresh_at: Option<Instant>,
    ltr_refreshes: u32,
    idr_recoveries: u32,
}

impl LtrTracker {
    /// Notes that wire frame `wire_frame` carried VideoToolbox LTR token `token`.
    pub fn note_sent(&mut self, wire_frame: u32, token: i64, now: Instant) {
        if self.sent.len() >= SENT_CAP {
            self.sent.pop_front();
        }
        self.sent.push_back((wire_frame, token, now));
    }

    /// Notes that the headset decoded and displayed `wire_frame` (`FrameTiming`).
    pub fn on_frame_confirmed(&mut self, wire_frame: u32) {
        let Some(pos) = self.sent.iter().position(|(f, _, _)| *f == wire_frame) else {
            return;
        };
        let (_, token, sent_at) = self.sent[pos];
        self.sent.drain(..=pos);
        if !self.pending_acks.contains(&token) {
            self.pending_acks.push(token);
        }
        self.acknowledged_count += 1;
        if self.last_refresh_at.is_some_and(|at| sent_at >= at) {
            self.last_refresh_at = None;
        }
    }

    /// Drains newly confirmed LTR tokens to pass to VideoToolbox on the next encode call.
    pub fn take_acknowledged(&mut self) -> Vec<i64> {
        std::mem::take(&mut self.pending_acks)
    }

    /// Chooses LTR refresh or full IDR when the client reports packet loss.
    pub fn request_recovery(&mut self, now: Instant) -> Recovery {
        let can_ltr = self.acknowledged_count > 0
            && self.last_refresh_at.is_none_or(|at| now.saturating_duration_since(at) >= IDR_FALLBACK_WINDOW);
        if can_ltr {
            self.last_refresh_at = Some(now);
            self.ltr_refreshes += 1;
            Recovery::LtrRefresh
        } else {
            self.reset();
            self.idr_recoveries += 1;
            Recovery::Idr
        }
    }

    /// Clears tracked tokens when a new session, focus resume, or full IDR resets the decoder DPB.
    pub fn reset(&mut self) {
        self.sent.clear();
        self.pending_acks.clear();
        self.acknowledged_count = 0;
        self.last_refresh_at = None;
    }

    /// Returns `(ltr_refreshes, idr_recoveries)` since the last call.
    pub fn take_counts(&mut self) -> (u32, u32) {
        let counts = (self.ltr_refreshes, self.idr_recoveries);
        self.ltr_refreshes = 0;
        self.idr_recoveries = 0;
        counts
    }
}

#[cfg(test)]
#[path = "tests/ltr.rs"]
mod tests;
