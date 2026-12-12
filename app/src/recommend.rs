//! Measures this Mac's Metal composer, EAC encoder, and VideoToolbox HEVC encoder alongside the
//! active headset link, then recommends stream settings that the user can apply with one press.

use crate::backend::{Headset, Model, Settings, Stats, StreamPath};
use cranvr_common::{codec::StreamCodec, foveation::FoveationLevel};
use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
    thread,
};

/// Minimum wired USB link speed in kbps required for 11-bit direct GPU EAC streaming
/// (matches `cranvr_proto::eac::MIN_USB3_KBPS`).
pub const MIN_USB3_KBPS: u32 = 2_000_000;

/// Default benchmark eye dimensions when no headset is connected (Quest 3 recommended eye size).
const DEFAULT_BENCH_EYE: (u32, u32) = (1680, 1760);

/// Measured compose, encode, and sustained throughput metrics for one candidate stream profile.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProfileScore {
    pub id: String,
    pub codec: String,
    pub foveation: String,
    pub eye_width: u32,
    pub eye_height: u32,
    pub encoded_width: u32,
    pub encoded_height: u32,
    pub ten_bit: bool,
    pub slices: u8,
    pub render_ms: f64,
    pub gpu_ms: f64,
    pub encode_ms: f64,
    pub encode_p95_ms: f64,
    pub max_fps: f64,
    pub avg_kb: f64,
}

/// Complete Mac processor and encoder benchmark report emitted by `cranvr-host --benchmark-settings`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub gpu: String,
    pub profiles: Vec<ProfileScore>,
}

/// Snapshot of the headset connection and recent live stream timing taken when a test starts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkSnapshot {
    pub connected: bool,
    pub path: Option<StreamPath>,
    pub link_kbps: Option<u32>,
    pub supports_eac: bool,
    pub supports_foveation: bool,
    pub refresh_rates: Vec<u32>,
    pub eye: Option<(u32, u32)>,
    pub rtt_ms: Option<f64>,
    pub network_ms: Option<f64>,
    pub decode_ms: Option<f64>,
    pub loss_pct: Option<f64>,
    pub sent_mbps: Option<f64>,
    pub mbps_active: Option<u64>,
    pub mbps_set: Option<u64>,
}

impl LinkSnapshot {
    /// Captures the active headset capabilities and recent stats from `model`.
    pub fn from_model(model: &Model) -> Self {
        let Some(headset) = &model.headset else {
            return Self::default();
        };
        Self::from_parts(headset, model.stats.as_ref())
    }

    fn from_parts(headset: &Headset, stats: Option<&Stats>) -> Self {
        let eye = (headset.eye.0 > 0 && headset.eye.1 > 0).then_some(headset.eye);
        Self {
            connected: true,
            path: headset.path,
            link_kbps: headset.link_kbps,
            supports_eac: headset.supports_eac,
            supports_foveation: headset.supports_foveation,
            refresh_rates: headset.refresh_rates.clone(),
            eye,
            rtt_ms: stats.and_then(|s| s.rtt_ms),
            network_ms: stats.and_then(|s| s.network_ms),
            decode_ms: stats.and_then(|s| s.decode_ms),
            loss_pct: stats.and_then(|s| s.loss_pct),
            sent_mbps: stats.filter(|s| s.sent_mbps > 0.0).map(|s| s.sent_mbps),
            mbps_active: stats.filter(|s| s.mbps > 0).map(|s| s.mbps),
            mbps_set: stats.filter(|s| s.mbps_set > 0).map(|s| s.mbps_set),
        }
    }

    fn is_usb3_eac(&self) -> bool {
        self.connected
            && self.path == Some(StreamPath::Usb)
            && self.supports_eac
            && self.supports_foveation
            && self.link_kbps.is_some_and(|kbps| kbps >= MIN_USB3_KBPS)
    }

    fn benchmark_eye(&self) -> (u32, u32) {
        self.eye.unwrap_or(DEFAULT_BENCH_EYE)
    }
}

/// Stream settings suggested by the benchmark and link measurements.
#[derive(Clone, Debug, PartialEq)]
pub struct RecommendedSettings {
    pub fps: u32,
    pub stream_codec: StreamCodec,
    pub foveation_level: FoveationLevel,
    pub mbps: u32,
    pub ten_bit: bool,
    pub game_scale: f32,
}

