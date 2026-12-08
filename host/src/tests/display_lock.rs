use super::*;

const MS: f64 = 1e6;
const PERIOD: Nanos = 8_333_333;

fn lock_with_grid() -> DisplayLock {
    let mut lock = DisplayLock::new(PERIOD);
    lock.on_tracking(1_000_000_000);
    lock
}

#[test]
fn percentile_and_grid_work() {
    let window: VecDeque<f64> = (1..=10).map(f64::from).collect();
    assert_eq!(percentile(&window, 0.9), Some(9.0));
    assert_eq!(percentile(&window, 1.0), Some(10.0));
    assert_eq!(percentile(&VecDeque::new(), 0.9), None);
    assert_eq!(grid_at_or_after(100, 10.0, 100), 100);
    assert_eq!(grid_at_or_after(100, 10.0, 101), 110);
    assert_eq!(grid_at_or_after(100, 10.0, 130), 130);
    // The grid goes back from its origin: the origin is the newest display time and can lie ahead
    assert_eq!(grid_at_or_after(100, 10.0, 90), 90);
    assert_eq!(grid_at_or_after(100, 10.0, 81), 90);
    assert_eq!(grid_at_or_after(100, 10.0, 3), 10);
}

#[test]
fn the_planner_waits_for_the_grid() {
    let mut lock = DisplayLock::new(PERIOD);
    assert!(!lock.ready() && lock.plan(5).is_none());
    // A sample without a display time says nothing about the grid
    lock.on_tracking(0);
    assert!(!lock.ready());
    assert!(lock_with_grid().ready());
}

#[test]
fn the_start_is_the_target_minus_the_lead_and_the_need() {
    let lock = lock_with_grid();
    let now = 1_100_000_000;
    let plan = lock.plan(now).unwrap();
    // The first target is the first grid point that a frame started now can make
    let (need, lead) = (lock.need() as u64, lock.lead() as u64);
    // The first target is feasible for the median need, which is the need without the margin
    let median = (FIRST_NEED_MS * MS) as u64;
    assert!(plan.target >= now + median + lead && plan.target < now + median + lead + PERIOD);
    assert!((plan.target - 1_000_000_000) % PERIOD < 2, "the target lies on the grid");
    assert_eq!(plan.start, plan.target - need - lead);
}

#[test]
fn successive_frames_take_successive_points() {
    let mut lock = lock_with_grid();
    let first = lock.plan(1_100_000_000).unwrap();
    lock.commit(first.target, 0);
    // The next frame, planned right after the first, takes the next point and waits for it
    let second = lock.plan(first.start + 5 * MS as u64).unwrap();
    assert!((second.target - first.target).abs_diff(PERIOD) < 3);
    assert!(second.start > first.start);
    // A planner that is late for the next point takes a later one
    let late = lock.plan(first.target + 50 * MS as u64).unwrap();
    assert!(late.target > second.target);
}

#[test]
fn the_period_follows_the_display_times_of_the_samples() {
    let mut lock = DisplayLock::new(PERIOD);
    let mut t = 5_000_000_000u64;
    for _ in 0..600 {
        lock.on_tracking(t);
        t += 8_300_000;
    }
    assert!(lock.period().abs_diff(8_300_000) < 20_000, "{}", lock.period());
    // A sample that is not newer changes nothing
    lock.on_tracking(t - 100_000_000);
    assert_eq!(lock.origin, Some(t - 8_300_000));
}

fn report(sample: Nanos, target: Nanos, display: Nanos) -> Report {
    Report {
        sample,
        decode_end: target - 25 * MS as u64,
        picked: display - 17 * MS as u64,
        display_time: display,
        network_ns: None,
        decode_ns: None,
    }
}

#[test]
fn a_miss_raises_the_margin_and_hits_lower_it_slowly() {
    let mut lock = lock_with_grid();
    let before = lock.margin_ms;
    lock.sent(1, 2_000_000_000, 1_900_000_000);
    // Shown one point after its target
    lock.on_report(&report(1, 2_000_000_000, 2_000_000_000 + PERIOD));
    assert!(lock.margin_ms > before);
    let raised = lock.margin_ms;
    for sample in 2..40 {
        lock.sent(sample, 2_000_000_000, 1_900_000_000);
        lock.on_report(&report(sample, 2_000_000_000, 2_000_000_000));
    }
    assert!(lock.margin_ms < raised && lock.margin_ms >= MIN_MARGIN_MS);
    let stats = lock.take_stats();
    assert_eq!((stats.late, stats.on_time, stats.replaced, stats.early), (1, 38, 0, 0));
}

