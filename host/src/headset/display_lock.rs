//! The display lock: the host's frame clock follows the headset's display.
//!
//! The headset shows a new frame at each point of a grid, `D + k * period`. Its compositor takes
//! decoded frames some time before that point (the *lead*, from the take to the display). The
//! streamed scene keeps up to three taken frames in a queue and shows the one whose target lies
//! closest to the display time. A frame that is ready before the take for its point shows at that
//! point. An early frame waits in the queue. A frame that comes after the take for its point is
//! late: the next frame is closer to the next point, so the late frame is skipped and its point
//! shows the picture of the point before. A host that renders at the arrival of each pose has a
//! fixed delay from pose to arrival. Jitter then moves frames across the take. With a newest frame
//! rule (the scene before the queue) a frame at the edge of the take replaced its neighbor.
//!
//! This module plans each frame instead:
//! - the target is the grid point at which the frame should show;
//! - the start is the target minus the lead and minus the time that the frame needs from its start
//!   to the end of its decode (render, encode, send, network and decode);
//! - the host renders for the pose that is valid at the target.
//!
//! A frame whose planned start lies less than a period ahead starts when the pose that it renders for
//! arrives (`starts_early`). The pose that is newest at the planned start is the same one, so the
//! frame shows the same picture and has more time before the take. The margin below then falls
//! until the misses return to their share, and the plans move later.
//!
//! The planner reads no clock and sends nothing. Its times are on the headset's clock, in
//! nanoseconds. The caller converts the host's clock with the clock sync.
//!
//! What the planner learns:
//! - the grid, from the display times that the headset puts in its tracking samples;
//! - the lead, from the compositor's reports: the display time minus the pick time. The planner
//!   uses a high percentile, because a pick that comes early is the case that costs a frame;
//! - the need of a frame, from the reports: the end of the decode minus the planned start. The
//!   planner uses a high percentile and an extra margin;
//! - the margin: it rises when a frame misses its target and falls slowly while frames hit.
//!
//! A report names a frame by its tracking sample. A frame that the headset replaced with a newer
//! one never gets a report. The planner counts each sent frame that is older than a reported frame
//! and has no report as a miss. Without that count the margin could not rise, because only the
//! frames that arrived in time would be measured.

use cranvr_proto::wire::Nanos;
use std::collections::VecDeque;

/// Samples that the percentiles use
const WINDOW: usize = 64;
/// The need of a frame before any report, in ms
const FIRST_NEED_MS: f64 = 16.0;
/// The margin before any report, in ms
const FIRST_MARGIN_MS: f64 = 1.5;
/// The margin falls and rises within these limits, in ms. The upper limit is a share of a period.
const MIN_MARGIN_MS: f64 = 0.3;
const MAX_MARGIN_PERIODS: f64 = 1.0;
/// A missed frame raises the margin by this much, in ms. A frame that hit lowers it by the
/// smaller step. The ratio sets the share of misses at which the margin rests: 0.005 / 0.205 is
/// about 2.4 percent. Small steps keep the margin near its rest: with a step of 0.4 ms each miss
/// moved the plan by more than the spread of the need.
const MISS_STEP_MS: f64 = 0.2;
const HIT_STEP_MS: f64 = 0.005;
/// A frame starts at the arrival of a pose when the next pose is not due before the planned start.
/// The next pose is due one period after this one. Its arrival jitters by about this much, in ms,
/// so a pose that arrives less than a period minus this guard before the start is the last one
/// before the start.
const EARLY_GUARD_MS: f64 = 0.5;
/// A frame shown a point early lowers the margin by this much, in ms. The client reports a frame
/// that the queue holds as on time, so this applies to a headset without a queue only.
const EARLY_STEP_MS: f64 = 0.1;
/// The planned need is at most the 10th percentile of the measured need plus this share of a
/// period. With a queue an early frame waits, so the cap guards against a need that a few slow
/// frames inflated. Without a queue (the scene before it) a cap of 0.9 kept a frame at the 10th
/// percentile from replacing its neighbor. Measured on a Quest 3 with the queue: the cap of 0.9 and
/// a margin limit of 0.7 periods gave 4 percent late frames. The limits of 2.5 and 1.0 gave 2.
const NEED_CAP_PERIODS: f64 = 2.5;
/// How far past the earliest point the next point may lie before a plan starts over at the
/// earliest one. The frame loop starts a frame once its planned start has passed, so the planned
/// point can lie up to the need minus the median need past the earliest point, which is at most
/// `NEED_CAP_PERIODS`, plus one period of rounding to the grid. A next point further out means
/// that the clock estimate jumped.
const MAX_AHEAD_PERIODS: f64 = NEED_CAP_PERIODS + 2.0;
/// The percentile of the lead and of the need for planned frames
const PERCENTILE: f64 = 0.9;
/// The percentile of compositor lead for unplanned (game) frames. Ignores isolated 10-20%
/// compositor spikes while adapting cleanly when sustained load raises lead across >= 25% of frames.
const UNPLANNED_LEAD_PERCENTILE: f64 = 0.75;
/// Frames that wait for their report. An older one is forgotten.
const IN_FLIGHT: usize = 32;
/// Consecutive unplanned frames delayed past an achievable earlier slot (with at least
/// `UNWEDGE_HEADROOM_MS` before that slot's pick) before `point_for` drops one queued slot
/// instead of staying permanently wedged one full period behind.
const UNWEDGE_STREAK: u32 = 6;
const UNWEDGE_HEADROOM_MS: f64 = 1.0;
/// Thresholds that separate link or decoder overload from compositor lead or Mac slice jitter
/// when blaming unplanned game frames in `counts.late` (the input to `bitrate::Control`).
/// A decoder that finishes within one display period keeps pace with the refresh rate.
const HEALTHY_LINK_NETWORK_SHARE: f64 = 0.25;
const HEALTHY_LINK_DECODE_SHARE: f64 = 1.0;

