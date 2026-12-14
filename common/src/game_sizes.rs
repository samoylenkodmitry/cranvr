//! Per-game render sizes shared by `cranvr-host` and `cranvr-app`.
//!
//! `game-sizes.txt` (next to `runtime-control.txt`) holds one `<share> <program>` line per game.
//! Both BasaltVR's OpenXR runtime (patch 0002) and cranvr's SteamVR driver read it once when a
//! game starts and scale the recommended view size by `<share>` (`0.3..=1.0`, last line wins).
//!
//! Automatic scaling writes slow games into `game-sizes.txt` and remembers the share and frame
//! rate before the last step in `game-rates.txt` (`<share> <fps> <program>`). When a smaller size
//! fails to speed a game up by at least 5%, the host steps it back and keeps it there so a
//! CPU-bound or self-capped game does not lose pixels for nothing (issue #155).
//!
//! Games with a user-chosen per-game render size are listed (one `<program>` per line) in
//! `game-sizes-locked.txt`. Automatic scaling skips locked games, and forgetting learned sizes
//! leaves locked games intact.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// The smallest share automatic scaling sets.
pub const FLOOR: f32 = 0.4;
/// Minimum share accepted by the OpenXR runtime and SteamVR driver.
pub const MIN_SHARE: f32 = 0.3;
/// Maximum share accepted by the OpenXR runtime and SteamVR driver in `game-sizes.txt`.
pub const MAX_SHARE: f32 = 1.0;
/// Maximum global or per-game render scale relative to the headset's recommended eye size.
/// `1.25` reaches the Quest 3's physical 2064-wide panel (`2064x2162`) under foveated HEVC.
pub const MAX_GAME_SCALE: f32 = 1.25;
/// Stats windows (5 s each) required before automatic scaling decides on a run (5 minutes).
pub const MIN_WINDOWS: usize = 60;
/// A window below this share of the headset's rate counts as slow.
const SLOW: f64 = 0.95;

const SIZES_FILE: &str = "game-sizes.txt";
const RATES_FILE: &str = "game-rates.txt";
const LOCKED_FILE: &str = "game-sizes-locked.txt";

/// One entry in `game-sizes.txt`.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// Windows executable path of the game.
    pub program: String,
    /// Share of the host's configured game render size (`0.3..=1.0`).
    pub share: f32,
}

impl Entry {
    /// The executable's file name (the segment after the last backslash).
    pub fn name(&self) -> &str {
        self.program.rsplit('\\').next().unwrap_or(&self.program)
    }
}

/// The frame rates of one game run, one for each stats window after initial loading.
#[derive(Default)]
pub struct Run {
    rate: f64,
    windows: Vec<f64>,
}

impl Run {
    /// Adds a stats window in which the game made `fps` while the headset showed `rate`. A new
    /// rate starts the run again so every window counts against the rate it ran at.
    pub fn push(&mut self, fps: f64, rate: f64) {
        if rate != self.rate {
            self.windows.clear();
            self.rate = rate;
        }
        self.windows.push(fps);
    }
}

/// What automatic scaling decided at the end of a run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Verdict {
    /// The run had too few windows for a decision.
    Short { windows: usize },
    /// The game has a user-pinned render size, so automatic scaling skipped it.
    Locked,
    /// The game keeps its share: its median window held the rate, or another step would not help.
    Keeps { fps: f64, windows: usize },
    /// The game's share changes for its next start.
    Step(Step),
}

/// A change of a game's share for its next start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// The game stayed below the headset's rate: a smaller share.
    Smaller { old: f32, new: f32 },
    /// A smaller share did not raise the game's frame rate: return to the share before that step.
    Back { old: f32, new: f32, fps: f64 },
}

/// Reads and updates `game-sizes.txt`, `game-rates.txt` and `game-sizes-locked.txt` in one folder.
pub struct Sizes {
    sizes: PathBuf,
    rates: PathBuf,
    locked: PathBuf,
}

impl Sizes {
    /// Opens the per-game size files inside `dir` (the host's config/control directory).
    pub fn new(dir: &Path) -> Self {
        Self {
            sizes: dir.join(SIZES_FILE),
            rates: dir.join(RATES_FILE),
            locked: dir.join(LOCKED_FILE),
        }
    }