impl RecommendedSettings {
    /// Returns true when every recommended field already matches `settings`.
    pub fn matches(&self, settings: &Settings) -> bool {
        settings.fps == self.fps
            && settings.stream_codec == self.stream_codec
            && settings.foveation_level == self.foveation_level
            && settings.mbps == self.mbps
            && settings.ten_bit == self.ten_bit
            && (settings.game_scale - self.game_scale).abs() < 0.01
    }

    /// Writes the recommended values into `settings` and returns true when anything changed.
    pub fn apply_to(&self, settings: &mut Settings) -> bool {
        if self.matches(settings) {
            return false;
        }
        settings.fps = self.fps;
        settings.stream_codec = self.stream_codec;
        settings.foveation_level = self.foveation_level;
        settings.mbps = self.mbps;
        settings.ten_bit = self.ten_bit;
        settings.game_scale = self.game_scale;
        true
    }
}

/// Complete recommendation displayed on the Stream page.
#[derive(Clone, Debug, PartialEq)]
pub struct Recommendation {
    pub settings: RecommendedSettings,
    /// Short one-line summary of the suggested settings.
    pub summary: String,
    /// Measured processor, encoder, and link numbers behind the recommendation.
    pub measurements: String,
}

/// Live state of the recommended-settings test for the window and VR console.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum State {
    #[default]
    Idle,
    Running,
    Ready(Recommendation),
    Failed(String),
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn store() -> &'static Mutex<State> {
    STATE.get_or_init(|| Mutex::new(State::Idle))
}

/// Returns the current test state for the window and VR console.
pub fn view() -> State {
    store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// Starts a background hardware benchmark using `cranvr-host --benchmark-settings`.
/// Ignores duplicate requests while a test is already running.
pub fn start(link: LinkSnapshot) {
    {
        let mut guard = store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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
            *store().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = next;
        })
        .ok();
}

/// Parses `@cranvr {"type":"benchmark",...}` output lines emitted by `cranvr-host --benchmark-settings`.
pub fn parse_benchmark_output(stdout: &str) -> Result<BenchmarkReport, String> {
    for line in stdout.lines() {
        let Some(json_text) = line.strip_prefix("@cranvr ") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(json_text) else {
            continue;
        };
        if value["type"].as_str() != Some("benchmark") {
            continue;
        }
        if value["ok"].as_bool() == Some(true) {
            return serde_json::from_value(value["report"].clone())
                .map_err(|e| format!("Could not read benchmark numbers: {e}"));
        }
        let message = value["message"].as_str().unwrap_or("The host benchmark failed.");
        return Err(message.to_string());
    }
    Err("The host returned no benchmark result.".into())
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
    let stdout = child.stdout.take().ok_or("Could not read benchmark output.")?;
    let mut lines = String::new();
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        lines.push_str(&line);
        lines.push('\n');
    }
    let _ = child.wait().map_err(|e| format!("Could not wait for the benchmark: {e}"))?;
    parse_benchmark_output(&lines)
}

fn find_profile<'a>(report: &'a BenchmarkReport, id: &str) -> Option<&'a ProfileScore> {
    report.profiles.iter().find(|p| p.id == id)
}

/// Returns true when `profile` sustains `hz` with enough GPU and encoder headroom for a game.
fn sustains(profile: &ProfileScore, hz: u32) -> bool {
    let frame_ms = 1000.0 / f64::from(hz);
    profile.max_fps >= f64::from(hz) * 1.45 && profile.encode_ms <= frame_ms * 0.60
}

/// Supported Stream refresh choices ordered from fastest to slowest, filtered by headset rates.
fn candidate_rates(link: &LinkSnapshot) -> Vec<u32> {
    const STREAM_RATES: [u32; 3] = [120, 90, 72];
    if !link.connected || link.refresh_rates.is_empty() {
        return STREAM_RATES.to_vec();
    }
    let filtered: Vec<u32> = STREAM_RATES
        .into_iter()
        .filter(|&hz| link.refresh_rates.iter().any(|&supported| supported.abs_diff(hz) <= 1))
        .collect();
    if filtered.is_empty() {
        vec![72]
    } else {
        filtered
    }
}

