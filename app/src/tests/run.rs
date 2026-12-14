use super::*;
use crate::pending::Request as PendingRequest;

#[test]
fn finished_pending_play_clears_so_quick_game_exit_never_sticks_in_starting() {
    let start = Instant::now();
    let program = r"C:\Games\Beat Saber\Beat Saber.exe";
    let mut model = Model::default();
    model.pending = Some(Pending::new(PendingRequest::Play(program.into()), &model, start));

    // While the game launches, pending stays active and shows Starting...
    clear_finished_pending(&mut model, start + Duration::from_secs(5));
    assert!(model.pending.is_some());

    // Once the game connects, pending reaches Done and is cleared immediately
    model.game_program = Some(program.into());
    clear_finished_pending(&mut model, start + Duration::from_secs(6));
    assert!(model.pending.is_none());

    // Exiting the game within ANSWER_TIME (90 s) never resurrects "Starting..."
    model.game_program = None;
    assert_eq!(
        crate::pending::label(model.pending.as_ref(), &model, &PendingRequest::Play(program.into()), "Play"),
        "Play"
    );
    assert!(crate::pages::game_startup_status(&model, start + Duration::from_secs(30)).is_none());
}

#[test]
fn cancelled_play_clears_matching_pending_without_touching_stop_steam() {
    let start = Instant::now();
    let program = r"C:\Games\Beat Saber\Beat Saber.exe";
    let mut model = Model::default();
    model.pending = Some(Pending::new(PendingRequest::Play(program.into()), &model, start));
    backend::clear_pending_play(program.into());
    backend::pump(&mut model);
    assert!(model.pending.is_none());

    model.pending = Some(Pending::new(PendingRequest::StopSteam, &model, start));
    backend::clear_pending_play(program.into());
    backend::pump(&mut model);
    assert!(matches!(model.pending.as_ref().map(|p| &p.request), Some(PendingRequest::StopSteam)));
}
