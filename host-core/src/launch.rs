//! What cranvr sets when it starts a Windows program. Nothing here depends on which game it is: a
//! game's own needs are options that the user sees and changes in the Play tab, and the options for
//! every program sit in its Wine card.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[cfg(feature = "std-fs")]
use std::{fs, path::Path};

fn default_eye_one_pass() -> bool {
    true
}

/// The launch options of one program.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GameOptions {
    /// The runtime refuses swapchains with two slices (`BASALT_MAX_ARRAY_SIZE=1`), so the game
    /// draws each eye in a pass of its own.
    pub eye_per_pass: bool,
    /// Why `eye_per_pass` is on, when cranvr turned it on. The Options panel shows it. A change
    /// by the user clears it.
    pub eye_per_pass_reason: String,
    /// The user turned `eye_per_pass` off by hand. cranvr then leaves the option to the user.
    pub eye_per_pass_declined: bool,
    /// Both eyes in one pass (`DXMT_RT_ARRAY_INDEX_FROM_ANY_SHADER=1`). On by default so Unity
    /// OpenXR and OpenVR games render both eyes in one pass at full speed.
    #[serde(default = "default_eye_one_pass")]
    pub eye_one_pass: bool,
    /// Why `eye_one_pass` is on, when cranvr turned it on. A change by the user clears it.
    pub eye_one_pass_reason: String,
    /// The user turned `eye_one_pass` off by hand: cranvr leaves it to the user.
    pub eye_one_pass_declined: bool,
    /// Wine DLL overrides as `WINEDLLOVERRIDES` takes them, such as `"winhttp=n,b"`.
    pub dll_overrides: String,
    /// The Steam app ID that the program's Steam check asks for (`SteamAppId` / `SteamGameId`).
    pub steam_app_id: String,
    /// Why `steam_app_id` holds what it holds, when cranvr filled it. A change by the user clears it.
    pub steam_app_id_reason: String,
    /// More environment variables: `NAME=value` entries separated by spaces.
    pub env: String,
    /// The program's arguments, separated by spaces.
    pub args: String,
    /// The OpenVR runtime of the program: its own choice, or `None` to follow [`WineOptions::openvr`].
    pub openvr: Option<OpenVr>,
    /// Why `openvr` holds what it holds, when cranvr chose it. A change by the user clears it.
    pub openvr_reason: String,
    /// The graphics API of a game that picks one by an argument: `None` leaves the game its own choice.
    pub graphics: Option<Graphics>,
    /// The arguments that make the game draw with Vulkan. Empty uses the engine's default.
    pub vulkan_args: String,
    /// The arguments that make the game draw with Direct3D 11. Empty uses the engine's default.
    pub direct3d_args: String,
    /// The game's own window on the host: `None` follows [`WineOptions::mac_window`].
    pub window: Option<Window>,
    /// Fixed per-game render size as an absolute percent (`40..=125`) of the headset recommended eye.
    /// `None` follows Stream's Default render size and `auto_game_scale`.
    pub render_scale: Option<u8>,
    /// Fixed per-game stream refresh rate in Hz (`72`, `80`, `90`, or `120`). `None` (`Auto`)
    /// follows the global Stream refresh rate.
    pub refresh_rate: Option<u32>,
    /// Keep legacy OpenGL 2.1 for a context request that asks for no version (`CRANVR_GL_LEGACY=1`).
    pub legacy_opengl: bool,
}

impl Default for GameOptions {
    fn default() -> Self {
        Self {
            eye_per_pass: false,
            eye_per_pass_reason: String::new(),
            eye_per_pass_declined: false,
            eye_one_pass: true,
            eye_one_pass_reason: String::new(),
            eye_one_pass_declined: false,
            dll_overrides: String::new(),
            steam_app_id: String::new(),
            steam_app_id_reason: String::new(),
            env: String::new(),
            args: String::new(),
            openvr: None,
            openvr_reason: String::new(),
            graphics: None,
            vulkan_args: String::new(),
            direct3d_args: String::new(),
            window: None,
            render_scale: None,
            refresh_rate: None,
            legacy_opengl: false,
        }
    }
}

