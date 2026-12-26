//! Adaptive quantizer cap for desktop text crispness over VideoToolbox.
//!
//! Holding `max_qp` at [`DEFAULT_MAX_QP`] keeps desktop text around 39 dB on static and light-motion
//! frames. When full-screen video pushes the trailing 1-second non-IDR byte rate above 2.5x the
//! bitrate budget, the cap drops off; it turns back on once trailing traffic settles below 1/8 of
//! the budget, with a 1-second hysteresis cooldown between session swaps.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Proven desktop text crispness quantizer ceiling (~39 dB text quality).
pub const DEFAULT_MAX_QP: u8 = 18;
const RATE_WINDOW: Duration = Duration::from_secs(1);
/// Drop the quantizer cap when 1-second non-IDR output exceeds 2.5x the target byte budget.
const CAP_OFF_HALVES: u64 = 5;
/// Restore the quantizer cap once 1-second non-IDR output falls below budget / 8.
const CAP_BACK_DIV: u64 = 8;
/// Minimum cooldown between session swaps so each swap does not trigger back-to-back IDRs.
const SWAP_GAP: Duration = Duration::from_secs(1);

/// Tracks trailing non-IDR output bytes and decides when to toggle the VideoToolbox `max_qp` cap.
pub struct AdaptiveQp {
    budget_bytes_per_sec: u64,
    capped: bool,
    cap_changed: Option<Instant>,
    window: VecDeque<(Instant, u64)>,
}

impl AdaptiveQp {
    /// Creates an adaptive quantizer gate starting capped at `DEFAULT_MAX_QP` for `bitrate_bps`.
    pub fn new(bitrate_bps: u64) -> Self {
        Self {
            budget_bytes_per_sec: bitrate_bps / 8,
            capped: true,
            cap_changed: None,
            window: VecDeque::with_capacity(128),
        }
    }

    /// Whether the quantizer cap is currently active.
    pub fn is_capped(&self) -> bool {
        self.capped
    }

    /// Records one completed encoded frame at `now`. Keyframes are excluded because a single sharp
    /// desktop IDR can exceed a full second's average bitrate on its own.
    pub fn record_frame(&mut self, bytes: usize, is_key: bool, now: Instant) {
        if !is_key {
            self.window.push_back((now, bytes as u64));
        }
        self.prune(now);
    }

    /// Computes whether the quantizer cap should change at `now`, returning
    /// `Some((next_capped, trailing_bytes))` when a transition is due without mutating `capped`
    /// yet. Call [`Self::commit_cap`] once the new encoder session has opened.
    pub fn desired_change(&mut self, now: Instant) -> Option<(bool, u64)> {
        self.prune(now);
        let last_second: u64 = self.window.iter().map(|(_, b)| *b).sum();
        let want_cap = if self.capped {
            last_second <= self.budget_bytes_per_sec.saturating_mul(CAP_OFF_HALVES) / 2
        } else {
            last_second < self.budget_bytes_per_sec / CAP_BACK_DIV
        };
        if want_cap != self.capped
            && self
                .cap_changed
                .is_none_or(|at| now.duration_since(at) >= SWAP_GAP)
        {
            Some((want_cap, last_second))
        } else {
            None
        }
    }

    /// Commits a cap state change returned by [`Self::desired_change`] at `now`.
    pub fn commit_cap(&mut self, capped: bool, now: Instant) {
        self.capped = capped;
        self.cap_changed = Some(now);
    }

    /// Evaluates the trailing 1-second window at `now` and immediately commits any transition.
    /// Returns `true` when the capped state changed (signaling the caller to reopen its encoder
    /// session with or without `max_qp`).
    pub fn evaluate(&mut self, now: Instant) -> bool {
        if let Some((want_cap, _)) = self.desired_change(now) {
            self.commit_cap(want_cap, now);
            true
        } else {
            false
        }
    }

    fn prune(&mut self, now: Instant) {
        while self
            .window
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > RATE_WINDOW)
        {
            self.window.pop_front();
        }
    }
}
