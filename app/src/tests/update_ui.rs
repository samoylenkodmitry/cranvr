use super::UpdateCard;
use crate::{
    backend::Model,
    update::{InstallKind, Release, State, Status, Version},
};
use cranpose::prelude::*;
use cranpose_testing::robot::{RobotTestRule, TestRenderer};
use std::path::PathBuf;

fn sample_release() -> Release {
    Release {
        version: Version { major: 0, minor: 1, patch: 17 },
        page_url: "https://github.com/samoylenkodmitry/cranvr/releases/tag/v0.1.17".into(),
        dmg_url: Some("https://github.com/samoylenkodmitry/cranvr/releases/download/v0.1.17/cranvr-0.1.17.dmg".into()),
    }
}

fn render_update_card(status: Status) -> Vec<String> {
    let model = Model { update: status, ..Default::default() };
    let mut robot = RobotTestRule::new(900, 400, TestRenderer::default(), move || {
        let model = model.clone();
        let state = rememberMutableStateOf(move || model.clone());
        UpdateCard(state);
    });
    robot.get_all_text()
}

#[test]
fn update_card_offers_homebrew_upgrade_or_dmg_download_and_hides_when_dismissed() {
    let release = sample_release();
    let base = Status {
        current: Version { major: 0, minor: 1, patch: 16 },
        bundled: true,
        install: InstallKind::Homebrew { brew: PathBuf::from("/opt/homebrew/bin/brew") },
        state: State::Available(release.clone()),
        dismissed: false,
    };

    let brew_texts = render_update_card(base.clone());
    assert!(brew_texts.iter().any(|t| t == "cranvr 0.1.17 is available"), "{brew_texts:?}");
    assert!(brew_texts.iter().any(|t| t == "Update with Homebrew"), "{brew_texts:?}");

    let dmg_texts = render_update_card(Status { install: InstallKind::DiskImage, ..base.clone() });
    assert!(dmg_texts.iter().any(|t| t == "Download 0.1.17"), "{dmg_texts:?}");

    let restart_texts = render_update_card(Status { state: State::HomebrewInstalled(release), ..base.clone() });
    assert!(restart_texts.iter().any(|t| t == "Restart cranvr"), "{restart_texts:?}");

    let dismissed_texts = render_update_card(Status { dismissed: true, ..base });
    assert!(dismissed_texts.is_empty(), "dismissed banner should render nothing: {dismissed_texts:?}");
}