#[test]
fn a_frame_without_a_report_counts_as_a_miss() {
    let mut lock = lock_with_grid();
    let before = lock.margin_ms;
    lock.sent(1, 2_000_000_000, 1_900_000_000);
    lock.sent(2, 2_000_000_000 + PERIOD, 1_908_000_000);
    // Frame 1 never gets a report. Frame 2 is shown.
    lock.on_report(&report(2, 2_000_000_000 + PERIOD, 2_000_000_000 + PERIOD));
    let stats = lock.take_stats();
    assert_eq!((stats.replaced, stats.on_time), (1, 1));
    assert!(lock.margin_ms > before - HIT_STEP_MS, "the miss counts");
    // A report for a frame that the planner does not know changes nothing
    lock.on_report(&report(99, 2_000_000_000, 2_000_000_000));
    assert_eq!(lock.take_stats().frames(), 0);
}

#[test]
fn a_frame_shown_a_point_early_lowers_the_margin() {
    let mut lock = lock_with_grid();
    let before = lock.margin_ms;
    lock.sent(1, 2_000_000_000, 1_900_000_000);
    lock.on_report(&report(1, 2_000_000_000, 2_000_000_000 - PERIOD));
    assert!(lock.margin_ms < before);
    assert_eq!(lock.take_stats().early, 1);
}

#[test]
fn a_frame_without_a_plan_teaches_the_lead_and_nothing_else() {
    let mut lock = lock_with_grid();
    // Before any report the lead is two periods
    assert_eq!(lock.lead() as Nanos, 2 * PERIOD);
    let (need, margin) = (lock.need(), lock.margin_ms);
    for sample in 1..20 {
        lock.sent_unplanned(sample, 2_000_000_000, 0);
        // Shown one point late, with a lead of 17 ms
        lock.on_report(&report(sample, 2_000_000_000, 2_000_000_000 + PERIOD));
    }
    assert_eq!(lock.lead() as Nanos, 17 * MS as u64);
    assert_eq!((lock.need(), lock.margin_ms), (need, margin), "a game's frames leave the planner's need and margin alone");
    assert_eq!(lock.take_stats().late, 19);
}

#[test]
fn frames_without_a_plan_take_successive_points_and_the_first_point_after_the_lead() {
    let mut lock = DisplayLock::new(PERIOD);
    assert_eq!(lock.point_for(1_100_000_000), None, "no grid yet");
    lock.on_tracking(1_000_000_000);
    let lead = lock.lead() as Nanos;
    // A frame that is ready at 1.1 s takes the first point at or after 1.1 s plus the lead
    let first = lock.point_for(1_100_000_000).unwrap();
    assert!(first >= 1_100_000_000 + lead && first < 1_100_000_000 + lead + PERIOD, "{first}");
    assert!((first - 1_000_000_000) % PERIOD < 2, "the target lies on the grid");
    // A second frame that is ready a millisecond later would take the same point: it takes the next
    let second = lock.point_for(1_101_000_000).unwrap();
    assert!(second.abs_diff(first + PERIOD) < 2, "{first} {second}");
    // A third one would take the point after, but no frame goes more than one point past the first
    // point that it could make: the backlog stays short, and the queue replaces the older frame
    let third = lock.point_for(1_101_500_000).unwrap();
    assert!(third.abs_diff(second) < 2, "{second} {third}");
    // A frame that is ready much later takes its own first point
    let late = lock.point_for(1_300_000_000).unwrap();
    assert!(late >= 1_300_000_000 + lead && late < 1_300_000_000 + lead + PERIOD);
}

/// A small generator, so that the simulation repeats.
struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    /// A number in `-spread..spread`
    fn jitter(&mut self, spread: f64) -> f64 {
        (self.unit() * 2.0 - 1.0) * spread
    }
}

struct Outcome {
    /// Slots that showed a frame newer than the one before
    new_frames: usize,
    /// Slots in all
    slots: usize,
    /// Frames that showed at their own target
    on_target: usize,
    /// Frames that the headset replaced
    replaced: usize,
}

