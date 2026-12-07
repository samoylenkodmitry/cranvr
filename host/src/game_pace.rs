//! Cadence pacing for game frames on the host.
//!
//! A VR game under Wine may briefly burst above the headset's real refresh rate (for example when
//! a pose jitter timeout and a subsequent tracking packet wake `xrWaitFrame` half a period apart,
//! or when the headset's real refresh period is slightly slower than the nominal integer rate or
//! switches to half cadence). Forwarding those bursts fills the headset's frame queue, wedges
//! unplanned target selection one period behind, and overloads the headset decoder.
//!
//! [`GamePacer`] holds a one-frame token budget that refills at the headset's live display cadence.
//! Admitted frames never wait (`0 ms` added host delay) and `frame_consumed` is never stalled, so
//! the game's internal render pipeline stays shallow. Excess burst frames arriving within
//! [`READY`] of a display period (such as `0.5 * period` double-wakes or sustained oversend above
//! the headset's refresh rate) are dropped immediately before encode and their swapchain image is
//! returned at once.

use std::time::{Duration, Instant};

/// Initial/reset budget (one full frame) so the first frame after start or pause admits immediately
/// without stockpiling extra burst credit.
const INIT: f64 = 1.0;
/// Maximum stored budget (`15.4 ms` at 120 Hz). Holds credit across `12` to `15 ms` pose jitter
/// and single slow game frames followed by `5.5` to `7.0 ms` recovery frames without letting a
/// post-stall burst exceed the headset's 3-frame queue (`CAP - READY = 1.33`).
const CAP: f64 = 1.85;
/// Budget floor after spending so an early jittered admit cannot stall subsequent frames.
const FLOOR: f64 = -1.0;
/// Share of a frame period required before admitting the next game frame. Drops `0.50 * period`
/// bursts when budget sits at zero (such as a `120 -> 60 Hz` cadence switch) while capping
/// sustained output strictly to the headset's live display cadence.
const READY: f64 = 0.52;
/// Minimum inter-frame gap as a share of the display period (`2.1 ms` at 120 Hz). Rejects
/// back-to-back sub-2 ms double-wakes even right after a long stall filled the bucket to `CAP`,
/// without dropping valid `0.5 * period` catch-up slots after a skipped frame.
const MIN_GAP: f64 = 0.25;
/// Smallest supported period (`1 ms`, 1000 Hz) to guard against divide-by-zero on bad inputs.
const MIN_PERIOD: Duration = Duration::from_millis(1);

/// Zero-hold dual leaky-bucket cadence gate for game frames driven by the headset's measured period.
pub struct GamePacer {
    period: Duration,
    budget: f64,
    last: Instant,
    last_admit: Option<Instant>,
}

impl GamePacer {
    /// Creates a pacer starting with a full frame budget at `period`.
    pub fn new(period: Duration) -> Self {
        Self::new_at(period, Instant::now())
    }

    fn new_at(period: Duration, now: Instant) -> Self {
        Self {
            period: period.max(MIN_PERIOD),
            budget: INIT,
            last: now,
            last_admit: None,
        }
    }

    /// Updates the target display period (for example as `DisplayLock` refines the headset's real
    /// refresh period or switches between full and half cadence).
    pub fn set_period(&mut self, period: Duration) {
        self.set_period_at(period, Instant::now());
    }

    fn set_period_at(&mut self, period: Duration, now: Instant) {
        let period = period.max(MIN_PERIOD);
        if period == self.period {
            return;
        }
        self.refill_at(now);
        self.period = period;
    }

    /// Restores a full frame budget (for example after a pause, disconnect, or new game).
    pub fn reset(&mut self) {
        self.reset_at(Instant::now());
    }

    fn reset_at(&mut self, now: Instant) {
        self.budget = INIT;
        self.last = now;
        self.last_admit = None;
    }

    /// Whether a game frame may be encoded and sent now without exceeding display cadence.
    pub fn ready(&mut self) -> bool {
        self.ready_at(Instant::now())
    }

    fn ready_at(&mut self, now: Instant) -> bool {
        self.refill_at(now);
        if let Some(prev) = self.last_admit {
            let gap = now.saturating_duration_since(prev).as_secs_f64();
            if gap < self.period.as_secs_f64() * MIN_GAP {
                return false;
            }
        }
        self.budget >= READY
    }

    /// Consumes one display slot from the budget when a game frame is admitted for composition and encoding.
    pub fn spend(&mut self) {
        self.spend_at(Instant::now());
    }

    fn spend_at(&mut self, now: Instant) {
        self.refill_at(now);
        self.budget = (self.budget - 1.0).max(FLOOR);
        self.last_admit = Some(now);
    }

    fn refill_at(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        let added = elapsed / self.period.as_secs_f64();
        self.budget = (self.budget + added).min(CAP);
        self.last = now;
    }
}

#[cfg(test)]
#[path = "tests/game_pace.rs"]
mod tests;
