//! Audio output routing shared by the Mac app and the host CLI.

use serde::{Deserialize, Serialize};

/// Where game and Mac sound plays while a headset is connected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioOutput {
    /// Streams sound to the headset and mutes Mac speakers while a headset is active.
    HeadsetOnly,
    /// Streams sound to the headset while keeping Mac speakers audible.
    #[default]
    Both,
    /// Keeps sound on the Mac only and sends no audio to the headset.
    MacOnly,
    /// Mutes Mac speakers while a headset is active and sends no audio to the headset.
    Muted,
}

impl AudioOutput {
    /// All selectable routing modes in UI order.
    pub const ALL: [Self; 4] = [Self::HeadsetOnly, Self::Both, Self::MacOnly, Self::Muted];

    /// Stable CLI, settings and console request token for this choice.
    pub const fn name(self) -> &'static str {
        match self {
            Self::HeadsetOnly => "headset_only",
            Self::Both => "both",
            Self::MacOnly => "mac_only",
            Self::Muted => "muted",
        }
    }

    /// Parses a CLI, settings or console token.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "headset_only" => Some(Self::HeadsetOnly),
            "both" => Some(Self::Both),
            "mac_only" => Some(Self::MacOnly),
            "muted" => Some(Self::Muted),
            _ => None,
        }
    }

    /// User-facing label shown in the Mac window and the VR console.
    pub const fn label(self) -> &'static str {
        match self {
            Self::HeadsetOnly => "Headset only",
            Self::Both => "Mac and headset",
            Self::MacOnly => "Mac only",
            Self::Muted => "Mute all",
        }
    }

    /// Returns true when the host streams Mac audio to the headset.
    pub const fn sends_to_headset(self) -> bool {
        matches!(self, Self::HeadsetOnly | Self::Both)
    }

    /// Returns true when the host mutes Mac speakers while a headset is active.
    pub const fn mutes_mac(self) -> bool {
        matches!(self, Self::HeadsetOnly | Self::Muted)
    }

    /// Returns true when this mode requires a macOS Core Audio process tap.
    pub const fn needs_tap(self) -> bool {
        self.sends_to_headset() || self.mutes_mac()
    }
}

#[cfg(test)]
#[path = "tests/audio.rs"]
mod tests;
