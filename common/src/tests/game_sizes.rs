use super::*;

const GAME: &str = r"C:\Program Files (x86)\Steam\steamapps\common\Some Game\Game.exe";
const OTHER: &str = r"C:\Games\Other\Other.exe";

const LOADING: [f64; 17] =
    [95.8, 98.1, 99.0, 99.0, 95.6, 93.0, 76.2, 47.2, 98.4, 99.0, 62.2, 97.9, 98.9, 97.2, 97.8, 91.3, 96.4];
const PLAY: [f64; 12] = [119.9, 119.4, 119.8, 115.3, 118.8, 118.0, 119.4, 119.1, 118.2, 118.6, 120.0, 119.2];

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cranvr-sizes-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(windows: impl IntoIterator<Item = f64>) -> Run {
    let mut run = Run::default();
    for fps in windows {
        run.push(fps, 120.0);
    }
    run
}

fn after_loading(rates: &[f64]) -> Run {
    run(LOADING.iter().copied().chain(rates.iter().copied().cycle()).take(MIN_WINDOWS))
}

fn smaller(verdict: Verdict) -> (f32, f32) {
    match verdict {
        Verdict::Step(Step::Smaller { old, new }) => (old, new),
        other => panic!("expected a smaller share, got {other:?}"),
    }
}

fn back(verdict: Verdict) -> (f32, f32) {
    match verdict {
        Verdict::Step(Step::Back { old, new, .. }) => (old, new),
        other => panic!("expected the share before the last step, got {other:?}"),
    }
}

fn keeps(verdict: Verdict) -> f64 {
    match verdict {
        Verdict::Keeps { fps, .. } => fps,
        other => panic!("expected no change, got {other:?}"),
    }
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.001
}