/// A headset with a display grid and a pick `lead` before each point. A host whose frames take
/// `pipeline` ms from the start to the end of the decode with `jitter` ms of spread. The headset
/// takes the newest frame that is ready at the pick. With `locked` the host follows the planner.
/// Otherwise it starts a frame as each tracking sample arrives, as the host did before.
#[test]
fn a_frame_loop_that_starts_late_takes_each_point_once() {
    // A loaded Mac, as measured on 18 November 2026: the needs spread from 19 to 35 ms and the
    // misses raised the margin to a period, so the need with the margin lies 14 ms above the
    // median need. Each plan's start then lies in the past, and the frame loop starts the frame
    // as soon as the encoder takes one, every 5 ms.
    let mut lock = lock_with_grid();
    lock.need = (0..WINDOW).map(|i| (19.0 + 16.0 * i as f64 / (WINDOW - 1) as f64) * MS).collect();
    lock.margin_ms = PERIOD as f64 / MS;
    let begin = 1_100_000_000;
    let mut now = begin;
    let mut targets = Vec::new();
    while now < begin + 1_000_000_000 {
        let plan = lock.plan(now).unwrap();
        lock.commit(plan.target, 0);
        targets.push(plan.target);
        now = plan.start.max(now) + 5 * MS as u64;
    }
    assert!(targets.windows(2).all(|pair| pair[1] > pair[0]), "a point was taken twice");
    // One second holds 120 points; the first frames may reach a few points ahead
    assert!(targets.len() <= 125, "{} frames in a second", targets.len());
    assert!(targets.len() >= 115, "{} frames in a second", targets.len());
}

fn simulate(locked: bool, pipeline_ms: f64, jitter_ms: f64, seed: u64) -> Outcome {
    let (lead, ahead) = (17.0 * MS, 18.0 * MS);
    let d0 = 10_000_000_000u64;
    let slot_time = |j: usize| d0 + (j as f64 * PERIOD as f64) as u64;
    let pick = |j: usize, rng: &mut Rng| slot_time(j) - (lead + rng.jitter(0.4 * MS)) as u64;
    let slots = 2400;
    let mut rng = Rng(seed);
    let mut lock = DisplayLock::new(PERIOD);
    // A tracking sample at each slot, `ahead` before its display time
    let mut next_sample = 0usize;
    let mut next_slot = 0usize;
    let mut frames: Vec<(Nanos, Nanos, Nanos)> = Vec::new(); // arrival, target, id
    let mut consumed = 0usize;
    let mut last_shown: Option<Nanos> = None;
    let mut out = Outcome { new_frames: 0, slots: 0, on_target: 0, replaced: 0 };
    let mut host_free = 0u64;
    let mut id = 0u64;
    let mut picks: Vec<u64> = (0..slots).map(|j| pick(j, &mut rng)).collect();
    picks.push(u64::MAX);
    while next_slot < slots {
        // The host's next frame: its start time
        let sample_at = |k: usize| slot_time(k) - ahead as u64;
        let (start, target) = if locked {
            let now = host_free.max(sample_at(next_sample.max(1) - 1));
            while next_sample < slots && sample_at(next_sample) <= now {
                lock.on_tracking(slot_time(next_sample));
                next_sample += 1;
            }
            match lock.plan(now) {
                Some(plan) => (plan.start.max(now), plan.target),
                None => {
                    host_free = sample_at(next_sample) + 1;
                    continue;
                }
            }
        } else {
            let k = next_sample;
            next_sample += 1;
            let start = host_free.max(sample_at(k) + MS as u64);
            (start, slot_time(k + 2))
        };
        // The headset's side up to this start: picks and the reports that came back
        id += 1;
        let arrival = start + ((pipeline_ms + rng.jitter(jitter_ms)) * MS) as u64;
        if locked {
            lock.commit(target, 0);
            lock.sent(id, target, start.min(target));
        }
        frames.push((arrival, target, id));
        host_free = start + (5.0 * MS) as u64;
        // Settle the slots whose pick lies before the next start by taking the frames that arrived
        while next_slot < slots && picks[next_slot] + (2.0 * MS) as u64 <= host_free {
            let u = picks[next_slot];
            let ready: Vec<usize> = (consumed..frames.len()).filter(|&i| frames[i].0 <= u).collect();
            let shown = ready.last().copied();
            if let Some(i) = shown {
                for &r in &ready {
                    if r != i {
                        out.replaced += 1;
                    }
                }
                consumed = consumed.max(i + 1);
                if next_slot >= 200 {
                    if last_shown != Some(frames[i].2) {
                        out.new_frames += 1;
                    }
                    if frames[i].1.abs_diff(slot_time(next_slot)) < PERIOD / 2 {
                        out.on_target += 1;
                    }
                }
                last_shown = Some(frames[i].2);
                if locked {
                    lock.on_report(&Report {
                        sample: frames[i].2,
                        decode_end: frames[i].0,
                        picked: u,
                        display_time: slot_time(next_slot),
                        network_ns: None,
                        decode_ns: None,
                    });
                }
            }
            if next_slot >= 200 {
                out.slots += 1;
            }
            next_slot += 1;
        }
    }
    out
}