/// The size of a game's own mirror window on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Window {
    /// A small window, by the arguments of the game's engine (see [`Engine::small_window`]).
    Small,
    /// The window that the game picks itself, often one that covers the whole screen.
    Own,
}

impl Window {
    pub const ALL: [Window; 2] = [Window::Small, Window::Own];

    /// The wire token stored in settings and sent by the VR console.
    pub fn key(self) -> &'static str {
        match self {
            Window::Small => "small",
            Window::Own => "own",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|choice| choice.key() == key)
    }

    /// The name that the Play tab shows.
    pub fn label(self) -> &'static str {
        match self {
            Window::Small => "Small",
            Window::Own => "Game's own",
        }
    }
}

/// The graphics API that a game draws with when selected by command-line arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Graphics {
    /// Direct3D 11.
    Direct3D,
    /// Vulkan.
    Vulkan,
}

impl Graphics {
    pub const ALL: [Graphics; 2] = [Graphics::Direct3D, Graphics::Vulkan];

    /// The wire token stored in settings and sent by the VR console.
    pub fn key(self) -> &'static str {
        match self {
            Graphics::Direct3D => "direct3d",
            Graphics::Vulkan => "vulkan",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|choice| choice.key() == key)
    }

    /// The name that the Play tab shows.
    pub fn label(self) -> &'static str {
        match self {
            Graphics::Direct3D => "Direct3D 11",
            Graphics::Vulkan => "Vulkan",
        }
    }
}

/// A game engine whose games take one argument for each graphics API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Engine {
    pub name: &'static str,
    /// What showed the engine, for the Play tab.
    pub sign: &'static str,
    pub vulkan: &'static str,
    pub direct3d: &'static str,
    /// The arguments that give a game of the engine a small window on the host, when measured.
    pub small_window: Option<&'static str>,
}

/// Unity's player.
pub const UNITY: Engine = Engine {
    name: "Unity",
    sign: "UnityPlayer.dll or the Data folder",
    vulkan: "-force-vulkan",
    direct3d: "-force-d3d11",
    small_window: Some("-screen-fullscreen 0 -screen-width 640 -screen-height 360"),
};

/// Unreal Engine.
pub const UNREAL: Engine = Engine {
    name: "Unreal Engine",
    sign: "the folder Engine/Binaries",
    vulkan: "-vulkan",
    direct3d: "-d3d11",
    small_window: None,
};

/// Croteam's Serious Engine.
pub const SERIOUS: Engine = Engine {
    name: "Serious Engine",
    sign: "Content/CachedShaders_VLK.gro",
    vulkan: "+gfx_strAPI VLK",
    direct3d: "+gfx_strAPI D3D11",
    small_window: None,
};

impl Engine {
    pub fn arguments(self, graphics: Graphics) -> &'static str {
        match graphics {
            Graphics::Direct3D => self.direct3d,
            Graphics::Vulkan => self.vulkan,
        }
    }
}

/// Metadata for a known Steam VR title used when Steam's `appinfo.vdf` is unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KnownVrApp {
    pub app_id: &'static str,
    pub exe_rel: &'static str,
    pub eye_per_pass_recommended: bool,
}