#[test]
fn a_capped_loading_scene_is_not_slow_play() {
    let dir = temp("loading");
    let sizes = Sizes::new(&dir);
    let fps = keeps(sizes.learn(GAME, &after_loading(&PLAY)).unwrap());
    assert!(fps > 118.0, "{fps}");
    assert!(!dir.join("game-sizes.txt").exists() && !dir.join("game-rates.txt").exists());
    assert_eq!(sizes.share(GAME), 1.0);
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_capped_start_then_slow_play_gets_a_step_from_its_play_rate() {
    let dir = temp("loading-slow");
    let sizes = Sizes::new(&dir);
    let (old, new) = smaller(sizes.learn(GAME, &after_loading(&[84.0, 86.5, 85.0, 83.2, 87.1, 85.6])).unwrap());
    assert_eq!(old, 1.0);
    assert!((0.78..0.82).contains(&new), "{new}");
    let rates = fs::read_to_string(dir.join("game-rates.txt")).unwrap();
    assert!(rates.starts_with("1.000 85."), "{rates}");
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_slow_game_with_no_cap_gets_a_smaller_share() {
    let dir = temp("slow");
    let sizes = Sizes::new(&dir);
    assert_eq!(sizes.share(GAME), 1.0);
    let slow = [88.0, 91.0, 94.0, 90.2, 92.5, 91.4];
    let (old, new) = smaller(sizes.learn(GAME, &run(slow.iter().copied().cycle().take(MIN_WINDOWS))).unwrap());
    assert_eq!(old, 1.0);
    assert!((0.8..0.86).contains(&new), "{new}");
    assert!((sizes.share(&GAME.to_uppercase()) - new).abs() < 0.001);
    let text = fs::read_to_string(dir.join("game-sizes.txt")).unwrap();
    assert_eq!(text, format!("{new:.3} {GAME}\n"));
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_fast_game_keeps_its_size() {
    let dir = temp("fast");
    let sizes = Sizes::new(&dir);
    let fast = [119.0, 120.0, 118.5, 70.0, 119.6, 80.0];
    keeps(sizes.learn(GAME, &run(fast.iter().copied().cycle().take(MIN_WINDOWS))).unwrap());
    assert!(!dir.join("game-sizes.txt").exists());
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_short_run_decides_nothing() {
    let dir = temp("short");
    let sizes = Sizes::new(&dir);
    let loading_and_menu = run(LOADING.iter().chain(&PLAY[..3]).copied());
    assert_eq!(sizes.learn(GAME, &loading_and_menu).unwrap(), Verdict::Short { windows: 20 });
    assert_eq!(sizes.learn(GAME, &run([60.0; MIN_WINDOWS - 1])).unwrap(), Verdict::Short { windows: MIN_WINDOWS - 1 });
    assert!(!dir.join("game-sizes.txt").exists());
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_new_rate_starts_the_run_again() {
    let dir = temp("new-rate");
    let sizes = Sizes::new(&dir);
    let mut r = run([60.0; MIN_WINDOWS]);
    r.push(85.0, 90.0);
    assert_eq!(sizes.learn(GAME, &r).unwrap(), Verdict::Short { windows: 1 });
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_game_that_caps_its_own_rate_gets_its_size_back_and_keeps_it() {
    let dir = temp("capped");
    let sizes = Sizes::new(&dir);
    let capped = || run([99.0; MIN_WINDOWS]);
    smaller(sizes.learn(OTHER, &run([90.0; MIN_WINDOWS])).unwrap());
    let (_, first) = smaller(sizes.learn(GAME, &capped()).unwrap());
    assert!(first < 0.95, "{first}");
    let (old, new) = back(sizes.learn(GAME, &capped()).unwrap());
    assert!(near(old, first) && new == 1.0, "{old} {new}");
    assert_eq!(sizes.share(GAME), 1.0);
    let text = fs::read_to_string(dir.join("game-sizes.txt")).unwrap();
    assert!(text.contains(&format!("1.000 {GAME}")), "{text}");
    assert!(text.contains(OTHER), "{text}");
    for _ in 0..3 {
        keeps(sizes.learn(GAME, &capped()).unwrap());
        assert_eq!(sizes.share(GAME), 1.0);
    }
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_step_that_did_not_help_goes_back_to_the_share_before_it() {
    let dir = temp("cpu");
    let sizes = Sizes::new(&dir);
    let at = |fps: f64| run([fps; MIN_WINDOWS]);
    let (_, first) = smaller(sizes.learn(GAME, &at(80.0)).unwrap());
    let (old, second) = smaller(sizes.learn(GAME, &at(100.0)).unwrap());
    assert!(near(old, first) && second < first);
    let (old, new) = back(sizes.learn(GAME, &at(101.0)).unwrap());
    assert!(near(old, second) && near(new, first), "{old} {new}");
    assert!(near(sizes.share(GAME), first));
    keeps(sizes.learn(GAME, &at(101.0)).unwrap());
    assert!(near(sizes.share(GAME), first));
    assert_eq!(fs::read_to_string(dir.join("game-sizes.txt")).unwrap().lines().count(), 1);
    assert_eq!(fs::read_to_string(dir.join("game-rates.txt")).unwrap().lines().count(), 1);
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_share_stops_at_the_floor() {
    let dir = temp("floor");
    let sizes = Sizes::new(&dir);
    fs::write(dir.join("game-sizes.txt"), format!("0.420 {GAME}\n")).unwrap();
    let (_, stepped) = smaller(sizes.learn(GAME, &run([30.0; MIN_WINDOWS])).unwrap());
    assert!(near(stepped, FLOOR), "{stepped}");
    // Clear rate history so step-back does not trigger; share stays clamped at FLOOR.
    fs::remove_file(dir.join("game-rates.txt")).unwrap();
    keeps(sizes.learn(GAME, &run([30.0; MIN_WINDOWS])).unwrap());
    assert!(near(sizes.share(GAME), FLOOR));
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn locked_manual_sizes_skip_learning_and_survive_forgetting_learned_sizes() {
    let dir = temp("locked");
    let sizes = Sizes::new(&dir);
    smaller(sizes.learn(GAME, &run([90.0; MIN_WINDOWS])).unwrap());
    smaller(sizes.learn(OTHER, &run([85.0; MIN_WINDOWS])).unwrap());
    assert_eq!(sizes.learned().len(), 2);

    // Pin GAME manually to 1.000; OTHER keeps its auto-learned share.
    sizes.sync_manual([(GAME, 1.0)]).unwrap();
    assert!(sizes.is_locked(&GAME.to_uppercase()));
    assert!(!sizes.is_locked(OTHER));
    assert!(near(sizes.share(GAME), 1.0));
    assert_eq!(sizes.learned().len(), 1);
    assert_eq!(sizes.learned()[0].program, OTHER);
    assert_eq!(sizes.learned()[0].name(), "Other.exe");

    // Slow run on a locked game never changes its manual share.
    assert_eq!(sizes.learn(GAME, &run([60.0; MIN_WINDOWS])).unwrap(), Verdict::Locked);
    assert!(near(sizes.share(GAME), 1.0));

    // Forgetting one game leaves locked games untouched.
    sizes.forget(GAME).unwrap();
    assert!(near(sizes.share(GAME), 1.0));
    assert!(sizes.is_locked(GAME));

    // Forgetting all learned sizes clears OTHER while preserving locked GAME.
    sizes.forget_all_learned().unwrap();
    assert!(sizes.learned().is_empty());
    assert!(near(sizes.share(OTHER), 1.0));
    assert!(near(sizes.share(GAME), 1.0));
    assert!(!dir.join("game-rates.txt").exists());

    // Unlocking GAME returns it to clean Auto and removes empty files.
    sizes.sync_manual(std::iter::empty()).unwrap();
    assert!(!sizes.is_locked(GAME));
    assert!(!dir.join("game-sizes.txt").exists());
    assert!(!dir.join("game-sizes-locked.txt").exists());
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn forget_removes_only_the_named_game() {
    let dir = temp("forget-one");
    let sizes = Sizes::new(&dir);
    smaller(sizes.learn(GAME, &run([90.0; MIN_WINDOWS])).unwrap());
    let (_, other_share) = smaller(sizes.learn(OTHER, &run([80.0; MIN_WINDOWS])).unwrap());

    sizes.forget(&GAME.to_uppercase()).unwrap();
    assert!(near(sizes.share(GAME), 1.0));
    assert!(near(sizes.share(OTHER), other_share));
    let learned = sizes.learned();
    assert_eq!(learned.len(), 1);
    assert_eq!(learned[0].program, OTHER);
    fs::remove_dir_all(&dir).ok();
}