    /// The game's share of the configured view size: `1.0` without an entry.
    pub fn share(&self, program: &str) -> f32 {
        parse_size_entries(&self.sizes)
            .into_iter()
            .rev()
            .find(|entry| entry.program.eq_ignore_ascii_case(program))
            .map_or(1.0, |entry| entry.share)
    }

    /// Whether `program` has a user-locked manual render size.
    pub fn is_locked(&self, program: &str) -> bool {
        lines(&self.locked).iter().any(|line| line.trim().eq_ignore_ascii_case(program))
    }

    /// All auto-learned entries in `game-sizes.txt` (excluding manually locked games), deduplicated
    /// case-insensitively with the last line winning (matching the runtime's reader).
    pub fn learned(&self) -> Vec<Entry> {
        let locked = lines(&self.locked);
        let mut out: Vec<Entry> = Vec::new();
        for entry in parse_size_entries(&self.sizes) {
            if locked.iter().any(|l| l.trim().eq_ignore_ascii_case(&entry.program)) {
                continue;
            }
            if let Some(existing) = out.iter_mut().find(|e| e.program.eq_ignore_ascii_case(&entry.program)) {
                *existing = entry;
            } else {
                out.push(entry);
            }
        }
        out
    }

    /// Syncs manually pinned per-game shares from app settings while preserving all auto-learned
    /// entries for unpinned games. Programs that were previously locked and are no longer in
    /// `pinned` are removed from all three files so they return to fresh `Auto` (`100%`).
    pub fn sync_manual<'a>(&self, pinned: impl IntoIterator<Item = (&'a str, f32)>) -> io::Result<()> {
        let pinned: Vec<(&str, f32)> = pinned
            .into_iter()
            .map(|(program, share)| (program, share.clamp(MIN_SHARE, MAX_SHARE)))
            .collect();
        let prev_locked = lines(&self.locked);

        let is_pinned = |program: &str| pinned.iter().any(|(p, _)| p.eq_ignore_ascii_case(program));
        let was_locked = |program: &str| prev_locked.iter().any(|p| p.trim().eq_ignore_ascii_case(program));

        // Keep auto-learned lines (neither pinned now nor previously locked).
        let mut sizes_out: Vec<String> = lines(&self.sizes)
            .into_iter()
            .filter(|line| {
                line.split_once(' ')
                    .is_some_and(|(_, program)| !is_pinned(program) && !was_locked(program))
            })
            .collect();
        for (program, share) in &pinned {
            sizes_out.push(format!("{share:.3} {program}"));
        }
        write_or_remove(&self.sizes, &sizes_out)?;

        // Drop rate history for any pinned or newly-unlocked program.
        let rates_out: Vec<String> = lines(&self.rates)
            .into_iter()
            .filter(|line| {
                rate_program(line).is_some_and(|program| !is_pinned(program) && !was_locked(program))
            })
            .collect();
        write_or_remove(&self.rates, &rates_out)?;

        let locked_out: Vec<String> = pinned.into_iter().map(|(program, _)| program.to_string()).collect();
        write_or_remove(&self.locked, &locked_out)
    }

    /// Forgets the auto-learned render size and rate history for one game. Locked games are left
    /// untouched.
    pub fn forget(&self, program: &str) -> io::Result<()> {
        if self.is_locked(program) {
            return Ok(());
        }
        remove_program(&self.sizes, program)?;
        remove_program(&self.rates, program)
    }

    /// Forgets all auto-learned render sizes and rate histories while keeping manually locked
    /// per-game entries intact.
    pub fn forget_all_learned(&self) -> io::Result<()> {
        let locked = lines(&self.locked);
        let is_locked = |program: &str| locked.iter().any(|l| l.trim().eq_ignore_ascii_case(program));
        let kept_sizes: Vec<String> = lines(&self.sizes)
            .into_iter()
            .filter(|line| line.split_once(' ').is_some_and(|(_, program)| is_locked(program)))
            .collect();
        write_or_remove(&self.sizes, &kept_sizes)?;
        write_or_remove(&self.rates, &[])
    }

    /// Decides at the end of a run of `program` whether its next start gets another share.
    pub fn learn(&self, program: &str, run: &Run) -> io::Result<Verdict> {
        if self.is_locked(program) {
            return Ok(Verdict::Locked);
        }
        let windows = run.windows.len();
        if windows < MIN_WINDOWS {
            return Ok(Verdict::Short { windows });
        }
        let mut sorted = run.windows.clone();
        sorted.sort_by(f64::total_cmp);
        let fps = sorted[windows / 2];
        let share = self.share(program);
        let Some(step) = next_share(share, fps, run.rate, self.before(program)) else {
            return Ok(Verdict::Keeps { fps, windows });
        };
        match step {
            Step::Smaller { old, new } => {
                replace(&self.sizes, program, &format!("{new:.3} {program}"))?;
                replace(&self.rates, program, &format!("{old:.3} {fps:.1} {program}"))?;
            }
            Step::Back { new, .. } => {
                // Keep a 1.000 line alongside game-rates.txt so the app lists it and forgetting
                // clears both files together.
                replace(&self.sizes, program, &format!("{new:.3} {program}"))?;
            }
        }
        Ok(Verdict::Step(step))
    }

    fn before(&self, program: &str) -> Option<(f32, f64)> {
        lines(&self.rates)
            .into_iter()
            .filter_map(|line| {
                let mut fields = line.splitn(3, ' ');
                let (share, fps, rest) = (fields.next()?, fields.next()?, fields.next()?);
                rest.eq_ignore_ascii_case(program)
                    .then(|| Some((share.parse().ok()?, fps.parse().ok()?)))
                    .flatten()
            })
            .next_back()
    }
}