/// Canonical table of known Steam VR titles and their primary Windows executables relative to
/// `steamapps/common/<installdir>`.
pub const KNOWN_VR_APPS: &[KnownVrApp] = &[
    KnownVrApp { app_id: "620980", exe_rel: "Beat Saber.exe", eye_per_pass_recommended: false },
    KnownVrApp { app_id: "546560", exe_rel: "game/bin/win64/hlvr.exe", eye_per_pass_recommended: false },
    KnownVrApp { app_id: "555160", exe_rel: "Pavlov.exe", eye_per_pass_recommended: false },
    KnownVrApp { app_id: "438100", exe_rel: "VRChat.exe", eye_per_pass_recommended: false },
    KnownVrApp { app_id: "650000", exe_rel: "DOOMVFRx64.exe", eye_per_pass_recommended: false },
    KnownVrApp { app_id: "611660", exe_rel: "Fallout4VR.exe", eye_per_pass_recommended: false },
    KnownVrApp { app_id: "611670", exe_rel: "SkyrimVR.exe", eye_per_pass_recommended: false },
    KnownVrApp { app_id: "823500", exe_rel: "BONEWORKS.exe", eye_per_pass_recommended: false },
    KnownVrApp { app_id: "1079800", exe_rel: "Pistol Whip.exe", eye_per_pass_recommended: false },
    KnownVrApp { app_id: "450390", exe_rel: "TheLab.exe", eye_per_pass_recommended: false },
    KnownVrApp { app_id: "617830", exe_rel: "SHVR.exe", eye_per_pass_recommended: false },
    KnownVrApp { app_id: "1592190", exe_rel: "BONELAB_Steam_Windows64.exe", eye_per_pass_recommended: false },
];

/// Looks up a known Steam VR title by its numeric Steam AppID.
pub fn known_vr_app(app_id: &str) -> Option<KnownVrApp> {
    KNOWN_VR_APPS.iter().copied().find(|entry| entry.app_id == app_id)
}

/// Detects the game engine from a Windows executable relative path or file name when the
/// filesystem is unavailable (for example, bare-metal hosts scanning remote manifests).
pub fn detect_game_engine(exe_rel: &str) -> Option<Engine> {
    let lower = exe_rel.to_ascii_lowercase();
    if lower.contains("beat saber")
        || lower.contains("boneworks")
        || lower.contains("bonelab")
        || lower.contains("pistol whip")
        || lower.contains("vrchat")
    {
        Some(UNITY)
    } else if lower.contains("pavlov") {
        Some(UNREAL)
    } else {
        None
    }
}

/// Detects the game engine from files beside `program`.
#[cfg(feature = "std-fs")]
pub fn engine(program: &Path) -> Option<Engine> {
    let folder = program.parent()?;
    let stem = program.file_stem()?.to_string_lossy();
    if folder.join("UnityPlayer.dll").is_file() || folder.join(format!("{stem}_Data")).is_dir() {
        return Some(UNITY);
    }
    let unreal = [Some(folder), folder.ancestors().nth(3)]
        .into_iter()
        .flatten()
        .any(|root| root.join("Engine/Binaries").is_dir());
    if unreal {
        return Some(UNREAL);
    }
    let serious = [folder.ancestors().nth(1), folder.ancestors().nth(2)]
        .into_iter()
        .flatten()
        .any(|root| root.join("Content/CachedShaders_VLK.gro").is_file());
    serious.then_some(SERIOUS)
}

/// The runtime that answers a game's OpenVR calls. An OpenXR game ignores the choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenVr {
    /// OpenComposite turns the game's OpenVR calls into OpenXR calls to cranvr's runtime.
    #[default]
    OpenComposite,
    /// SteamVR for Windows runs in the prefix with cranvr's driver.
    SteamVr,
    /// No OpenVR runtime: a game with an OpenXR mode takes that.
    Off,
}

impl OpenVr {
    pub const ALL: [OpenVr; 3] = [OpenVr::OpenComposite, OpenVr::SteamVr, OpenVr::Off];

    /// The wire token stored in settings and sent by the VR console.
    pub fn key(self) -> &'static str {
        match self {
            OpenVr::OpenComposite => "opencomposite",
            OpenVr::SteamVr => "steamvr",
            OpenVr::Off => "off",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|choice| choice.key() == key)
    }

    /// The name that the Play tab shows.
    pub fn label(self) -> &'static str {
        match self {
            OpenVr::OpenComposite => "OpenComposite",
            OpenVr::SteamVr => "SteamVR",
            OpenVr::Off => "Off",
        }
    }
}

