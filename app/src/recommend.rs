//! Runs the macOS `cranvr-host --benchmark-settings` subprocess and delegates scoring and
//! preset selection to the shared `cranvr-host-core::recommend` engine.

use crate::backend::{Headset, Model, Stats};
pub use cranvr_host_core::recommend::{
    choose, parse_benchmark_output, BenchmarkReport, LinkSnapshot, RecommendState as State,
};
#[cfg(test)]
pub use cranvr_host_core::recommend::{
    Preset, ProfileScore, Recommendation, RecommendedSettings,
};
use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
    thread,
};

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn store() -> &'static Mutex<State> {
    STATE.get_or_init(|| Mutex::new(State::Idle))
}

/// Captures the active headset capabilities and recent stats from `model`.
pub fn link_snapshot(model: &Model) -> LinkSnapshot {
    let Some(headset) = &model.headset else {
        return LinkSnapshot::default();
    };
    from_parts(headset, model.stats.as_ref())
}

fn from_parts(headset: &Headset, stats: Option<&Stats>) -> LinkSnapshot {
    let eye = (headset.eye.0 > 0 && headset.eye.1 > 0).then_some(headset.eye);
    let stream_fps = (headset.fps > 0.0).then_some(headset.fps);
    LinkSnapshot {
        connected: true,
        path: headset.path,
        link_kbps: headset.link_kbps,
        supports_eac: headset.supports_eac,
        supports_foveation: headset.supports_foveation,
        refresh_rates: headset.refresh_rates.clone(),
        eye,
        stream_fps,
        rtt_ms: stats.and_then(|s| s.rtt_ms),
        network_ms: stats.and_then(|s| s.network_ms),
        decode_ms: stats.and_then(|s| s.decode_ms),
        loss_pct: stats.and_then(|s| s.loss_pct),
        sent_mbps: stats.filter(|s| s.sent_mbps > 0.0).map(|s| s.sent_mbps),
        mbps_active: stats.filter(|s| s.mbps > 0).map(|s| s.mbps),
        mbps_set: stats.filter(|s| s.mbps_set > 0).map(|s| s.mbps_set),
    }
}

/// Returns the current test state for the window and VR console.
pub fn view() -> State {
    store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Starts a background hardware benchmark using `cranvr-host --benchmark-settings`.
/// Ignores duplicate requests while a test is already running.
pub fn start(link: LinkSnapshot) {
    {
        let mut guard = store()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*guard, State::Running) {
            return;
        }
        *guard = State::Running;
    }
    thread::Builder::new()
        .name("cranvr-benchmark".into())
        .spawn(move || {
            let next = match run_host_benchmark(link.benchmark_eye()) {
                Ok(report) => State::Ready(choose(&report, &link)),
                Err(err) => State::Failed(err),
            };
            *store()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
        })
        .ok();
}

fn run_host_benchmark(eye: (u32, u32)) -> Result<BenchmarkReport, String> {
    let host = crate::backend::host_binary()?;
    let mut child = Command::new(host)
        .args(["--benchmark-settings", &format!("{}x{}", eye.0, eye.1)])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Could not start the benchmark: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or("Could not read benchmark output.")?;
    let mut lines = String::new();
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        lines.push_str(&line);
        lines.push('\n');
    }
    let _ = child
        .wait()
        .map_err(|e| format!("Could not wait for the benchmark: {e}"))?;
    parse_benchmark_output(&lines)
}

#[cfg(test)]
use crate::backend::{Settings, StreamPath};
#[cfg(test)]
use cranvr_common::{codec::StreamCodec, foveation::FoveationLevel};

#[cfg(test)]
#[path = "tests/recommend.rs"]
mod tests;