/// Chooses the HEVC bitrate cap from the active link type and live link measurements.
fn choose_mbps(link: &LinkSnapshot) -> u32 {
    if !link.connected {
        return 150;
    }
    match link.path {
        Some(StreamPath::Usb) => {
            if link.link_kbps.is_some_and(|kbps| kbps >= MIN_USB3_KBPS) {
                250
            } else if link.network_ms.is_some_and(|ms| ms > 3.5) {
                100
            } else {
                150
            }
        }
        Some(StreamPath::WiFi) => {
            let loss = link.loss_pct.unwrap_or(0.0);
            let rtt = link.rtt_ms;
            let net = link.network_ms;
            let throttled = match (link.mbps_active, link.mbps_set) {
                (Some(active), Some(set)) => active + 10 < set,
                _ => false,
            };
            if loss >= 1.0 || rtt.is_some_and(|v| v >= 15.0) || net.is_some_and(|v| v >= 8.0) {
                50
            } else if loss >= 0.2
                || rtt.is_some_and(|v| v >= 8.0)
                || net.is_some_and(|v| v >= 5.0)
                || (throttled && link.mbps_active.is_some_and(|active| active <= 110))
            {
                100
            } else if rtt.is_some_and(|v| v < 4.0) && net.is_some_and(|v| v < 3.0) && !throttled {
                200
            } else {
                150
            }
        }
        None => 150,
    }
}

/// Chooses game render scale from measured GPU compose and encoder headroom.
fn choose_game_scale(fps: u32, hevc_fast: Option<&ProfileScore>, eac_fast: Option<&ProfileScore>) -> f32 {
    let hevc_fps = hevc_fast.map_or(0.0, |p| p.max_fps);
    let eac_fps = eac_fast.map_or(0.0, |p| p.max_fps);
    if hevc_fps >= 350.0 && eac_fps >= 250.0 {
        if fps <= 90 { 1.0 } else { 0.85 }
    } else if hevc_fps >= 220.0 {
        0.7
    } else if hevc_fps >= 140.0 {
        0.6
    } else {
        0.5
    }
}