/// What the planner decides for the next frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    /// When the frame should start, on the headset's clock. It may lie in the past: the frame is
    /// due.
    pub start: Nanos,
    /// The display time that the frame aims for
    pub target: Nanos,
}

/// What the headset reported about a shown frame. All times are on the headset's clock.
#[derive(Clone, Copy, Debug)]
pub struct Report {
    pub sample: Nanos,
    pub decode_end: Nanos,
    pub picked: Nanos,
    pub display_time: Nanos,
    /// Per-frame network transit (`received - last_sent`) on the headset's clock, when known.
    pub network_ns: Option<Nanos>,
    /// Per-frame decode duration (`decode_end - received`), when known.
    pub decode_ns: Option<Nanos>,
}

/// How the frames fared since the last call of `take_stats`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    /// Frames that showed at their target
    pub on_time: u32,
    /// Frames that showed one or more points after it
    pub late: u32,
    /// Frames that showed before it
    pub early: u32,
    /// Frames that the headset replaced with a newer one, or that never came
    pub replaced: u32,
    /// Points of the grid that no frame took, because a frame was late for its plan
    pub skipped_points: u32,
    /// How late the frames started against their plans, on average and at most, in ms
    pub late_start_ms: f64,
    pub late_start_max_ms: f64,
    /// The need of a frame and the lead now, in ms
    pub need_ms: f64,
    pub lead_ms: f64,
    pub margin_ms: f64,
    /// The 10th and the 50th percentile of the measured time from a frame's start to the end of
    /// its decode, in ms
    pub need_p10_ms: f64,
    pub need_p50_ms: f64,
}

impl Stats {
    /// The frames that the headset showed or replaced
    pub fn frames(&self) -> u32 {
        self.on_time + self.late + self.early + self.replaced
    }
}

struct InFlight {
    sample: Nanos,
    target: Nanos,
    start: Nanos,
    /// Predicted `decode_end` on the headset's clock when `target` was chosen (0 for planned frames).
    expected_ready: Nanos,
    /// A plan started the frame. A frame without one (a game's frame) says nothing about the
    /// need of a planned frame or about the margin: it starts when the game finishes it.
    planned: bool,
}