#[test]
fn the_lock_shows_a_new_frame_at_nearly_every_point() {
    for seed in [1, 2, 3] {
        let locked = simulate(true, 13.0, 2.0, seed);
        let share = |n: usize| n as f64 / locked.slots as f64;
        assert!(share(locked.new_frames) > 0.95, "seed {seed}: {} of {} new", locked.new_frames, locked.slots);
        assert!(share(locked.on_target) > 0.85, "seed {seed}: {} of {} on target", locked.on_target, locked.slots);
    }
}

#[test]
fn without_the_lock_a_frame_at_the_edge_of_the_pick_is_replaced_or_repeated() {
    // The frame arrives about when the pick of its second point falls: this is the case of the
    // Quest, where 78 to 88 of 120 frames showed
    let unlocked = simulate(false, 16.9, 1.5, 1);
    let share = unlocked.new_frames as f64 / unlocked.slots as f64;
    assert!(share < 0.9, "{share}");
    assert!(unlocked.replaced > 100);
    let locked = simulate(true, 16.9, 1.5, 1);
    assert!(locked.new_frames as f64 / locked.slots as f64 > 0.95);
}

#[test]
fn the_lock_copes_with_a_jittery_pipeline() {
    // Spread of 4 ms around 14 ms: the margin has to rise
    let locked = simulate(true, 14.0, 4.0, 7);
    assert!(locked.new_frames as f64 / locked.slots as f64 > 0.9, "{} of {}", locked.new_frames, locked.slots);
}

#[test]
fn a_pose_that_comes_within_a_period_before_the_start_starts_the_frame() {
    let lock = lock_with_grid();
    let now = 5_000_000_000;
    let ms = MS as u64;
    // The next pose is due a period after this one. A start that lies sooner than that, less the
    // guard, comes before the next pose.
    assert!(lock.starts_early(now, now + ms));
    assert!(lock.starts_early(now, now + 7 * ms));
    // A start further away leaves time for the next pose, which the frame renders for
    assert!(!lock.starts_early(now, now + 8 * ms));
    assert!(!lock.starts_early(now, now + PERIOD));
    // A start that has passed is not early
    assert!(!lock.starts_early(now, now));
    assert!(!lock.starts_early(now, now - ms));
}

/// The poses reach the host one per period, 14 ms before their display times, each late or early by
/// up to 0.3 ms. The frame loop starts a planned frame at the arrival of the first pose for which
/// `starts_early` holds, or at the planned start. The pose that it renders for is the newest one at
/// the start. It must never be an older one than the planned start would take.
#[test]
fn starting_at_the_arrival_renders_for_the_pose_that_the_planned_start_would_take() {
    let mut rng = Rng(7);
    let display = |k: u64| 10_000_000_000 + k * PERIOD;
    let arrivals: Vec<Nanos> = (0..2000).map(|k| (display(k) as f64 - 14.0 * MS + rng.jitter(0.3 * MS)) as Nanos).collect();
    let lock = lock_with_grid();
    let (mut early_starts, mut gained) = (0, 0.0);
    for _ in 0..1000 {
        // A planned start at any point of the period
        let start = arrivals[500] + (rng.unit() * PERIOD as f64) as u64;
        let by_timer = arrivals.iter().rposition(|&a| a <= start).unwrap();
        let early = arrivals.iter().position(|&a| a < start && lock.starts_early(a, start));
        if let Some(early) = early {
            assert_eq!(early, by_timer, "the frame renders for pose {early} and not for {by_timer}");
            early_starts += 1;
            gained += (start - arrivals[early]) as f64 / MS;
        }
    }
    // Most plans start early: those that lie within the guard of the next pose do not
    assert!(early_starts > 900, "{early_starts}");
    // The frames gain half a period on average
    let mean = gained / early_starts as f64;
    assert!(mean > 3.5 && mean < 4.5, "{mean}");
}

