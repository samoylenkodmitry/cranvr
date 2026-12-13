//! What the frame loop shares with the headset link's desktop panel, and the console's menu.
//!
//! The headset shows the Mac's displays as panels (`headset/native/desktop.rs`). The eye stream
//! then leaves its own copy of the screen out. `LayerState` carries this fact and whether a game
//! runs between the frame loop and the link.

use crate::status;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU32},
    time::SystemTime,
};

/// What the frame loop and the panel's link share.
#[derive(Default)]
pub struct LayerState {
    /// A game runs: the link tells the client, which decides which panels to show
    pub game: AtomicBool,
    /// The headset shows the panel: the eye stream leaves the screen out
    pub active: AtomicBool,
    /// Pictures that the link sent since the last stats line
    pub frames: AtomicU32,
}

/// Caches the validated `vr-menu.json` text by `(path, modified, len)` so periodic polls avoid
/// re-reading and re-parsing the menu file when nothing changed on disk.
#[derive(Default)]
pub(crate) struct MenuCache {
    stamp: Option<(PathBuf, Option<(SystemTime, u64)>)>,
    menu: Option<String>,
}

impl MenuCache {
    pub(crate) fn clear(&mut self) {
        self.stamp = None;
        self.menu = None;
    }

    /// Returns the console's menu when `vr-menu.json` holds a JSON object, or `None` without it.
    pub(crate) fn read(&mut self) -> Option<&str> {
        let path = status::menu_file()?;
        let meta = std::fs::metadata(path)
            .ok()
            .and_then(|m| Some((m.modified().ok()?, m.len())));
        if !self.stamp.as_ref().is_some_and(|(p, m)| p == path && *m == meta) {
            self.menu = meta
                .and_then(|_| std::fs::read_to_string(path).ok())
                .filter(|text| matches!(serde_json::from_str::<serde_json::Value>(text), Ok(serde_json::Value::Object(_))));
            self.stamp = Some((path.clone(), meta));
        }
        self.menu.as_deref()
    }
}

/// The stream's state for the console (`HostMsg::MenuStatus`): the headset's refresh rate, the
/// frames a second that the host sends and that the game makes, the latency, the eye stream's
/// bitrate now and as the user set it (Mbps), and the game's program.
pub(crate) fn menu_status() -> String {
    use serde_json::{json, Value};
    let headset = status::latest("headset").filter(|h| h["connected"] == true);
    let stats = status::latest("stats");
    let game = status::latest("game").filter(|g| g["connected"] == true);
    let is_eac = headset.as_ref().and_then(|h| h["codec"].as_str()) == Some("eac");
    let round = |v: &Value| v.as_f64().map(|n| (n * 10.0).round() / 10.0);
    json!({
        "refresh": headset.as_ref().and_then(|h| round(&h["fps"])),
        "fps": stats.as_ref().and_then(|s| round(&s["fps"])),
        "game_fps": stats.as_ref().and_then(|s| s["game_frames"].as_f64()).map(|f| f / 5.0),
        "latency_ms": stats.as_ref().and_then(|s| round(&s["latency"]["total_ms"])),
        "mbps": (!is_eac).then(|| stats.as_ref().and_then(|s| s["mbps"].as_u64())).flatten(),
        "mbps_set": (!is_eac).then(|| stats.as_ref().and_then(|s| s["mbps_set"].as_u64())).flatten(),
        // The game's program file, by which the console finds its name
        "game": game.as_ref().map(|g| match g["program"].as_str() {
            Some(path) => path.rsplit(['\\', '/']).next().unwrap_or(path),
            None => g["name"].as_str().unwrap_or("a game"),
        }),
    })
    .to_string()
}
