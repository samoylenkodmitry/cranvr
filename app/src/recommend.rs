//! Measures this Mac's Metal composer, EAC encoder and VideoToolbox HEVC encoder alongside the
//! active headset link, then suggests two stream presets: Extra reaction and Extra clarity.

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

/// Measured compose, encode and sustained throughput metrics for one candidate stream profile.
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
    /// Active stream refresh rate while connected, used to account for concurrent host load.
    pub stream_fps: Option<f64>,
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
        let stream_fps = (headset.fps > 0.0).then_some(headset.fps);
        Self {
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

    /// Extra GPU/encoder rate already consumed by the live host stream while running in VR.
    fn concurrent_fps(&self) -> f64 {
        if self.connected {
            self.stream_fps.unwrap_or(90.0) * 0.85
        } else {
            0.0
        }
    }
}

/// Stream settings suggested by one recommendation preset.
#[derive(Clone, Debug, PartialEq)]
pub struct RecommendedSettings {
    pub fps: u32,
    pub stream_codec: StreamCodec,
    pub foveation_level: FoveationLevel,
    pub mbps: u32,
    pub ten_bit: bool,
    pub game_scale: f32,
    pub game_msaa_limit: u32,
}

/// What changed when applying a [`RecommendedSettings`] preset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub changed: bool,
    /// True when fps, codec or foveation changed (always requires a host restart).
    pub core_changed: bool,
    /// True when crossing the `100%` / `125%` panel-resolution boundary (requires a host restart
    /// to renegotiate stream eye size).
    pub stream_eye_changed: bool,
    /// True when HEVC-only settings (bitrate or 10-bit) changed.
    pub hevc_changed: bool,
    pub game_scale_changed: bool,
}

impl Applied {
    /// Whether the running host must restart to apply this change.
    pub fn needs_restart(self, eac_active: bool) -> bool {
        self.core_changed || self.stream_eye_changed || (!eac_active && self.hevc_changed)
    }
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
            && settings.game_msaa_limit == self.game_msaa_limit
    }

    /// Writes the recommended values into `settings` and reports which parts changed.
    pub fn apply_to(&self, settings: &mut Settings) -> Applied {
        if self.matches(settings) {
            return Applied::default();
        }
        let core_changed = settings.fps != self.fps
            || settings.stream_codec != self.stream_codec
            || settings.foveation_level != self.foveation_level;
        let stream_eye_changed = (settings.game_scale > 1.005) != (self.game_scale > 1.005);
        let hevc_changed = settings.mbps != self.mbps || settings.ten_bit != self.ten_bit;
        let game_scale_changed = (settings.game_scale - self.game_scale).abs() >= 0.01;
        settings.fps = self.fps;
        settings.stream_codec = self.stream_codec;
        settings.foveation_level = self.foveation_level;
        settings.mbps = self.mbps;
        settings.ten_bit = self.ten_bit;
        settings.game_scale = self.game_scale;
        settings.game_msaa_limit = self.game_msaa_limit;
        Applied { changed: true, core_changed, stream_eye_changed, hevc_changed, game_scale_changed }
    }
}

/// One selectable recommendation preset (`Extra reaction` or `Extra clarity`).
#[derive(Clone, Debug, PartialEq)]
pub struct Preset {
    pub key: &'static str,
    pub title: &'static str,
    pub settings: RecommendedSettings,
    pub summary: String,
}

/// Complete recommendation displayed on the Stream page.
#[derive(Clone, Debug, PartialEq)]
pub struct Recommendation {
    pub reaction: Preset,
    pub clarity: Preset,
    /// Measured processor, encoder and link numbers behind both presets.
    pub measurements: String,
}

