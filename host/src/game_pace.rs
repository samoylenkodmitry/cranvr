//! Cadence pacing for game frames on the host, shared via `cranvr-host-core`.
pub use cranvr_host_core::game_pace::GamePacer;

#[cfg(test)]
use std::time::{Duration, Instant};

#[cfg(test)]
#[path = "tests/game_pace.rs"]
mod tests;
