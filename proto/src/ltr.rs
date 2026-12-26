//! Long-Term Reference (LTR) frame tracker for 1-frame packet-loss recovery without IDR spikes.
//!
//! Shared across macOS VideoToolbox, Linux NVENC, bare-metal CranOS hosts, and CranDesk hosts.

use std::collections::VecDeque;
use std::time::Instant;

/// Maximum encoded stereo pixel count (width * height) where UDP streams automatically enable
/// low-latency rate control and LTR.
pub const LTR_MAX_PIXELS: u64 = 3_000_000;

/// Repeat recovery window (500 ms) within which a second loss before post-refresh confirmation
/// escalates automatically to a full IDR so the decoder never stays stuck.
const IDR_FALLBACK_WINDOW_NS: u64 = 500_000_000;

const SENT_CAP: usize = 64;

/// Decides `(strict_rate, enable_ltr)` for the eye stream encoder.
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

/// Which recovery frame the encoder should emit after a client key-frame request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    LtrRefresh,
    Idr,
}

#[derive(Default)]
pub struct LtrTracker {
    sent: VecDeque<(u32, i64, u64)>,
    pending_acks: Vec<i64>,
    acknowledged_count: u64,
    last_refresh_ns: Option<u64>,
    ltr_refreshes: u32,
    idr_recoveries: u32,
    epoch: Option<Instant>,
}

impl LtrTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Notes that wire frame `wire_frame` carried LTR token `token` at monotonic `now_ns`.
    pub fn note_sent_ns(&mut self, wire_frame: u32, token: i64, now_ns: u64) {
        if self.sent.len() >= SENT_CAP {
            self.sent.pop_front();
        }
        self.sent.push_back((wire_frame, token, now_ns));
    }

    /// Notes that the receiver decoded and confirmed `wire_frame` (exact match).
    pub fn on_frame_confirmed(&mut self, wire_frame: u32) {
        let Some(pos) = self.sent.iter().position(|(f, _, _)| *f == wire_frame) else {
            return;
        };
        let (_, token, sent_ns) = self.sent[pos];
        self.sent.drain(..=pos);
        if !self.pending_acks.contains(&token) {
            self.pending_acks.push(token);
        }
        self.acknowledged_count += 1;
        if self.last_refresh_ns.is_some_and(|at| sent_ns >= at) {
            self.last_refresh_ns = None;
        }
    }

    /// Notes that the receiver has cumulatively decoded through `wire_frame`, confirming every
    /// tracked LTR frame with sequence `<= wire_frame` (in wrapping order within 1000 frames).
    pub fn on_frames_confirmed_through(&mut self, wire_frame: u32) {
        while let Some(&(seq, token, sent_ns)) = self.sent.front() {
            if wire_frame.wrapping_sub(seq) < 1000 {
                self.sent.pop_front();
                if !self.pending_acks.contains(&token) {
                    self.pending_acks.push(token);
                }
                self.acknowledged_count += 1;
                if self.last_refresh_ns.is_some_and(|at| sent_ns >= at) {
                    self.last_refresh_ns = None;
                }
            } else {
                break;
            }
        }
    }

    /// Drains newly confirmed LTR tokens to pass to the encoder on the next frame.
    pub fn take_acknowledged(&mut self) -> Vec<i64> {
        core::mem::take(&mut self.pending_acks)
    }

    /// Chooses LTR refresh or full IDR when the receiver reports packet loss at `now_ns`.
    pub fn request_recovery_ns(&mut self, now_ns: u64) -> Recovery {
        let can_ltr = self.acknowledged_count > 0
            && self
                .last_refresh_ns
                .is_none_or(|at| now_ns.saturating_sub(at) >= IDR_FALLBACK_WINDOW_NS);
        if can_ltr {
            self.last_refresh_ns = Some(now_ns);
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
        self.last_refresh_ns = None;
    }

    /// Returns `(ltr_refreshes, idr_recoveries)` since the last call.
    pub fn take_counts(&mut self) -> (u32, u32) {
        let counts = (self.ltr_refreshes, self.idr_recoveries);
        self.ltr_refreshes = 0;
        self.idr_recoveries = 0;
        counts
    }

    fn instant_to_ns(&mut self, now: Instant) -> u64 {
        let base = *self.epoch.get_or_insert(now);
        now.saturating_duration_since(base)
            .as_nanos()
            .min(u64::MAX as u128) as u64
    }

    pub fn note_sent(&mut self, wire_frame: u32, token: i64, now: Instant) {
        let ns = self.instant_to_ns(now);
        self.note_sent_ns(wire_frame, token, ns);
    }

    pub fn request_recovery(&mut self, now: Instant) -> Recovery {
        let ns = self.instant_to_ns(now);
        self.request_recovery_ns(ns)
    }
}