impl Recommendation {
    /// Looks up a preset by its action subject key (`"reaction"` or `"clarity"`).
    pub fn preset(&self, key: &str) -> Option<&Preset> {
        match key {
            "reaction" => Some(&self.reaction),
            "clarity" => Some(&self.clarity),
            _ => None,
        }
    }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MacTier {
    Entry,
    Mid,
    Fast,
}

/// Returns true when `profile` sustains `hz` with enough GPU and encoder headroom for a game.
fn sustains(profile: &ProfileScore, hz: u32, concurrent_fps: f64) -> bool {
    let frame_ms = 1000.0 / f64::from(hz);
    (profile.max_fps + concurrent_fps) >= f64::from(hz) * 1.45 && profile.encode_ms <= frame_ms * 0.60
}

fn classify_mac(hevc: Option<&ProfileScore>, eac: Option<&ProfileScore>, concurrent_fps: f64) -> MacTier {
    let hevc_fps = hevc.map_or(0.0, |p| p.max_fps + concurrent_fps);
    let eac_fps = eac.map_or(0.0, |p| p.max_fps + concurrent_fps);
    if hevc_fps >= 340.0 && eac_fps >= 240.0 {
        MacTier::Fast
    } else if hevc_fps >= 210.0 {
        MacTier::Mid
    } else {
        MacTier::Entry
    }
}

/// Supported Stream refresh choices ordered from fastest to slowest, filtered by headset rates.
fn candidate_rates(link: &LinkSnapshot) -> Vec<u32> {
    const STREAM_RATES: [u32; 4] = [120, 90, 80, 72];
    if !link.connected || link.refresh_rates.is_empty() {
        return vec![120, 90, 72];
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

fn wifi_congested(link: &LinkSnapshot) -> bool {
    link.connected
        && link.path == Some(StreamPath::WiFi)
        && (link.loss_pct.is_some_and(|v| v >= 0.5)
            || link.rtt_ms.is_some_and(|v| v >= 10.0)
            || link.network_ms.is_some_and(|v| v >= 6.0))
}

/// Chooses the HEVC bitrate cap for either low-latency reaction or higher visual clarity.
fn choose_mbps(link: &LinkSnapshot, clarity: bool) -> u32 {
    if !link.connected {
        return if clarity { 200 } else { 150 };
    }
    match link.path {
        Some(StreamPath::Usb) => {
            if link.link_kbps.is_some_and(|kbps| kbps >= MIN_USB3_KBPS) {
                if clarity { 300 } else { 200 }
            } else if link.network_ms.is_some_and(|ms| ms > 3.5) {
                if clarity { 150 } else { 100 }
            } else if clarity {
                200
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
                if clarity { 100 } else { 50 }
            } else if loss >= 0.2
                || rtt.is_some_and(|v| v >= 8.0)
                || net.is_some_and(|v| v >= 5.0)
                || (throttled && link.mbps_active.is_some_and(|active| active <= 110))
            {
                if clarity { 150 } else { 100 }
            } else if rtt.is_some_and(|v| v < 4.0) && net.is_some_and(|v| v < 3.0) && !throttled {
                if clarity { 250 } else { 150 }
            } else if clarity {
                200
            } else {
                150
            }
        }
        None => if clarity { 200 } else { 150 },
    }
}

fn format_summary(settings: &RecommendedSettings, eac_active: bool) -> String {
    let codec_desc = if eac_active {
        "Direct GPU".to_string()
    } else {
        format!("HEVC {} Mbps {}", settings.mbps, if settings.ten_bit { "10-bit" } else { "8-bit" })
    };
    let fov_label = match settings.foveation_level {
        FoveationLevel::Off => "Foveation off",
        FoveationLevel::Low => "Light foveation",
        FoveationLevel::Medium => "Balanced foveation",
        FoveationLevel::High => "Strong foveation",
    };
    let msaa = if settings.game_msaa_limit == 0 {
        "Game MSAA"
    } else {
        "2x MSAA"
    };
    let scale_label = if settings.game_scale > 1.005 {
        format!("{:.0}% panel", settings.game_scale * 100.0)
    } else {
        format!("{:.0}% size", settings.game_scale * 100.0)
    };
    format!(
        "{} Hz · {codec_desc} · {fov_label} · {scale_label} · {msaa}",
        settings.fps,
    )
}

/// Chooses Extra reaction and Extra clarity presets from a hardware benchmark and live link snapshot.
pub fn choose(report: &BenchmarkReport, link: &LinkSnapshot) -> Recommendation {
    let eac_high = find_profile(report, "eac_high");
    let hevc_high_8 = find_profile(report, "hevc_high_8");
    let hevc_high_10 = find_profile(report, "hevc_high_10");
    let hevc_medium_10 = find_profile(report, "hevc_medium_10");
    let hevc_panel_medium_10 = find_profile(report, "hevc_panel_medium_10");
    let hevc_off_8 = find_profile(report, "hevc_off_8");
    let hevc_off_10 = find_profile(report, "hevc_off_10");

    let concurrent = link.concurrent_fps();
    let supports_foveation = !link.connected || link.supports_foveation;
    let reaction_foveation = if supports_foveation { FoveationLevel::High } else { FoveationLevel::Off };

    let usb3_eac = link.is_usb3_eac();
    let rates = candidate_rates(link);

    let (hevc_8, hevc_10) = if reaction_foveation == FoveationLevel::Off {
        (hevc_off_8, hevc_off_10)
    } else {
        (hevc_high_8, hevc_high_10)
    };
    let primary_profile = if usb3_eac {
        eac_high.or(hevc_8)
    } else {
        hevc_8.or(eac_high)
    };

    // Extra reaction: fastest sustainable refresh rate with lowest latency (Direct GPU EAC on USB 3).
    let reaction_fps = rates
        .iter()
        .copied()
        .find(|&hz| primary_profile.is_some_and(|p| sustains(p, hz, concurrent)))
        .unwrap_or_else(|| *rates.last().unwrap_or(&72));
    let reaction_eac_fits = usb3_eac && eac_high.is_some_and(|p| sustains(p, reaction_fps, concurrent));
    let reaction_codec = if usb3_eac && !reaction_eac_fits && hevc_8.is_some_and(|p| sustains(p, reaction_fps, concurrent)) {
        StreamCodec::Hevc
    } else {
        StreamCodec::Auto
    };
    let reaction_ten_bit = match (hevc_8, hevc_10) {
        (Some(p8), Some(p10)) => sustains(p10, reaction_fps, concurrent) && p10.encode_ms <= p8.encode_ms + 0.8,
        (None, Some(p10)) => sustains(p10, reaction_fps, concurrent),
        _ => false,
    };
    let tier = classify_mac(
        if reaction_ten_bit { hevc_10.or(hevc_8) } else { hevc_8.or(hevc_10) },
        eac_high,
        concurrent,
    );
    let reaction_scale = match tier {
        MacTier::Fast => 1.0,
        MacTier::Mid => 0.85,
        MacTier::Entry => {
            if hevc_8.is_some_and(|p| p.max_fps + concurrent >= 135.0) {
                0.7
            } else {
                0.6
            }
        }
    };
    let reaction_settings = RecommendedSettings {
        fps: reaction_fps,
        stream_codec: reaction_codec,
        foveation_level: reaction_foveation,
        mbps: choose_mbps(link, false),
        ten_bit: reaction_ten_bit,
        game_scale: reaction_scale,
        game_msaa_limit: 2,
    };

    // Extra clarity: full physical panel resolution (125%, 2064x2162 on Quest 3) with wider Medium
    // foveation and 10-bit HEVC when the Mac sustains it. On slower Macs step down refresh rate
    // or fall back to 100% / 85% so GPU headroom goes into sharper pixels instead of reprojection.
    let step_down_rate = |from: u32| -> u32 {
        rates.iter().copied().find(|&hz| hz < from).unwrap_or(from)
    };
    let clarity_fps = match tier {
        MacTier::Fast if !wifi_congested(link) => reaction_fps,
        MacTier::Fast => step_down_rate(reaction_fps),
        MacTier::Mid | MacTier::Entry => step_down_rate(reaction_fps),
    };
    let panel_probe = hevc_panel_medium_10.or(hevc_medium_10);
    let clarity_panel_hevc = supports_foveation
        && tier >= MacTier::Mid
        && panel_probe.is_some_and(|p| sustains(p, clarity_fps, concurrent));
    let clarity_frame_ms = 1000.0 / f64::from(clarity_fps);
    let clarity_foveation = if clarity_panel_hevc {
        FoveationLevel::Medium
    } else {
        reaction_foveation
    };
    let clarity_eac_fits = !clarity_panel_hevc
        && usb3_eac
        && eac_high.is_some_and(|p| sustains(p, clarity_fps, concurrent));
    let clarity_codec = if clarity_panel_hevc
        || (usb3_eac && !clarity_eac_fits && hevc_8.is_some_and(|p| sustains(p, clarity_fps, concurrent)))
    {
        StreamCodec::Hevc
    } else {
        StreamCodec::Auto
    };
    let clarity_ten_bit = if clarity_panel_hevc {
        true
    } else {
        match (hevc_8, hevc_10) {
            (Some(p8), Some(p10)) => {
                sustains(p10, clarity_fps, concurrent)
                    && (p10.encode_ms <= p8.encode_ms + 1.5 || p10.encode_ms <= clarity_frame_ms * 0.55)
            }
            (None, Some(p10)) => sustains(p10, clarity_fps, concurrent),
            _ => false,
        }
    };
    let clarity_scale = if clarity_panel_hevc {
        cranvr_common::game_sizes::MAX_GAME_SCALE
    } else {
        match tier {
            MacTier::Fast | MacTier::Mid => 1.0,
            MacTier::Entry => {
                if hevc_8.is_some_and(|p| p.max_fps + concurrent >= 135.0) {
                    0.85
                } else {
                    0.7
                }
            }
        }
    };
    let clarity_settings = RecommendedSettings {
        fps: clarity_fps,
        stream_codec: clarity_codec,
        foveation_level: clarity_foveation,
        mbps: choose_mbps(link, true),
        ten_bit: clarity_ten_bit,
        game_scale: clarity_scale,
        game_msaa_limit: 2,
    };

    let reaction = Preset {
        key: "reaction",
        title: "Extra reaction",
        summary: format_summary(&reaction_settings, reaction_eac_fits),
        settings: reaction_settings,
    };
    let clarity = Preset {
        key: "clarity",
        title: "Extra clarity",
        summary: format_summary(&clarity_settings, clarity_eac_fits),
        settings: clarity_settings,
    };

    let mut notes = Vec::new();
    let gpu_name = if report.gpu.is_empty() { "This Mac" } else { report.gpu.as_str() };
    let mut perf_parts = Vec::new();
    if let Some(p) = eac_high {
        perf_parts.push(format!("Direct GPU {:.0} fps ({:.1} ms)", p.max_fps, p.encode_ms));
    }
    if let Some(p) = hevc_high_10.or(hevc_high_8) {
        let depth = if p.ten_bit { "10-bit" } else { "8-bit" };
        perf_parts.push(format!("HEVC Strong {depth} {:.0} fps ({:.1} ms)", p.max_fps, p.encode_ms));
    }
    if !perf_parts.is_empty() {
        notes.push(format!("{gpu_name}: {}.", perf_parts.join(" · ")));
    }
    if let Some(off) = hevc_off_10.or(hevc_off_8) {
        if off.max_fps + concurrent >= f64::from(clarity_fps) * 1.15 {
            notes.push(format!(
                "Full {} px with foveation off runs at {:.0} fps ({:.1} ms encode).",
                off.eye_width, off.max_fps, off.encode_ms
            ));
        }
    }
    notes.push(describe_link(link));

    Recommendation {
        reaction,
        clarity,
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
                parts.push(format!("USB 3 at {:.1} Gbps", f64::from(kbps) / 1_000_000.0));
            }
            Some(kbps) => {
                parts.push(format!("USB at {:.0} Mbps (below 2 Gbps for Direct GPU)", f64::from(kbps) / 1_000.0));
            }
            None => parts.push("USB".into()),
        },
        Some(StreamPath::WiFi) => parts.push("Wi-Fi".into()),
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
