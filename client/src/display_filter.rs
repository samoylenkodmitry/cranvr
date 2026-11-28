//! The compositor's filters for the panels of the Mac's displays: Cranpose's `SuperSamplingPattern`
//! and `Sharpening` of a `SpatialExternalSurface`.
//!
//! A panel takes `DisplayFilter::DEFAULT`. The launch extra `display_filters` names other filters for
//! a test that measures them (`scripts/sharpness/headset-check.sh`). It holds one filter, or a comma
//! list of filters that the panel shows in turn from its first frame, each for
//! `display_filter_seconds` (6 by default). The panel keeps the last one. A filter is `none` or the
//! words `pentagon`, `normal` and `quality` joined by `+`, such as `pentagon+quality`. The client
//! logs each step ("display filter step 2 of 5: normal"), so that a test takes its captures of each
//! filter at one head pose.

use crate::launch;
use cranpose_xr::{Sharpening, SuperSamplingPattern};
use std::{fmt, sync::OnceLock, time::Duration};

/// How long a step of the launch extra's list lasts by default
const STEP: Duration = Duration::from_secs(6);

/// What the compositor does with a display's picture as it samples it onto the headset's pixels
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayFilter {
    pub sampling: SuperSamplingPattern,
    pub sharpening: Sharpening,
}

impl DisplayFilter {
    /// One sample for each headset pixel and the normal sharpening (#222). The quality super sampling of
    /// the Quest 3 softened the default panel (lines of 2 pixels 4 % to 1 % of their contrast, gaps of
    /// 16 point text 13 % to 3 % open) and gained nothing on the larger ones. The normal sharpening
    /// opened more gaps of small text on a panel of 3 m at 1.5 m with a picture of 2560 or 1920, as a
    /// display gets during a game (light 9 point text 32 % to 46 % open at 2560). It changed nothing on
    /// a picture of 3840, which has more pixels than the headset gives the panel. It costs the
    /// compositor 0.2 to 0.6 ms for each shown panel.
    pub const DEFAULT: Self = Self { sampling: SuperSamplingPattern::None, sharpening: Sharpening::Normal };

    fn parse(text: &str) -> Option<Self> {
        let mut filter = Self { sampling: SuperSamplingPattern::None, sharpening: Sharpening::None };
        for word in text.split('+').map(str::trim) {
            match word {
                "none" => {}
                "pentagon" => filter.sampling = SuperSamplingPattern::Pentagon,
                "normal" => filter.sharpening = Sharpening::Normal,
                "quality" => filter.sharpening = Sharpening::Quality,
                _ => return None,
            }
        }
        Some(filter)
    }
}

impl fmt::Display for DisplayFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sampling = (self.sampling == SuperSamplingPattern::Pentagon).then_some("pentagon");
        let sharpening = match self.sharpening {
            Sharpening::None => None,
            Sharpening::Normal => Some("normal"),
            Sharpening::Quality => Some("quality"),
        };
        match (sampling, sharpening) {
            (Some(sampling), Some(sharpening)) => write!(f, "{sampling}+{sharpening}"),
            (Some(word), None) | (None, Some(word)) => f.write_str(word),
            (None, None) => f.write_str("none"),
        }
    }
}

/// The filters that a panel shows in turn and how long each lasts
struct Steps {
    list: Vec<DisplayFilter>,
    step: Duration,
}

/// The launch extra's list, or the default alone. A list with a word that names no filter counts as
/// none, and the client logs it once.
fn steps() -> &'static Steps {
    static STEPS: OnceLock<Steps> = OnceLock::new();
    STEPS.get_or_init(|| {
        let args = launch::args();
        let step = args.int("display_filter_seconds").and_then(|s| u64::try_from(s).ok()).filter(|s| *s > 0).map_or(STEP, Duration::from_secs);
        let list = match args.string("display_filters") {
            None => vec![DisplayFilter::DEFAULT],
            Some(text) => match text.split(',').map(DisplayFilter::parse).collect::<Option<Vec<_>>>() {
                Some(list) if !list.is_empty() => list,
                _ => {
                    log::warn!("the launch extra display_filters {text:?} names no filter: the panels take the default");
                    vec![DisplayFilter::DEFAULT]
                }
            },
        };
        Steps { list, step }
    })
}

/// The filter that a panel starts with
pub fn first() -> DisplayFilter {
    steps().list[0]
}

/// Whether the panels go through several filters, so that a panel has to look at the time
pub fn steps_through() -> bool {
    steps().list.len() > 1
}

/// The step of the list and its filter at the time `since` after a panel's first frame
pub fn at(since: Duration) -> (usize, DisplayFilter) {
    let Steps { list, step } = steps();
    let index = usize::try_from(since.as_nanos() / step.as_nanos()).unwrap_or(usize::MAX).min(list.len() - 1);
    (index, list[index])
}

/// The log line of a step
pub fn describe(index: usize, filter: DisplayFilter) -> String {
    format!("display filter step {} of {}: {filter}", index + 1, steps().list.len())
}