#[test]
fn a_frame_does_not_start_early_when_it_would_wait_in_the_headsets_queue_beyond_the_cap() {
    let mut lock = lock_with_grid();
    let now = 5_000_000_000;
    // A loaded Mac: one frame in ten is quick, the others need 30 ms. The planned need is at its cap.
    lock.need = (0..WINDOW).map(|i| if i % 10 == 0 { 11.0 * MS } else { 30.0 * MS }).collect();
    let cap = 11.0 * MS + NEED_CAP_PERIODS * PERIOD as f64;
    assert!((lock.need() - cap).abs() < MS, "{} {}", lock.need(), cap);
    assert!(!lock.starts_early(now, now + MS as u64), "a start a millisecond ahead leaves the cap");
    assert!(lock.starts_early(now, now + 100_000));
    // With a rested need the whole period fits under the cap
    lock.need = (0..WINDOW).map(|_| 13.0 * MS).collect();
    assert!(lock.starts_early(now, now + 7 * MS as u64));
}

// The bitrate's control counts the frames that a report finds older and unreported as replaced. A
// headset that showed no stream while the host sent 32 frames replaces 31 of them at its first
// report, which the control must not read as misses of the link (bitrate.rs, SILENT_TICKS).
#[test]
fn the_first_report_after_a_silence_counts_the_frames_before_it_as_replaced() {
    let period = 8_333_333;
    let mut lock = DisplayLock::new(period);
    lock.on_tracking(1_000_000_000);
    for i in 0..32u64 {
        lock.sent_unplanned(i + 1, 1_000_000_000 + i * period, 0);
    }
    let newest = 1_000_000_000 + 31 * period;
    lock.on_report(&Report {
        sample: 32,
        decode_end: newest - 20_000_000,
        picked: newest - 16_000_000,
        display_time: newest,
        network_ns: None,
        decode_ns: None,
    });
    assert_eq!(lock.take_counts(), Counts { frames: 32, late: 0, replaced: 31 });
    assert_eq!(lock.take_counts(), Counts::default());
}

#[test]
fn half_rate_cadence_halves_host_plan_cadence_and_returns_to_full_rate() {
    let mut lock = lock_with_grid();
    let double = PERIOD * 2;
    assert!(lock.on_pace_period(double));
    assert!(!lock.on_pace_period(double), "repeated same cadence does not reset");
    let first = lock.plan(1_100_000_000).unwrap();
    lock.commit(first.target, 0);
    let second = lock.plan(first.start + 5 * MS as u64).unwrap();
    assert!((second.target - first.target).abs_diff(double) < 3, "expected 2x period spacing");
    // Tracking samples arriving at 60 Hz keep the 2x period stable
    let mut t = 1_000_000_000 + double;
    for _ in 0..40 {
        lock.on_tracking(t);
        t += double;
    }
    assert!(lock.period().abs_diff(double) < 20_000, "{}", lock.period());
    // Returning to full rate restores 120 Hz spacing immediately
    assert!(lock.on_pace_period(PERIOD));
    let full1 = lock.plan(t + 10_000_000).unwrap();
    lock.commit(full1.target, 0);
    let full2 = lock.plan(full1.start + 2 * MS as u64).unwrap();
    assert!((full2.target - full1.target).abs_diff(PERIOD) < 3, "expected 1x period spacing");
}