fn next_share(share: f32, fps: f64, rate: f64, before: Option<(f32, f64)>) -> Option<Step> {
    if fps >= SLOW * rate {
        return None;
    }
    if let Some((old_share, old_fps)) = before {
        if (old_share - share).abs() <= 0.001 {
            return None;
        }
        if old_share > share + 0.001 && fps < old_fps * 1.05 {
            return Some(Step::Back { old: share, new: old_share, fps });
        }
    }
    if share <= FLOOR + 0.001 {
        return None;
    }
    let step = (fps / rate * 0.9).sqrt().clamp(0.7, 0.95) as f32;
    Some(Step::Smaller { old: share, new: (share * step).max(FLOOR) })
}

fn parse_size_entries(path: &Path) -> Vec<Entry> {
    lines(path)
        .into_iter()
        .filter_map(|line| {
            let (share, program) = line.split_once(' ')?;
            let share: f32 = share.parse().ok()?;
            (MIN_SHARE..=MAX_SHARE).contains(&share).then(|| Entry {
                program: program.to_string(),
                share,
            })
        })
        .collect()
}

fn rate_program(line: &str) -> Option<&str> {
    let mut fields = line.splitn(3, ' ');
    let _ = (fields.next()?, fields.next()?);
    fields.next()
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .map(|text| text.lines().filter(|l| !l.is_empty()).map(str::to_string).collect())
        .unwrap_or_default()
}

fn write_or_remove(path: &Path, rows: &[String]) -> io::Result<()> {
    if rows.is_empty() {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    } else {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, rows.join("\n") + "\n")
    }
}

fn remove_program(path: &Path, program: &str) -> io::Result<()> {
    let kept: Vec<String> = lines(path)
        .into_iter()
        .filter(|l| !l.split_once(' ').is_some_and(|(_, rest)| ends_with_program(rest, program)))
        .collect();
    write_or_remove(path, &kept)
}

fn replace(path: &Path, program: &str, line: &str) -> io::Result<()> {
    let mut kept: Vec<String> = lines(path)
        .into_iter()
        .filter(|l| !l.split_once(' ').is_some_and(|(_, rest)| ends_with_program(rest, program)))
        .collect();
    kept.push(line.to_string());
    write_or_remove(path, &kept)
}

fn ends_with_program(rest: &str, program: &str) -> bool {
    rest.eq_ignore_ascii_case(program)
        || rest.split_once(' ').is_some_and(|(_, p)| p.eq_ignore_ascii_case(program))
}

#[cfg(test)]
#[path = "tests/game_sizes.rs"]
mod tests;