pub struct DisplayLock {
    nominal_period: Nanos,
    /// Target cadence period: `nominal_period` at full refresh rate or `2 * nominal_period` if the
    /// headset runtime drops to half cadence.
    pace_period: Nanos,
    /// A display time from a tracking sample. `period` is the time between two
    origin: Option<Nanos>,
    period: f64,
    lead: VecDeque<f64>,
    need: VecDeque<f64>,
    margin_ms: f64,
    last_target: Nanos,
    wedge_streak: u32,
    in_flight: VecDeque<InFlight>,
    stats: Stats,
    /// The same counts for the bitrate's control, which reads them more often than the stats line
    counts: Counts,
    late_starts: (f64, u32),
}

/// The frames that the headset reported or replaced since the last call of `take_counts`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Every frame: early, on time, late or replaced
    pub frames: u32,
    pub late: u32,
    pub replaced: u32,
}

fn push(window: &mut VecDeque<f64>, value: f64) {
    if window.len() >= WINDOW {
        window.pop_front();
    }
    window.push_back(value);
}

/// The value at `share` of the sorted samples, or `None` for no samples.
fn percentile(window: &VecDeque<f64>, share: f64) -> Option<f64> {
    let n = window.len().min(WINDOW);
    if n == 0 {
        return None;
    }
    let mut sorted = [0.0f64; WINDOW];
    for (dst, &src) in sorted[..n].iter_mut().zip(window.iter()) {
        *dst = src;
    }
    sorted[..n].sort_by(f64::total_cmp);
    let index = ((n as f64 * share).ceil() as usize).clamp(1, n) - 1;
    Some(sorted[index])
}

/// The first point of the grid `origin + k * period` at or after `t`, for any whole `k`. The
/// origin is the newest display time that a sample gave. It lies ahead of `t` when the frame is
/// quick. The grid goes back from it.
fn grid_at_or_after(origin: Nanos, period: f64, t: Nanos) -> Nanos {
    if period < 1.0 {
        return t;
    }
    let steps = ((t as f64 - origin as f64) / period).ceil();
    (origin as f64 + steps * period).max(0.0) as Nanos
}

/// Whether a late unplanned (game) frame should blame the link in `counts.late` (`bitrate::Control`).
/// Frames that finished decoding by their predicted `expected_ready` missed only because the
/// headset's compositor lead jumped; frames whose network and decode times were both well below
/// one display period missed due to Mac-side slice stagger or pick jitter rather than link
/// congestion. Genuine slow network or slow decode always blames the link.
fn unplanned_link_late(report: &Report, expected_ready: Nanos, cap_period: f64) -> bool {
    if expected_ready != 0 && report.decode_end <= expected_ready {
        return false;
    }
    if cap_period >= 1.0 {
        if let (Some(network_ns), Some(decode_ns)) = (report.network_ns, report.decode_ns) {
            if (network_ns as f64) < cap_period * HEALTHY_LINK_NETWORK_SHARE
                && (decode_ns as f64) < cap_period * HEALTHY_LINK_DECODE_SHARE
            {
                return false;
            }
        }
    }
    true
}

impl DisplayLock {
    pub fn new(nominal_period: Nanos) -> Self {
        Self {
            nominal_period,
            pace_period: nominal_period,
            origin: None,
            period: nominal_period as f64,
            lead: VecDeque::new(),
            need: VecDeque::new(),
            margin_ms: FIRST_MARGIN_MS,
            last_target: 0,
            wedge_streak: 0,
            in_flight: VecDeque::new(),
            stats: Stats::default(),
            counts: Counts::default(),
            late_starts: (0.0, 0),
        }
    }

    /// Notes the effective app frame period reported by the headset (`next_display_time - display_time`).
    /// Accepts either full refresh cadence (`1x`) or half cadence (`2x`) so the host adapts cleanly
    /// if the headset runtime changes submission cadence.
    pub fn on_pace_period(&mut self, gap: Nanos) -> bool {
        let nominal = self.nominal_period as f64;
        if nominal < 1.0 || gap == 0 {
            return false;
        }
        let ratio = gap as f64 / nominal;
        let target = if (0.8..=1.2).contains(&ratio) {
            self.nominal_period
        } else if (1.6..=2.4).contains(&ratio) {
            self.nominal_period.saturating_mul(2)
        } else {
            return false;
        };
        if target != self.pace_period {
            self.pace_period = target;
            self.period = gap as f64;
            self.last_target = 0;
            self.wedge_streak = 0;
            self.in_flight.clear();
            self.lead.clear();
            self.margin_ms = FIRST_MARGIN_MS;
            return true;
        }
        false
    }