#[test]
fn cadence_switch_clears_stale_state_and_bounds_caps_to_nominal_period() {
    let mut lock = lock_with_grid();
    let double = PERIOD * 2;
    // Populate 120 Hz in-flight frames, lead samples, and raised margin before switching
    for s in 1..=10u64 {
        let target = 2_000_000_000 + s * PERIOD;
        lock.sent(s, target, target - 30 * MS as u64);
    }
    lock.on_report(&report(1, 2_000_000_000 + PERIOD, 2_000_000_000 + 2 * PERIOD));
    assert!(lock.margin_ms > FIRST_MARGIN_MS);

    assert!(lock.on_pace_period(double));
    assert_eq!(lock.margin_ms, FIRST_MARGIN_MS, "stale margin resets on cadence switch");

    // Stale 120 Hz frames must not count as replaced when the first 60 Hz frame reports back
    let t0 = 3_000_000_000;
    lock.sent(100, t0, t0 - 30 * MS as u64);
    lock.on_report(&Report {
        sample: 100,
        decode_end: t0 - 28 * MS as u64,
        picked: t0 - 26 * MS as u64,
        display_time: t0,
        network_ns: None,
        decode_ns: None,
    });
    let stats = lock.take_stats();
    assert_eq!(stats.replaced, 0, "stale 120 Hz frames must not cause false replacement misses");
    assert!((stats.lead_ms - 26.0).abs() < 0.01, "lead must reflect new cadence immediately, got {}", stats.lead_ms);

    // Repeated misses at 60 Hz must still cap margin at 1x nominal_period, not 2x doubled period
    for i in 0..200u64 {
        let sample = 200 + i;
        let target = t0 + (i + 1) * double;
        lock.sent(sample, target, target - 40 * MS as u64);
        lock.on_report(&Report {
            sample,
            decode_end: target - 10 * MS as u64,
            picked: target - 26 * MS as u64,
            display_time: target + double,
            network_ns: None,
            decode_ns: None,
        });
    }
    let nominal_ms = PERIOD as f64 / MS;
    assert!(lock.margin_ms <= nominal_ms + 0.01, "margin_ms {} exceeded nominal period {}", lock.margin_ms, nominal_ms);
}

#[test]
fn unplanned_frames_unwedge_after_a_slow_spike_without_breaking_boundary_jitter() {
    let mut lock = lock_with_grid();
    let double = PERIOD * 2;
    assert!(lock.on_pace_period(double));
    let lead = 26 * MS as u64;
    let origin = 1_000_000_000;
    // Teach 26 ms compositor lead
    lock.sent_unplanned(1, origin, 0);
    lock.on_report(&Report {
        sample: 1,
        decode_end: origin - 30 * MS as u64,
        picked: origin - lead,
        display_time: origin,
        network_ns: None,
        decode_ns: None,
    });
    lock.on_tracking(origin);

    // Frame 0 is slow: arrives 2 ms past slot 2's pick -> lands on slot 3
    let slot = |k: u64| origin + k * double;
    let t0 = lock.point_for(slot(2) - lead + 2 * MS as u64).unwrap();
    assert!(t0.abs_diff(slot(3)) < 100);

    // Next UNWEDGE_STREAK frames arrive cleanly 5 ms before their earliest pick (slot 3, 4, ...)
    // They stay buffered for UNWEDGE_STREAK - 1 frames, then unwedge back to earliest.
    let mut unwedged = None;
    for i in 0..UNWEDGE_STREAK {
        let k = 3 + u64::from(i);
        let ready = slot(k) - lead - 5 * MS as u64;
        let target = lock.point_for(ready).unwrap();
        if target.abs_diff(slot(k)) < 100 {
            unwedged = Some(i);
            break;
        }
    }
    assert_eq!(unwedged, Some(UNWEDGE_STREAK - 1), "expected unwedge after UNWEDGE_STREAK comfortable frames");

    // Subsequent normal frame stays directly on earliest with zero extra period delay
    let after = lock.point_for(slot(3 + u64::from(UNWEDGE_STREAK)) - lead - 5 * MS as u64).unwrap();
    assert!(after.abs_diff(slot(3 + u64::from(UNWEDGE_STREAK))) < 100);
}

