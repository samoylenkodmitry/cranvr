use super::*;

fn in_game(pointing: [bool; 2]) -> Scene {
    Scene { game_runs: true, beams: true, pointing, handle: [false; 2] }
}

#[test]
fn outside_a_game_both_models_show_with_the_rays_whatever_the_setting() {
    for choice in ModelsInGame::ALL {
        let scene = Scene { game_runs: false, beams: true, pointing: [false; 2], handle: [false; 2] };
        assert_eq!(shown(choice, scene), [true; 2]);
        assert_eq!(shown(choice, Scene { beams: false, ..scene }), [false; 2]);
    }
}

#[test]
fn in_a_game_a_hand_shows_its_model_while_its_ray_points_at_a_panel() {
    let choice = ModelsInGame::WhilePointing;
    assert_eq!(shown(choice, in_game([false, false])), [false, false]);
    assert_eq!(shown(choice, in_game([false, true])), [false, true]);
    assert_eq!(shown(choice, in_game([true, true])), [true, true]);
    // The rays hidden: accidental grazes across the closed wrist ball or gems do not flash models
    assert_eq!(shown(choice, Scene { beams: false, ..in_game([false; 2]) }), [false, false]);
    assert_eq!(shown(choice, Scene { beams: false, ..in_game([false, true]) }), [false, false]);
    assert_eq!(shown(choice, Scene { beams: false, handle: [false, true], ..in_game([true, true]) }), [false, false]);
}

#[test]
fn a_hand_on_a_handle_shows_only_its_own_model() {
    let right_handle = Scene { handle: [false, true], ..in_game([false; 2]) };
    assert_eq!(shown(ModelsInGame::WhilePointing, right_handle), [false, true]);
    assert_eq!(shown(ModelsInGame::Never, right_handle), [false, false]);

    let left_handle = Scene { handle: [true, false], ..in_game([false; 2]) };
    assert_eq!(shown(ModelsInGame::WhilePointing, left_handle), [true, false]);
}

#[test]
fn in_a_game_always_shows_both_and_never_shows_none() {
    assert_eq!(shown(ModelsInGame::Always, in_game([false; 2])), [true; 2]);
    assert_eq!(shown(ModelsInGame::Always, Scene { beams: false, ..in_game([false; 2]) }), [true; 2]);
    assert_eq!(shown(ModelsInGame::Never, in_game([true; 2])), [false; 2]);
}