/// Chooses optimal stream settings from a hardware benchmark report and live link snapshot.
pub fn choose(report: &BenchmarkReport, link: &LinkSnapshot) -> Recommendation {
    let eac_high = find_profile(report, "eac_high");
    let hevc_high_8 = find_profile(report, "hevc_high_8");
    let hevc_high_10 = find_profile(report, "hevc_high_10");
    let hevc_off_8 = find_profile(report, "hevc_off_8");
    let hevc_off_10 = find_profile(report, "hevc_off_10");

    let foveation_level = if link.connected && !link.supports_foveation {
        FoveationLevel::Off
    } else {
        FoveationLevel::High
    };

    let usb3_eac = link.is_usb3_eac();
    let rates = candidate_rates(link);

    // Pick the fastest refresh rate the primary codec sustains with game headroom.
    let primary_hevc = if foveation_level == FoveationLevel::Off { hevc_off_8 } else { hevc_high_8 };
    let primary_profile = if usb3_eac {
        eac_high.or(primary_hevc)
    } else {
        primary_hevc.or(eac_high)
    };
    let fps = rates
        .iter()
        .copied()
        .find(|&hz| primary_profile.is_some_and(|p| sustains(p, hz)))
        .unwrap_or_else(|| *rates.last().unwrap_or(&72));

    let eac_fits = usb3_eac && eac_high.is_some_and(|p| sustains(p, fps));
    let stream_codec = if usb3_eac && !eac_fits && primary_hevc.is_some_and(|p| sustains(p, fps)) {
        StreamCodec::Hevc
    } else {
        StreamCodec::Auto
    };

    let (hevc_8, hevc_10) = if foveation_level == FoveationLevel::Off {
        (hevc_off_8, hevc_off_10)
    } else {
        (hevc_high_8, hevc_high_10)
    };
    let frame_ms = 1000.0 / f64::from(fps);
    let ten_bit = match (hevc_8, hevc_10) {
        (Some(p8), Some(p10)) => sustains(p10, fps) && (p10.encode_ms <= p8.encode_ms + 1.5 || p10.encode_ms <= frame_ms * 0.50),
        (None, Some(p10)) => sustains(p10, fps),
        _ => false,
    };

    let chosen_hevc = if ten_bit { hevc_10.or(hevc_8) } else { hevc_8.or(hevc_10) };
    let mbps = choose_mbps(link);
    let game_scale = choose_game_scale(fps, chosen_hevc, eac_high);

    let settings = RecommendedSettings {
        fps,
        stream_codec,
        foveation_level,
        mbps,
        ten_bit,
        game_scale,
    };

    let codec_desc = if eac_fits {
        "Auto (Direct GPU on USB 3)".to_string()
    } else if stream_codec == StreamCodec::Hevc {
        format!("HEVC {} Mbps {}", mbps, if ten_bit { "10-bit" } else { "8-bit" })
    } else {
        format!("Auto (HEVC {} Mbps {})", mbps, if ten_bit { "10-bit" } else { "8-bit" })
    };
    let fov_label = match foveation_level {
        FoveationLevel::Off => "Foveation off",
        FoveationLevel::Low => "Low foveation",
        FoveationLevel::Medium => "Medium foveation",
        FoveationLevel::High => "High foveation",
    };
    let summary = format!(
        "{fps} Hz · {codec_desc} · {fov_label} · {:.0}% game size",
        game_scale * 100.0
    );

    let mut notes = Vec::new();
    let gpu_name = if report.gpu.is_empty() { "This Mac" } else { report.gpu.as_str() };
    let mut perf_parts = Vec::new();
    if let Some(p) = eac_high {
        perf_parts.push(format!("Direct GPU {:.0} fps ({:.1} ms pack)", p.max_fps, p.encode_ms));
    }
    if let Some(p) = hevc_high_10.or(hevc_high_8) {
        let depth = if p.ten_bit { "10-bit" } else { "8-bit" };
        perf_parts.push(format!("HEVC High {depth} {:.0} fps ({:.1} ms)", p.max_fps, p.encode_ms));
    }
    if !perf_parts.is_empty() {
        notes.push(format!("{gpu_name}: {}.", perf_parts.join(" · ")));
    }
    if let Some(off) = hevc_off_10.or(hevc_off_8) {
        if off.max_fps >= f64::from(fps) * 1.15 {
            notes.push(format!(
                "Full {} px without foveation runs at {:.0} fps ({:.1} ms encode) if you prefer Foveation off.",
                off.eye_width, off.max_fps, off.encode_ms
            ));
        }
    }
    notes.push(describe_link(link));

    Recommendation {
        settings,
        summary,
        measurements: notes.join(" "),
    }
}

fn describe_link(link: &LinkSnapshot) -> String {
    if !link.connected {
        return "No headset was connected during the test. Connect the headset and test again to measure USB or Wi-Fi speed.".into();
    }
    let mut parts = Vec::new();
    match link.path {
        Some(StreamPath::Usb) => match link.link_kbps {
            Some(kbps) if kbps >= MIN_USB3_KBPS => {
                parts.push(format!("USB 3 link at {:.1} Gbps", f64::from(kbps) / 1_000_000.0));
            }
            Some(kbps) => {
                parts.push(format!("USB link at {:.0} Mbps (below 2 Gbps for Direct GPU)", f64::from(kbps) / 1_000.0));
            }
            None => parts.push("USB link".into()),
        },
        Some(StreamPath::WiFi) => parts.push("Wi-Fi link".into()),
        None => parts.push("Headset connected".into()),
    }
    if let Some(rtt) = link.rtt_ms {
        parts.push(format!("RTT {rtt:.1} ms"));
    }
    if let Some(net) = link.network_ms {
        parts.push(format!("network {net:.1} ms"));
    }
    if let Some(loss) = link.loss_pct {
        if link.path == Some(StreamPath::WiFi) || loss > 0.0 {
            parts.push(format!("loss {loss:.1}%"));
        }
    }
    format!("Link: {}.", parts.join(", "))
}

#[cfg(test)]
#[path = "tests/recommend.rs"]
mod tests;