#[test]
fn unplanned_point_for_uses_p75_lead_despite_isolated_spikes() {
    let mut lock = lock_with_grid();
    let origin = 1_000_000_000u64;
    // 53 normal frames at 21 ms compositor lead + 11 spike frames at 32 ms (p90 = 32 ms, p75 = 21 ms)
    for i in 0..64u64 {
        let sample = i + 1;
        let display = origin + (i + 1) * PERIOD;
        let lead = if i % 6 == 0 { 32 * MS as u64 } else { 21 * MS as u64 };
        lock.sent_unplanned(sample, display, display - lead - 3 * MS as u64);
        lock.on_report(&Report {
            sample,
            decode_end: display - lead - 3 * MS as u64,
            picked: display - lead,
            display_time: display,
            network_ns: Some(600_000),
            decode_ns: Some(4_200_000),
        });
    }
    assert!((lock.lead() / MS - 32.0).abs() < 0.5, "planned p90 lead stays at 32 ms");
    assert!((lock.unplanned_lead() / MS - 21.0).abs() < 0.5, "unplanned p75 lead ignores 15% spikes");

    // A game frame ready 4 ms before slot S's actual pick (21 ms lead) must target slot S,
    // not jump +8.33 ms to slot S+1 because of the 32 ms p90 spike.
    let slot_s = origin + 100 * PERIOD;
    let ready = slot_s - 21 * MS as u64 - 4 * MS as u64;
    let target = lock.point_for(ready).unwrap();
    assert!(target.abs_diff(slot_s) < 100, "expected slot_s {slot_s}, got {target} (delta {} ms)", (target as i64 - slot_s as i64) as f64 / MS);

    // When sustained Quest load raises compositor lead to 35 ms on >= 25% of frames, unplanned
    // lead adapts so frames do not suffer 25%+ late misses.
    for i in 64..128u64 {
        let sample = i + 1;
        let display = origin + (i + 1) * PERIOD;
        let lead = if i % 3 == 0 { 35 * MS as u64 } else { 21 * MS as u64 };
        lock.sent_unplanned(sample, display, display - lead - 3 * MS as u64);
        lock.on_report(&Report {
            sample,
            decode_end: display - lead - 3 * MS as u64,
            picked: display - lead,
            display_time: display,
            network_ns: Some(600_000),
            decode_ns: Some(4_200_000),
        });
    }
    assert!((lock.unplanned_lead() / MS - 35.0).abs() < 0.5, "unplanned p75 lead adapts under sustained 33% high-lead frames");
}

#[test]
fn unplanned_late_frames_only_blame_link_when_network_or_decode_is_slow() {
    let mut lock = lock_with_grid();
    let t = 2_000_000_000u64;

    // Case 1: Frame decoded before expected_ready (only Quest compositor lead spiked) -> honest
    // stats.late, but counts.late stays 0 so bitrate control does not slash a healthy USB link.
    lock.sent_unplanned(1, t, t - 22 * MS as u64);
    lock.on_report(&Report {
        sample: 1,
        decode_end: t - 23 * MS as u64,
        picked: t - 20 * MS as u64,
        display_time: t + PERIOD,
        network_ns: Some(600_000),
        decode_ns: Some(4_200_000),
    });

    // Case 2: Decoded slightly after expected_ready (e.g. Mac GPU slice-1 stagger), yet both
    // network (0.7 ms) and decode (4.5 ms) were healthy -> stats.late rises, counts.late stays 0.
    lock.sent_unplanned(2, t + PERIOD, t + PERIOD - 24 * MS as u64);
    lock.on_report(&Report {
        sample: 2,
        decode_end: t + PERIOD - 21 * MS as u64,
        picked: t + PERIOD - 18 * MS as u64,
        display_time: t + 2 * PERIOD,
        network_ns: Some(700_000),
        decode_ns: Some(4_500_000),
    });

    // Case 2b: Normal 120 Hz Quest hardware decode (7.2 ms, within one 8.33 ms period) on a healthy
    // USB link (1.1 ms) -> stats.late rises, counts.late stays 0.
    lock.sent_unplanned(20, t + 2 * PERIOD, t + 2 * PERIOD - 24 * MS as u64);
    lock.on_report(&Report {
        sample: 20,
        decode_end: t + 2 * PERIOD - 20 * MS as u64,
        picked: t + 2 * PERIOD - 17 * MS as u64,
        display_time: t + 3 * PERIOD,
        network_ns: Some(1_100_000),
        decode_ns: Some(7_200_000),
    });

    assert_eq!(lock.take_counts(), Counts { frames: 3, late: 0, replaced: 0 });
    assert_eq!(lock.take_stats().late, 3);

    // Case 3: Congested Wi-Fi network (6.5 ms) -> counts.late increments so bitrate control cuts.
    lock.sent_unplanned(3, t + 3 * PERIOD, t + 3 * PERIOD - 25 * MS as u64);
    lock.on_report(&Report {
        sample: 3,
        decode_end: t + 3 * PERIOD - 18 * MS as u64,
        picked: t + 3 * PERIOD - 16 * MS as u64,
        display_time: t + 4 * PERIOD,
        network_ns: Some(6_500_000),
        decode_ns: Some(4_200_000),
    });

    // Case 4: Overloaded decoder (8.5 ms, above one 8.33 ms period) -> counts.late increments.
    lock.sent_unplanned(4, t + 5 * PERIOD, t + 5 * PERIOD - 25 * MS as u64);
    lock.on_report(&Report {
        sample: 4,
        decode_end: t + 5 * PERIOD - 16 * MS as u64,
        picked: t + 5 * PERIOD - 14 * MS as u64,
        display_time: t + 6 * PERIOD,
        network_ns: Some(800_000),
        decode_ns: Some(8_500_000),
    });

    assert_eq!(lock.take_counts(), Counts { frames: 2, late: 2, replaced: 0 });
    assert_eq!(lock.take_stats().late, 2);
}