    /// Reference period for pipeline jitter caps: pipeline variance does not double when the
    /// headset halves its display submission cadence.
    fn cap_period(&self) -> f64 {
        if self.nominal_period > 0 { self.nominal_period as f64 } else { self.period }
    }

    /// Notes the display time of a tracking sample. Samples may arrive out of order: a sample that
    /// is not newer is ignored.
    pub fn on_tracking(&mut self, display_time: Nanos) {
        // A client that gives no display time leaves the grid unknown
        if display_time == 0 {
            return;
        }
        if let Some(origin) = self.origin {
            if display_time <= origin {
                return;
            }
            // The gap between two successive samples is one period, or a few when samples are lost
            let gap = (display_time - origin) as f64;
            let points = (gap / self.period).round();
            if (1.0..=4.0).contains(&points) {
                let one = gap / points;
                if (one - self.pace_period as f64).abs() < 0.2 * self.pace_period as f64 {
                    self.period += 0.02 * (one - self.period);
                }
            }
        }
        self.origin = Some(display_time);
    }

    /// Whether the planner knows the grid.
    #[cfg(test)]
    pub fn ready(&self) -> bool {
        self.origin.is_some()
    }

    /// The headset's live measured display cadence period, in ns (`1x` at full rate or `2x` at
    /// half cadence).
    pub fn pace_period(&self) -> Nanos {
        self.period.round().max(1.0) as Nanos
    }

    #[cfg(test)]
    pub fn period(&self) -> Nanos {
        self.period as Nanos
    }

    /// The time from a frame's start to the end of its decode that the planner counts on, in ns
    fn need(&self) -> f64 {
        let measured = percentile(&self.need, PERCENTILE).unwrap_or(FIRST_NEED_MS * 1e6);
        let planned = measured + self.margin_ms * 1e6;
        match percentile(&self.need, 0.1) {
            Some(fast) => planned.min(fast + NEED_CAP_PERIODS * self.cap_period()),
            None => planned,
        }
    }

    /// The time from the pick to the display that the planner counts on, in ns. Planned frames use
    /// the 90th percentile so they start early enough for early picks.
    fn lead(&self) -> f64 {
        percentile(&self.lead, PERCENTILE).unwrap_or(2.0 * self.period)
    }

    /// Pick-to-display lead for unplanned game frames, in ns. Uses the 75th percentile so
    /// isolated 10-20% compositor spikes do not stamp steady game frames one full display period
    /// late while still adapting when sustained load raises lead across a quarter of frames.
    fn unplanned_lead(&self) -> f64 {
        percentile(&self.lead, UNPLANNED_LEAD_PERCENTILE).unwrap_or(2.0 * self.period)
    }

    /// The planner's current estimate of compositor pick-to-display lead for unplanned game frames,
    /// in ns.
    pub fn lead_ns(&self) -> Nanos {
        self.unplanned_lead() as Nanos
    }

    /// The next frame's start and target, given the time `now` on the headset's clock. `None`
    /// while the grid is unknown.
    pub fn plan(&self, now: Nanos) -> Option<Plan> {
        let origin = self.origin?;
        let (need, lead) = (self.need(), self.lead());
        let period = self.period;
        // The earliest point at which a frame that starts now can show. The test uses the median
        // need, without the margin: a frame that starts a little after its plan still makes its
        // point. A test with the margin would send it to the point after.
        let median = percentile(&self.need, 0.5).unwrap_or(FIRST_NEED_MS * 1e6);
        let earliest = grid_at_or_after(origin, period, now + (median + lead) as Nanos);
        let target = if self.last_target == 0 {
            earliest
        } else {
            let next = self.last_target + period as Nanos;
            // Wait for the point after the last one. A frame that cannot make it takes a later
            // one. A frame never takes a point that a frame before it took: the headset's queue
            // would drop one of the two. On a loaded Mac the need with its margin lies more than
            // a period above the median need, so each start lies in the past when the plan is
            // made, and the frame loop starts frames as fast as the encoder takes them. A cap at
            // one point past the earliest gave those frames points that were taken already: the
            // host sent 150 to 200 frames a second to a headset that showed 120.
            if next > earliest + (MAX_AHEAD_PERIODS * period) as Nanos {
                earliest
            } else {
                next.max(earliest)
            }
        };
        let start = (target as f64 - need - lead).max(0.0) as Nanos;
        Some(Plan { start, target })
    }