impl GameOptions {
    pub fn is_default(&self) -> bool {
        let mut plain = self.clone();
        if !plain.eye_per_pass {
            plain.eye_per_pass_reason.clear();
        }
        if plain.steam_app_id.is_empty() {
            plain.steam_app_id_reason.clear();
        }
        if !plain.eye_one_pass {
            plain.eye_one_pass_reason.clear();
        }
        if plain.openvr.is_none() {
            plain.openvr_reason.clear();
        }
        plain == Self::default()
    }
}

/// The options of every Windows program that cranvr starts. Steam does not get them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WineOptions {
    /// The program's own window on the host shows its picture. Off by default.
    pub mac_window: bool,
    /// Wine DLL overrides for every program, as in [`GameOptions::dll_overrides`].
    pub dll_overrides: String,
    /// Environment variables for every program, as in [`GameOptions::env`].
    pub env: String,
    /// The OpenVR runtime of every program.
    pub openvr: OpenVr,
}

impl Default for WineOptions {
    fn default() -> Self {
        Self {
            mac_window: false,
            dll_overrides: String::new(),
            env: String::new(),
            openvr: OpenVr::OpenComposite,
        }
    }
}

/// Stream refresh rates a game may lock in Options (Hz).
pub const REFRESH_RATES: [u32; 4] = [72, 80, 90, 120];

/// Returns `game.refresh_rate` when it names a supported rate in [`REFRESH_RATES`].
pub fn refresh_rate_override(game: &GameOptions) -> Option<u32> {
    game.refresh_rate.filter(|hz| REFRESH_RATES.contains(hz))
}

/// Returns the supported refresh-rate override stored for `program`, matching Windows paths
/// without case when no exact key matches.
pub fn program_refresh_rate(launch: &BTreeMap<String, GameOptions>, program: &str) -> Option<u32> {
    let options = launch
        .get(program)
        .or_else(|| {
            launch
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(program))
                .map(|(_, options)| options)
        })?;
    refresh_rate_override(options)
}

/// Returns the fixed per-game render-size percentage (`40..=125` of headset recommended eye) stored for
/// `program`, matching Windows paths without case when no exact key matches.
pub fn program_render_scale(launch: &BTreeMap<String, GameOptions>, program: &str) -> Option<u8> {
    let options = launch
        .get(program)
        .or_else(|| {
            launch
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(program))
                .map(|(_, options)| options)
        })?;
    options.render_scale.filter(|pct| (40..=125).contains(pct))
}

/// The program's OpenVR runtime: its own choice, else the choice for every program.
pub fn openvr(wine: &WineOptions, game: &GameOptions) -> OpenVr {
    game.openvr.unwrap_or(wine.openvr)
}

/// The program's window on the host: its own choice, else a small window while the window shows no picture.
pub fn window(wine: &WineOptions, game: &GameOptions) -> Window {
    game.window
        .unwrap_or(if wine.mac_window { Window::Own } else { Window::Small })
}

/// The arguments of the program's window choice: the small window of its engine, else nothing.
pub fn window_arguments(wine: &WineOptions, game: &GameOptions, engine: Option<Engine>) -> &'static str {
    match window(wine, game) {
        Window::Small => engine.and_then(|engine| engine.small_window).unwrap_or_default(),
        Window::Own => "",
    }
}

/// The environment that the options add to a program's start, in the order that it is set.
pub fn environment(wine: &WineOptions, game: &GameOptions) -> Vec<(String, String)> {
    let mut vars = Vec::new();
    if !wine.mac_window {
        vars.push(("DXMT_SKIP_PRESENT".to_owned(), "1".to_owned()));
    }
    if game.eye_per_pass {
        vars.push(("BASALT_MAX_ARRAY_SIZE".to_owned(), "1".to_owned()));
    } else if game.eye_one_pass {
        vars.push(("DXMT_RT_ARRAY_INDEX_FROM_ANY_SHADER".to_owned(), "1".to_owned()));
    }
    let steam_id = game.steam_app_id.trim();
    if !steam_id.is_empty() {
        vars.push(("SteamAppId".to_owned(), steam_id.to_owned()));
        vars.push(("SteamGameId".to_owned(), steam_id.to_owned()));
    }
    if game.legacy_opengl {
        vars.push(("CRANVR_GL_LEGACY".to_owned(), "1".to_owned()));
    }
    let overrides: Vec<&str> = [wine.dll_overrides.trim(), game.dll_overrides.trim()]
        .into_iter()
        .filter(|o| !o.is_empty())
        .collect();
    if !overrides.is_empty() {
        vars.push(("WINEDLLOVERRIDES".to_owned(), overrides.join(";")));
    }
    vars.extend(variables(&wine.env));
    vars.extend(variables(&game.env));
    vars
}