#[test]
fn clear_in_flight_prevents_stale_misses_and_skipped_points_after_unseen_gap() {
    let mut lock = lock_with_grid();
    let t = 2_000_000_000u64;
    let margin_before = lock.take_stats().margin_ms;
    // Queue 30 unshown planned frames sent before entering passthrough.
    for i in 1..=30u64 {
        let target = t + i * PERIOD;
        lock.commit(target, 0);
        lock.sent(i, target, target - 16 * MS as u64);
    }
    // Resume 100 s later after the headset leaves unseen passthrough.
    lock.clear_in_flight();
    let resumed_target = t + 12_000 * PERIOD;
    lock.commit(resumed_target, 0);
    lock.sent(999, resumed_target, resumed_target - 16 * MS as u64);
    lock.on_report(&report(999, resumed_target - 8 * MS as u64, resumed_target));
    let stats = lock.take_stats();
    assert_eq!(stats.skipped_points, 0);
    assert_eq!(stats.replaced, 0);
    assert_eq!(stats.on_time, 1);
    assert!(stats.margin_ms <= margin_before, "margin stayed low: {} vs {margin_before}", stats.margin_ms);
    assert_eq!(lock.take_counts(), Counts { frames: 1, late: 0, replaced: 0 });
}

#[test]
fn point_for_earliest_resets_unwedge_streak_when_headroom_is_tight() {
    let mut lock = lock_with_grid();
    let origin = 1_000_000_000u64;
    let slot = |k: u64| origin + k * PERIOD;
    // Slow frame lands on slot 3 instead of slot 2.
    let t0 = lock.point_for_earliest(slot(2) + 2 * MS as u64).unwrap();
    assert!(t0.abs_diff(slot(3)) < 100);

    // Tight headroom (0.5 ms < UNWEDGE_HEADROOM_MS) stays buffered one slot ahead.
    for i in 0..(UNWEDGE_STREAK * 2) {
        let k = 3 + u64::from(i);
        let target = lock.point_for_earliest(slot(k) - (0.5 * MS) as u64).unwrap();
        assert!(target.abs_diff(slot(k + 1)) < 100, "frame {i} unwedged without enough headroom");
    }

    // Comfortable headroom (1.2 ms >= UNWEDGE_HEADROOM_MS) unwedges on the UNWEDGE_STREAK-th frame.
    let base = 3 + u64::from(UNWEDGE_STREAK * 2);
    for i in 0..UNWEDGE_STREAK {
        let k = base + u64::from(i);
        let target = lock.point_for_earliest(slot(k) - (1.2 * MS) as u64).unwrap();
        let expected = if i + 1 == UNWEDGE_STREAK { slot(k) } else { slot(k + 1) };
        assert!(target.abs_diff(expected) < 100, "frame {i}: got {target}, want {expected}");
    }
}

#[test]
fn early_frame_replacement_does_not_charge_bitrate_control() {
    let mut lock = lock_with_grid();
    let origin = 1_000_000_000u64;
    let slot = |k: u64| origin + k * PERIOD;
    // Two frames target slots 2 and 3; frame 2 finishes early and shows at slot 2 instead of 3.
    lock.sent(100, slot(2), origin);
    lock.sent(200, slot(3), origin + PERIOD);
    lock.on_report(&Report {
        sample: 200,
        decode_end: slot(2) - 18 * MS as u64,
        picked: slot(2) - 15 * MS as u64,
        display_time: slot(2),
        network_ns: Some(MS as u64),
        decode_ns: Some(4 * MS as u64),
    });
    assert_eq!(lock.take_counts(), Counts { frames: 2, late: 0, replaced: 0 });
    let stats = lock.take_stats();
    assert_eq!(stats.early, 1);
    assert_eq!(stats.replaced, 1);
}
