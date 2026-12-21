//! Long-Term Reference (LTR) frame tracker for packet-loss recovery, shared via `cranvr-host-core`.
#[allow(unused_imports)]
pub use cranvr_host_core::ltr::{eye_stream_ltr_mode, LtrTracker, Recovery, LTR_MAX_PIXELS};

#[cfg(test)]
use std::time::{Duration, Instant};

#[cfg(test)]
#[path = "tests/ltr.rs"]
mod tests;
