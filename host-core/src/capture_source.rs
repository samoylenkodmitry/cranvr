//! Shared capture-source selection and display crop parsing for cranvr hosts and UI.

use serde::{Deserialize, Serialize};

/// Source that captures screenshots and video recordings for a cranvr host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureSource {
    /// Picks USB-debugging headset capture when available and falls back to direct host capture.
    #[default]
    Auto,
    /// Captures the headset compositor view over USB debugging.
    HeadsetAdb,
    /// Captures the headset view over the encrypted link through Android screen sharing.
    HeadsetScreenShare,
    /// Captures the game eye or host display directly on the host with zero headset load.
    #[serde(rename = "mac", alias = "host_direct", alias = "host")]
    HostDirect,
}

/// Effective capture backend chosen for a recording or screenshot request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedCaptureSource {
    /// Captures the headset compositor view over USB debugging.
    HeadsetAdb,
    /// Captures what the user's eyes see in the headset over the encrypted link.
    HeadsetScreenShare,
    /// Captures the game eye or host 2D display directly on the host.
    HostDirect,
}

impl CaptureSource {
    /// All capture source choices in UI order.
    pub const ALL: [Self; 4] = [
        Self::Auto,
        Self::HeadsetAdb,
        Self::HeadsetScreenShare,
        Self::HostDirect,
    ];

    /// User-facing label parameterized by the host display name (for example `"Mac"` or `"CranOS"`).
    pub fn label_for(self, host_noun: &str) -> String {
        match self {
            Self::Auto => String::from("Auto"),
            Self::HeadsetAdb => String::from("Headset (USB debugging)"),
            Self::HeadsetScreenShare => String::from("Headset (Screen share)"),
            Self::HostDirect => format!("{host_noun} (Game / Display)"),
        }
    }

    /// User-facing label on macOS.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::HeadsetAdb => "Headset (USB debugging)",
            Self::HeadsetScreenShare => "Headset (Screen share)",
            Self::HostDirect => "Mac (Game / Display)",
        }
    }

    /// Returns the wire key stored in settings and sent in console requests.
    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::HeadsetAdb => "headset_adb",
            Self::HeadsetScreenShare => "headset_screen_share",
            Self::HostDirect => "mac",
        }
    }

    /// Parses a wire key from settings or a console request.
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "auto" => Some(Self::Auto),
            "headset_adb" => Some(Self::HeadsetAdb),
            "headset_screen_share" => Some(Self::HeadsetScreenShare),
            "mac" | "host" | "host_direct" => Some(Self::HostDirect),
            _ => None,
        }
    }

    /// Resolves the active capture backend consistently across macOS, Linux, and CranOS hosts.
    ///
    /// In `Auto` mode, prefers capturing what the user actually sees in the headset (`HeadsetAdb`
    /// when USB debugging is ready, else `HeadsetScreenShare` when the connected client advertises
    /// screen capture) and only falls back to `HostDirect` when headset capture is unavailable.
    pub const fn resolve(
        self,
        has_adb: bool,
        headset_connected: bool,
        screen_capture_capable: bool,
    ) -> ResolvedCaptureSource {
        match self {
            Self::HeadsetAdb => ResolvedCaptureSource::HeadsetAdb,
            Self::HeadsetScreenShare => ResolvedCaptureSource::HeadsetScreenShare,
            Self::HostDirect => ResolvedCaptureSource::HostDirect,
            Self::Auto => {
                if has_adb {
                    ResolvedCaptureSource::HeadsetAdb
                } else if headset_connected && screen_capture_capable {
                    ResolvedCaptureSource::HeadsetScreenShare
                } else {
                    ResolvedCaptureSource::HostDirect
                }
            }
        }
    }
}

/// Parses `"stream,u0,v0,u1,v1"` sent by the headset cutout overlay in `Record crop` mode.
pub fn parse_crop_subject(subject: Option<&str>) -> Option<(u8, [f32; 4])> {
    let mut parts = subject?.split(',');
    let stream = parts.next()?.trim().parse::<u8>().ok()?;
    let mut bounds = [0.0f32; 4];
    for slot in &mut bounds {
        let value = parts.next()?.trim().parse::<f32>().ok()?;
        if !value.is_finite() {
            return None;
        }
        *slot = value.clamp(0.0, 1.0);
    }
    if parts.next().is_some() {
        return None;
    }
    let u0 = bounds[0].min(bounds[2]);
    let v0 = bounds[1].min(bounds[3]);
    let u1 = bounds[0].max(bounds[2]);
    let v1 = bounds[1].max(bounds[3]);
    if (u1 - u0) < 0.01 || (v1 - v0) < 0.01 {
        return None;
    }
    Some((stream, [u0, v0, u1, v1]))
}
