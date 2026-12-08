//! Eye-stream codec selection shared by the Mac app and the host CLI.

use serde::{Deserialize, Serialize};

/// The user's choice for how the host encodes eye frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamCodec {
    /// Picks direct GPU EAC-NV12 on USB 3 links (2 Gbps or faster) and HEVC elsewhere.
    #[default]
    Auto,
    /// Always encodes eye frames with HEVC through VideoToolbox.
    Hevc,
    /// Encodes eye frames as 11-bit Khronos EAC-NV12 blocks on wired USB links, falling back to
    /// HEVC when the client does not support EAC or runs over Wi-Fi.
    Eac,
}

impl StreamCodec {
    /// All selectable modes in menu order.
    pub const ALL: [Self; 3] = [Self::Auto, Self::Hevc, Self::Eac];

    /// Stable CLI and settings token for this choice.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Hevc => "hevc",
            Self::Eac => "eac",
        }
    }

    /// Parses a CLI or menu token.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "hevc" => Some(Self::Hevc),
            "eac" => Some(Self::Eac),
            _ => None,
        }
    }
}
