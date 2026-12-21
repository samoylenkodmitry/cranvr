//! Zero-hold dual leaky-bucket cadence pacer for game frames shared across macOS, Linux, and CranOS.
//!
//! Prevents Wine/OpenXR burst frames (`0.5 * period` double-wakes or `120 -> 60 Hz` cadence switches)
//! from filling the headset's 3-frame decoder queue without adding any hold delay to admitted frames.

#[cfg(feature = "std-fs")]
use core::time::Duration;

const INIT: f64 = 1.0;
const CAP: f64 = 1.85;
const FLOOR: f64 = -1.0;
const READY: f64 = 0.52;
const MIN_GAP: f64 = 0.25;
const MIN_PERIOD_NS: u64 = 1_000_000; // 1 ms (1000 Hz)

/// Platform-independent cadence pacer driven by monotonic nanosecond timestamps (`u64`)
/// or `std::time::Instant` when the `std-fs` feature is enabled.
#[derive(Clone, Debug)]
pub struct GamePacer {
    period_ns: u64,
    budget: f64,
    last_ns: u64,
    last_admit_ns: Option<u64>,
    #[cfg(feature = "std-fs")]
    epoch: Option<std::time::Instant>,
}

impl GamePacer {
    /// Creates a pacer using explicit monotonic nanosecond timestamps (suitable for bare-metal kernels).
    pub fn new_at_ns(period_ns: u64, now_ns: u64) -> Self {
        Self {
            period_ns: period_ns.max(MIN_PERIOD_NS),
            budget: INIT,
            last_ns: now_ns,
            last_admit_ns: None,
            #[cfg(feature = "std-fs")]
            epoch: None,
        }
    }

    pub fn set_period_at_ns(&mut self, period_ns: u64, now_ns: u64) {
        let period_ns = period_ns.max(MIN_PERIOD_NS);
        if period_ns == self.period_ns {
            return;
        }
        self.refill_at_ns(now_ns);
        self.period_ns = period_ns;
    }

    pub fn reset_at_ns(&mut self, now_ns: u64) {
        self.budget = INIT;
        self.last_ns = now_ns;
        self.last_admit_ns = None;
    }

    pub fn ready_at_ns(&mut self, now_ns: u64) -> bool {
        self.refill_at_ns(now_ns);
        if let Some(prev) = self.last_admit_ns {
            let gap_ns = now_ns.saturating_sub(prev) as f64;
            if gap_ns < self.period_ns as f64 * MIN_GAP {
                return false;
            }
        }
        self.budget >= READY
    }

    pub fn spend_at_ns(&mut self, now_ns: u64) {
        self.refill_at_ns(now_ns);
        self.budget = (self.budget - 1.0).max(FLOOR);
        self.last_admit_ns = Some(now_ns);
    }

    fn refill_at_ns(&mut self, now_ns: u64) {
        let elapsed_ns = now_ns.saturating_sub(self.last_ns) as f64;
        let added = elapsed_ns / self.period_ns as f64;
        self.budget = (self.budget + added).min(CAP);
        self.last_ns = now_ns;
    }

    #[cfg(feature = "std-fs")]
    fn instant_to_ns(&mut self, now: std::time::Instant) -> u64 {
        let base = *self.epoch.get_or_insert(now);
        now.saturating_duration_since(base).as_nanos().min(u64::MAX as u128) as u64
    }

    #[cfg(feature = "std-fs")]
    pub fn new(period: Duration) -> Self {
        Self::new_at(period, std::time::Instant::now())
    }

    #[cfg(feature = "std-fs")]
    pub fn new_at(period: Duration, now: std::time::Instant) -> Self {
        let mut p = Self::new_at_ns(period.as_nanos().min(u64::MAX as u128) as u64, 0);
        p.epoch = Some(now);
        p
    }

    #[cfg(feature = "std-fs")]
    pub fn set_period(&mut self, period: Duration) {
        self.set_period_at(period, std::time::Instant::now());
    }

    #[cfg(feature = "std-fs")]
    pub fn set_period_at(&mut self, period: Duration, now: std::time::Instant) {
        let ns = self.instant_to_ns(now);
        self.set_period_at_ns(period.as_nanos().min(u64::MAX as u128) as u64, ns);
    }

    #[cfg(feature = "std-fs")]
    pub fn reset(&mut self) {
        self.reset_at(std::time::Instant::now());
    }

    #[cfg(feature = "std-fs")]
    pub fn reset_at(&mut self, now: std::time::Instant) {
        let ns = self.instant_to_ns(now);
        self.reset_at_ns(ns);
    }

    #[cfg(feature = "std-fs")]
    pub fn ready(&mut self) -> bool {
        self.ready_at(std::time::Instant::now())
    }

    #[cfg(feature = "std-fs")]
    pub fn ready_at(&mut self, now: std::time::Instant) -> bool {
        let ns = self.instant_to_ns(now);
        self.ready_at_ns(ns)
    }

    #[cfg(feature = "std-fs")]
    pub fn spend(&mut self) {
        self.spend_at(std::time::Instant::now());
    }

    #[cfg(feature = "std-fs")]
    pub fn spend_at(&mut self, now: std::time::Instant) {
        let ns = self.instant_to_ns(now);
        self.spend_at_ns(ns);
    }
}