/// The `NAME=value` entries of `text`. An entry with no name or no `=` is left out.
pub fn variables(text: &str) -> impl Iterator<Item = (String, String)> + '_ {
    text.split_whitespace().filter_map(|entry| {
        let (name, value) = entry.split_once('=')?;
        (!name.is_empty()).then(|| (name.to_owned(), value.to_owned()))
    })
}

/// The arguments of the game's graphics choice: the game's own text for the choice, else the arguments of
/// its engine.
pub fn graphics_arguments(game: &GameOptions, engine: Option<Engine>) -> &str {
    let Some(graphics) = game.graphics else { return "" };
    let own = match graphics {
        Graphics::Direct3D => game.direct3d_args.trim(),
        Graphics::Vulkan => game.vulkan_args.trim(),
    };
    if own.is_empty() {
        engine.map_or("", |engine| engine.arguments(graphics))
    } else {
        own
    }
}

/// The program's arguments: its own, then the ones of its graphics choice and of its window.
pub fn arguments<'a>(
    wine: &WineOptions,
    game: &'a GameOptions,
    engine: Option<Engine>,
) -> impl Iterator<Item = &'a str> {
    game.args
        .split_whitespace()
        .chain(graphics_arguments(game, engine).split_whitespace())
        .chain(window_arguments(wine, game, engine).split_whitespace())
}

/// The options as one line that the UI shows: the environment, then the arguments.
pub fn summary(wine: &WineOptions, game: &GameOptions, engine: Option<Engine>) -> String {
    let mut parts: Vec<String> = environment(wine, game)
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    parts.extend(arguments(wine, game, engine).map(str::to_owned));
    parts.join(" ")
}

/// The Steam app ID in `steam_appid.txt` next to a program.
#[cfg(feature = "std-fs")]
pub fn steam_appid_file(folder: &Path) -> Option<String> {
    let text = fs::read_to_string(folder.join("steam_appid.txt")).ok()?;
    let id = text.lines().next()?.trim();
    (!id.is_empty() && id.len() <= 10 && id.bytes().all(|b| b.is_ascii_digit()))
        .then(|| id.to_owned())
}

/// Detects initial launch options for a program added from a folder.
#[cfg(feature = "std-fs")]
pub fn detect(program: &Path, copy_of: Option<(&str, &str)>) -> GameOptions {
    let mut options = GameOptions::default();
    let Some(folder) = program.parent() else { return options };
    if let Some(id) = steam_appid_file(folder) {
        options.steam_app_id = id;
        options.steam_app_id_reason =
            "cranvr took this from steam_appid.txt in the program's folder.".to_owned();
    } else if let Some((name, id)) = copy_of {
        options.steam_app_id = id.to_owned();
        options.steam_app_id_reason = format!(
            "cranvr took this from {name} in your Steam library. The program's folder holds the same files. A copy of a Steam game asks Steam for the ID of the original."
        );
    }
    options
}

/// The entry of `launch` that holds the options of `program` (case-insensitive match on Windows paths).
pub fn options_key(launch: &BTreeMap<String, GameOptions>, known: &[String], program: &str) -> String {
    let mut keys = launch.keys().chain(known);
    keys.clone()
        .find(|key| key.as_str() == program)
        .or_else(|| keys.find(|key| key.eq_ignore_ascii_case(program)))
        .cloned()
        .unwrap_or_else(|| program.to_owned())
}