    /// Whether a frame whose plan starts at `start` should start now, at `now`, the arrival of a
    /// pose. The frame renders for the newest pose at its start. The pose that came now is the
    /// newest one at the planned start when the next pose is not due before that start. Starting
    /// now gives the same picture and the frame more time before the headset's take.
    ///
    /// The time that the frame gains is time that it waits in the headset's queue, which holds
    /// three frames. A frame that waited there too long was replaced and counted as a miss, which
    /// raised the margin and made the next frames wait longer. So the gain may not take the need
    /// past the cap of `need`.
    pub fn starts_early(&self, now: Nanos, start: Nanos) -> bool {
        if !(start > now && ((start - now) as f64) < self.period - EARLY_GUARD_MS * 1e6) {
            return false;
        }
        match percentile(&self.need, 0.1) {
            Some(fast) => self.need() + (start - now) as f64 <= fast + NEED_CAP_PERIODS * self.cap_period(),
            None => true,
        }
    }

    /// The target for a frame that no plan started, such as a game's frame, which is ready for the
    /// headset's take at `ready` on the headset's clock (its arrival and decode included, the lead
    /// not). The target is the first point of the grid at or after `ready` plus the lead, and after
    /// the target of the frame before it, but no more than one point past the first. Frames that
    /// follow each other within one period then take successive points, and the headset's queue
    /// shows each of them. Two frames for one point would leave the first one out, and the point
    /// after it would show the picture before. `None` while the grid is unknown.
    pub fn point_for(&mut self, ready: Nanos) -> Option<Nanos> {
        let lead = self.unplanned_lead();
        self.point_for_earliest(ready.saturating_add(lead as Nanos))
    }

    /// Picks the target display grid point for an unplanned frame whose earliest display time is
    /// `earliest_display`. Successive frames take successive points unless `UNWEDGE_STREAK` frames
    /// clear an earlier point by at least `UNWEDGE_HEADROOM_MS`.
    pub fn point_for_earliest(&mut self, earliest_display: Nanos) -> Option<Nanos> {
        let origin = self.origin?;
        let period = self.period;
        let earliest = grid_at_or_after(origin, period, earliest_display);
        let next = self.last_target + period as Nanos;
        let target = if self.last_target != 0 && next > earliest {
            let headroom = earliest as f64 - earliest_display as f64;
            if headroom >= UNWEDGE_HEADROOM_MS * 1e6 {
                self.wedge_streak += 1;
            } else {
                self.wedge_streak = 0;
            }
            if self.wedge_streak >= UNWEDGE_STREAK {
                self.wedge_streak = 0;
                earliest
            } else {
                next.min(earliest + period as Nanos)
            }
        } else {
            self.wedge_streak = 0;
            earliest
        };
        self.last_target = target;
        Some(target)
    }

    /// The frame loop took the plan with this target, `late` nanoseconds after the planned start.
    /// The next plan takes a later point.
    pub fn commit(&mut self, target: Nanos, late: Nanos) {
        if self.last_target != 0 && target > self.last_target {
            let points = ((target - self.last_target) as f64 / self.period).round();
            if points > 1.0 {
                self.stats.skipped_points += points as u32 - 1;
            }
        }
        self.last_target = self.last_target.max(target);
        let late_ms = late as f64 / 1e6;
        self.late_starts.0 += late_ms;
        self.late_starts.1 += 1;
        self.stats.late_start_max_ms = self.stats.late_start_max_ms.max(late_ms);
    }

