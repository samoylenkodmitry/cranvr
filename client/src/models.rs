//! Which hands show Cranpose's models of the controllers.
//!
//! A game draws its own controllers. The headset's model then stands at the same place as a second
//! copy. The Controls setting "Controller models during a game" (`ModelsInGame`, kept by the Mac with
//! the button mapping) decides what shows while a game runs: both models, the model of each hand
//! whose ray points at a cranvr panel or handle, or none. Outside a game the models show with the
//! rays, as the panels need them.
//!
//! The rule names no game. It reads the host's word that a game runs, the hover and handle state of
//! each hand's pointer (`hover.rs`) and the setting.

use cranvr_common::controls::ModelsInGame;

/// What decides the models in one frame of the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scene {
    /// The host says that a game runs
    pub game_runs: bool,
    /// The rays show (see `controls::beams_wanted`)
    pub beams: bool,
    /// Whether the left hand's and the right hand's rays point at a panel of the app
    pub pointing: [bool; 2],
    /// Whether each hand is hovering or holding a panel's handle, left then right
    pub handle: [bool; 2],
}

/// Which hands show their model, left then right, given the setting `choice` and what the frame
/// shows.
pub fn shown(choice: ModelsInGame, scene: Scene) -> [bool; 2] {
    if !scene.game_runs {
        return [scene.beams; 2];
    }
    match choice {
        ModelsInGame::Always => [true; 2],
        ModelsInGame::Never => [false; 2],
        ModelsInGame::WhilePointing => {
            if !scene.beams {
                return [false; 2];
            }
            [0, 1].map(|hand| scene.pointing[hand] || scene.handle[hand])
        }
    }
}

#[cfg(test)]
#[path = "tests/models.rs"]
mod tests;
