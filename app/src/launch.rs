//! Re-exports the canonical launch options, engines, and Wine helpers from `cranvr-host-core`.

pub use cranvr_host_core::launch::*;

#[cfg(test)]
use std::fs;

#[cfg(test)]
#[path = "tests/launch.rs"]
mod tests;