    /// Notes a frame that went out. `start` is the start that the plan gave, so a late wake counts
    /// as part of the frame's need.
    pub fn sent(&mut self, sample: Nanos, target: Nanos, start: Nanos) {
        if self.in_flight.len() >= IN_FLIGHT {
            self.in_flight.pop_front();
        }
        self.in_flight.push_back(InFlight { sample, target, start, expected_ready: 0, planned: true });
    }

    /// Notes a frame that no plan started, with the target and predicted `decode_end` (`expected_ready`)
    /// that the host computed when sending it. The headset's report of it teaches the lead and
    /// counts in the stats.
    pub fn sent_unplanned(&mut self, sample: Nanos, target: Nanos, expected_ready: Nanos) {
        if self.in_flight.len() >= IN_FLIGHT {
            self.in_flight.pop_front();
        }
        self.in_flight.push_back(InFlight { sample, target, start: 0, expected_ready, planned: false });
    }

    /// Notes what the headset did with a frame.
    pub fn on_report(&mut self, report: &Report) {
        let Some(at) = self.in_flight.iter().position(|f| f.sample == report.sample) else { return };
        let older = at;
        self.in_flight.drain(..older);
        let frame = self.in_flight.pop_front().expect("the frame is at the front now");
        if frame.planned {
            push(&mut self.need, report.decode_end.saturating_sub(frame.start) as f64);
        }
        push(&mut self.lead, report.display_time.saturating_sub(report.picked) as f64);
        let points = ((report.display_time as f64 - frame.target as f64) / self.period).round();
        // Frames that were sent before this one and have no report were replaced, or they never
        // came. If this frame showed at its target or later, the older ones were late for their
        // own points. The newer frame took their place. If this frame showed early, it was
        // ready at the pick of an older frame's point and replaced that frame. The fault is then
        // this frame's earliness.
        let adapt = frame.planned;
        self.counts.frames += older as u32 + 1;
        if points >= 0.0 {
            self.counts.replaced += older as u32;
        }
        for _ in 0..older {
            self.stats.replaced += 1;
            if points >= 0.0 && adapt {
                self.miss();
            }
        }
        if points == 0.0 {
            self.stats.on_time += 1;
            if adapt {
                self.margin_ms = (self.margin_ms - HIT_STEP_MS).max(MIN_MARGIN_MS);
            }
        } else if points > 0.0 {
            self.stats.late += 1;
            if adapt || unplanned_link_late(report, frame.expected_ready, self.cap_period()) {
                self.counts.late += 1;
            }
            if adapt {
                self.miss();
            }
        } else {
            self.stats.early += 1;
            if adapt {
                self.margin_ms = (self.margin_ms - EARLY_STEP_MS).max(MIN_MARGIN_MS);
            }
        }
    }

    fn miss(&mut self) {
        let most = MAX_MARGIN_PERIODS * self.cap_period() / 1e6;
        self.margin_ms = (self.margin_ms + MISS_STEP_MS).min(most);
    }

    /// Clears pending frames and `last_target` across an unseen or paused gap while keeping
    /// learned grid, lead, need and margin estimates intact.
    pub fn clear_in_flight(&mut self) {
        self.in_flight.clear();
        self.last_target = 0;
        self.wedge_streak = 0;
        self.counts = Counts::default();
    }

    /// The frames since the last call, for the bitrate's control.
    pub fn take_counts(&mut self) -> Counts {
        std::mem::take(&mut self.counts)
    }

    /// The counts since the last call, with the planner's present estimates.
    pub fn take_stats(&mut self) -> Stats {
        let mut stats = std::mem::take(&mut self.stats);
        stats.late_start_ms = self.late_starts.0 / f64::from(self.late_starts.1.max(1));
        self.late_starts = (0.0, 0);
        stats.need_ms = self.need() / 1e6;
        stats.lead_ms = self.lead() / 1e6;
        stats.margin_ms = self.margin_ms;
        stats.need_p10_ms = percentile(&self.need, 0.1).unwrap_or(0.0) / 1e6;
        stats.need_p50_ms = percentile(&self.need, 0.5).unwrap_or(0.0) / 1e6;
        stats
    }
}

#[cfg(test)]
#[path = "../tests/display_lock.rs"]
mod tests;
