//! The recording of what the headset shows: the gem on the left hand, the hand menu's row "Record
//! what I see" and the window's Record button all toggle it, and all three show this state.
//!
//! The headset's own recorder (Meta's MetaCam) records the picture: the compositor's final view of
//! one eye with no lens warp, with every layer and the room when passthrough shows it, at the size
//! and rate of the headset's own recording settings, which cranvr does not change. The app starts and
//! stops it over adb with a small program that it pushes to the headset (quest-recorder/), so a
//! recording needs the headset on the USB cable with USB debugging. Meanwhile a process of the host's
//! binary records this Mac's sound (`cranvr-host --record-sound`, host/src/recording_sound.rs), and
//! the headset's microphone when the setting "Microphone in recordings" is on. At the stop the app
//! pulls the headset's file and makes the final file in `~/Movies/cranvr/` (`cranvr-host
//! --mux-recording`, host/src/recording_mux.rs): the picture as the headset encoded it with the Mac's
//! sound where the user heard it.
//!
//! The headset's recorder runs on by itself whatever happens to the app, so the app keeps a journal of
//! each recording beside its parts: `~/Movies/cranvr/.cranvr-STAMP/recording.json`. It names the
//! headset, the headset's videos before the start and the recording's own file. With it:
//! - a quit of the app, SIGTERM among them, stops the headset's recorder and the sound, and keeps the
//!   parts. The next start of the app saves the recording;
//! - after a kill or a crash, the next start finds the journal, stops the headset's recorder if it
//!   still records, and saves the recording;
//! - a cable that comes out during a recording leaves the headset recording. The gem and the window
//!   say so. When the cable comes back, the app stops the recorder and saves what it recorded.
//!
//! The app knows the recorder's real state from the headset's videos: the recorder writes the `mdat`
//! box of a file only at its stop, so a file without one that was written in the last 20 s is being
//! recorded (`mp4_writing`). A start while such a file exists refuses, since a recording of the
//! headset's own menu runs. A start counts only once its file shows. A file of an earlier name that
//! grew counts too.
//!
//! The Quest's storage is small, so the app deletes the headset's copy once the Mac's file is safe:
//! the pulled file has the headset's size and the final file passed its check (the picture's length
//! and its sound, recording_mux.rs). When the final file cannot be made, the headset's file itself
//! becomes the final file, with the headset's own sound, and the headset keeps its copy. A file that the app did not record, such as
//! one of the headset's own menu, the app never touches.
//!
//! The work runs on a thread of its own, so the window never waits for adb. The host passes the
//! state to the headset (`recording JSON` on its input, `HostMsg::Recording`). A recording stops by
//! itself when the Mac's free disk falls under 5 GB.

use crate::backend::{self, config_dir, CaptureSource};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        mpsc::{self, RecvTimeoutError, Sender},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

/// Where the program lives on the headset while the app uses it
const ON_HEADSET: &str = "/data/local/tmp/cranvr-quest-recorder.jar";
/// The headset's own recorder
const RECORDER_APP: &str = "com.oculus.metacam";
/// Where the headset's recorder writes its videos
const VIDEOS: &str = "/sdcard/Oculus/VideoShots";
/// Where the headset's recorder writes its screenshots
const SCREENSHOTS: &str = "/sdcard/Oculus/Screenshots";
/// A recording does not start, and one that runs stops, under this much free disk on the Mac
const LEAST_FREE: u64 = 5_000_000_000;
/// A screenshot does not start under this much free disk on the Mac
const LEAST_FREE_SHOT: u64 = 50_000_000;
/// How often the thread looks at the cable and the disk
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// The longest wait for the recorder's file after its start
const START_WAIT: Duration = Duration::from_secs(6);
/// The longest wait for a screenshot file after `photo`
const SHOT_WAIT: Duration = Duration::from_secs(6);
/// The longest wait for the headset's recorder to finish its file after the stop
const FILE_WAIT: Duration = Duration::from_secs(20);
/// How often a wait for the headset's file looks
const POLL: Duration = Duration::from_millis(500);
/// How often a wait for the headset's screenshot looks
const SHOT_POLL: Duration = Duration::from_millis(250);
/// How long the console in VR says "Saved: NAME"
pub const SAVED_NOTICE: Duration = Duration::from_secs(8);
/// The time limit of a short adb call, and of a pull for each 10 MB of the file
const ADB_CALL: Duration = Duration::from_secs(10);
/// A recording whose saving failed this often waits for the user: its parts stay
const MOST_ATTEMPTS: u32 = 3;
/// The cable is out once this many looks in a row miss the headset: a change of the headset's USB
/// functions, as at a start of its app, hides it for a second or two
const OUT_LOOKS: u32 = 3;
/// The journal of a recording in its folder
const JOURNAL: &str = "recording.json";

const CABLE_OUT: &str = "The cable is out: the headset records on. The Mac saves the recording when the cable is back.";
const CABLE_BACK: &str = "The cable is back: the recording stops, and the Mac saves it";
const RECORDS_ALREADY: &str = "The headset's own recorder records already. Stop that recording in the headset first.";

/// What the window and the headset show of the recording.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    /// When the running recording started
    pub since: Option<Instant>,
    /// The work after a stop runs: the file comes from the headset and the final file is made
    pub saving: bool,
    /// Why a press cannot start a recording now
    pub blocked: Option<String>,
    /// The last line for the user: "Saved: NAME" or why a recording failed, counted by `note_id`
    pub note: Option<String>,
    pub note_id: u32,
    /// The last file that a recording saved
    pub saved: Option<PathBuf>,
}

impl View {
    pub fn running(&self) -> bool {
        self.since.is_some()
    }

    /// The state for the headset: `HostMsg::Recording` as the host's input takes it
    pub fn to_headset(&self) -> Value {
        let blocked = if self.saving { Some("Saving the last recording".to_string()) } else if self.running() { None } else { self.blocked.clone() };
        json!({"running": self.running(), "blocked": blocked, "note": self.note, "note_id": self.note_id})
    }
}

/// What the window and the headset show of the headset screenshoter.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScreenshotView {
    /// A screenshot capture or pull runs now
    pub capturing: bool,
    /// Why a press cannot take a screenshot now
    pub blocked: Option<String>,
    /// The last line for the user: "Saved: NAME" or why a screenshot failed, counted by `note_id`
    pub note: Option<String>,
    pub note_id: u32,
    /// The last screenshot file saved
    pub saved: Option<PathBuf>,
}

impl ScreenshotView {
    /// The state for the headset: `HostMsg::Screenshot` as the host's input takes it
    pub fn to_headset(&self) -> Value {
        let blocked = if self.capturing { Some("Taking a screenshot".to_string()) } else { self.blocked.clone() };
        json!({"capturing": self.capturing, "blocked": blocked, "note": self.note, "note_id": self.note_id})
    }
}

/// A screenshot in the headset's folder, its size in bytes and its modification time
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScreenshotFile {
    pub name: String,
    pub bytes: u64,
    pub mtime: u64,
}

/// A video in the headset's folder, its size in bytes, and whether its recorder still writes it
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Video {
    pub name: String,
    pub bytes: u64,
    #[serde(default)]
    pub writing: bool,
    /// The seconds since its last write, on the headset's clock
    #[serde(default)]
    pub age_s: u64,
}

/// A file with no `mdat` box whose last write is older than this is no recording that runs: its
/// recorder died, as with a flat battery, and never finished it. The headset's recorder writes its
/// first data about 5 s after its start and then every few seconds.
const WRITE_RECENT_S: u64 = 20;

/// Whether the first bytes of an MP4 file say that its writer still writes it. The headset's recorder
/// (Android's MPEG4Writer) starts a file with `ftyp` and `free` boxes that keep room, and writes the
/// `mdat` box's header and the `moov` box only at its stop: a file whose boxes hold neither is still
/// being recorded. Its size alone says little: the recorder writes its first data about 5 s after the
/// start, and then in pieces (2026-11-27). A file of other boxes is no recording of the headset's.
pub(crate) fn mp4_writing(header: &[u8]) -> bool {
    if header.len() < 8 {
        return true;
    }
    let mut at = 0;
    while at + 8 <= header.len() {
        let size = u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]) as usize;
        match &header[at + 4..at + 8] {
            // An mdat of unknown length is still written
            b"mdat" => return size == 0 || (size == 1 && header.get(at + 8..at + 16).is_some_and(|large| large.iter().all(|byte| *byte == 0))),
            b"moov" => return false,
            b"ftyp" | b"free" | b"skip" | b"wide" if size >= 8 => at += size,
            _ => return false,
        }
    }
    true
}

/// The sound of a recording that runs: a process of the host's binary
pub(crate) trait Sound: Send {
    /// The headset's recorder answered that it started
    fn mark_start(&mut self);
    /// Stamps the exact `mach_continuous_time` (ns) of the first video frame for frame-accurate muxing.
    fn set_first_frame(&mut self, _ns: u64) {}
    /// Ends the sound's recording, which then writes its files, and waits up to `limit`
    fn end(&mut self, limit: Duration);
    /// The messages of the sound's process for the user since the last call
    fn messages(&mut self) -> Vec<String>;
}

/// What a recording needs of the Mac and the headset. `Real` reaches them; the tests use a made-up
/// headset.
pub(crate) trait Device {
    /// Why no recording can start on this Mac at all, such as a missing program for the headset
    fn unready(&self) -> Option<String>;
    /// The serials of the headsets on the USB cable that have the headset's own recorder, or why the
    /// app cannot tell
    fn headsets(&self) -> Result<Vec<String>, String>;
    /// Puts the program that starts and stops the recorder on the headset
    fn prepare(&self, serial: &str) -> Result<(), String>;
    fn videos(&self, serial: &str) -> Result<Vec<Video>, String>;
    fn screenshots(&self, serial: &str) -> Result<Vec<ScreenshotFile>, String>;
    /// Asks the headset's recorder to "start", "stop", or "photo"
    fn recorder(&self, serial: &str, verb: &str) -> Result<(), String>;
    /// Copies the headset's video of `bytes` bytes to `to`
    fn pull(&self, serial: &str, video: &Video, to: &Path) -> Result<(), String>;
    fn remove(&self, serial: &str, name: &str) -> Result<(), String>;
    /// Copies the headset's screenshot `file` to `to`
    fn pull_screenshot(&self, serial: &str, file: &ScreenshotFile, to: &Path) -> Result<(), String>;
    fn remove_screenshot(&self, serial: &str, name: &str) -> Result<(), String>;
    fn free_bytes(&self, dir: &Path) -> Option<u64>;
    fn start_sound(&self, dir: &Path, microphone: bool) -> Result<Box<dyn Sound>, String>;
    /// Makes the final file `out` of the headset's `video` and the sound in `dir`, and returns its
    /// numbers. The numbers say `checked` when the file passed its check.
    fn make_final(&self, video: &Path, dir: &Path, out: &Path) -> Result<Value, String>;
    fn wait(&self, time: Duration);
    /// Triggers a direct Mac-side PNG screenshot via the running `cranvr-host`.
    fn mac_screenshot(&self, _out: &Path, _crop: Option<(u8, [f32; 4])>) -> Result<(), String> {
        Err("Mac screenshot is unavailable.".into())
    }
    /// Starts a direct Mac-side HEVC MP4 recording via the running `cranvr-host`.
    fn mac_record_start(&self, _out: &Path, _crop: Option<(u8, [f32; 4])>) -> Result<(), String> {
        Err("Mac recording is unavailable.".into())
    }
    /// Stops an active direct Mac-side HEVC MP4 recording via the running `cranvr-host`.
    fn mac_record_stop(&self) -> Result<(), String> {
        Err("Mac recording stop is unavailable.".into())
    }
    /// Sends a non-ADB client capture command (`HostMsg::ClientCapture`) via the running `cranvr-host`.
    fn send_client_capture(&self, _cmd: &Value) -> Result<(), String> {
        Err("Headset screen share is unavailable.".into())
    }
}

/// Where the state, the log lines and the saved files go: the window, the headset and
/// `recordings.log` for the app, a list for a test
pub(crate) trait Out {
    fn view(&self, view: &View);
    fn screenshot_view(&self, view: &ScreenshotView);
    fn log(&self, line: &str);
    fn log_screenshot(&self, line: &str) {
        self.log(line);
    }
    fn saved(&self, path: &Path);
}

/// Where a recording stands in its journal
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// The app asked the headset's recorder to start, or it records: the app that wrote this may
    /// have died, so the recorder may still record
    Running,
    /// The headset's recorder stopped: the recording waits to be saved
    Stopped,
    /// Saving failed too often: the parts wait for the user
    Failed,
}

/// The journal of a recording, beside its parts
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Journal {
    /// The final file's name, from the start's local time
    name: String,
    /// The headset that records
    serial: String,
    /// The headset's videos before the start, so the stop finds the new one or the one that grew
    before: Vec<Video>,
    /// The headset's file of this recording, once it grew
    video: Option<String>,
    phase: Phase,
    attempts: u32,
}

impl Journal {
    fn write(&self, dir: &Path) {
        let part = dir.join(format!("{JOURNAL}.part"));
        if std::fs::write(&part, serde_json::to_vec_pretty(self).unwrap_or_default()).is_ok() {
            std::fs::rename(&part, dir.join(JOURNAL)).ok();
        }
    }

    fn read(dir: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(dir.join(JOURNAL)).ok()?).ok()
    }
}

/// A recording that runs
struct Running {
    dir: PathBuf,
    journal: Journal,
    sound: Box<dyn Sound>,
    /// The looks in a row that missed the headset on the cable
    missing: u32,
    /// The cable went out during the recording: the headset records on
    cable_out: bool,
}

/// Why a recording was not saved: it may work later, or it never will
enum Unsaved {
    Later(String),
    Never(String),
}

/// Live host and headset capabilities visible to the recorder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HostState {
    pub host_running: bool,
    pub headset_connected: bool,
    pub headset_screen_capture: bool,
    pub headset_media_sync: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EffectiveMode {
    HeadsetAdb,
    HeadsetScreenShare,
    Mac,
}

/// A recording that runs through any supported capture backend.
enum Active {
    Adb(Running),
    Mac {
        dir: PathBuf,
        raw_video: PathBuf,
        name: String,
        sound: Box<dyn Sound>,
        stopping: bool,
    },
    ScreenShare {
        dir: PathBuf,
        name: String,
        sound: Box<dyn Sound>,
        confirmed: bool,
        stopping: bool,
    },
}

/// The recordings and headset screenshots of one Mac: the recording that runs and those that wait
/// to be saved, plus one-shot screenshot capture across all capture sources.
pub(crate) struct Recorder<D: Device, O: Out> {
    device: D,
    out: O,
    /// The folder of the final recordings
    movies: PathBuf,
    /// The folder of saved headset screenshots
    pictures: PathBuf,
    view: View,
    screenshot: ScreenshotView,
    active: Option<Active>,
    /// User-selected capture source (`Auto`, `HeadsetAdb`, `HeadsetScreenShare`, or `Mac`)
    capture_source: CaptureSource,
    /// Whether native Quest captures auto-sync via `MediaStore`
    sync_headset_captures: bool,
    /// Current host and headset link state
    host: HostState,
    /// When an asynchronous Mac or Screen share screenshot began
    pending_async_shot: Option<Instant>,
    /// Headset serials that already received `cranvr-quest-recorder.jar` in this session
    prepared: std::collections::HashSet<String>,
}

impl<D: Device, O: Out> Recorder<D, O> {
    pub fn new(device: D, out: O, movies: PathBuf, pictures: PathBuf) -> Self {
        Self {
            device,
            out,
            movies,
            pictures,
            view: View::default(),
            screenshot: ScreenshotView::default(),
            active: None,
            capture_source: CaptureSource::Auto,
            sync_headset_captures: false,
            host: HostState::default(),
            pending_async_shot: None,
            prepared: std::collections::HashSet::new(),
        }
    }

    pub fn set_config(&mut self, source: CaptureSource, sync_headset_captures: bool) {
        if self.capture_source != source || self.sync_headset_captures != sync_headset_captures {
            self.capture_source = source;
            self.sync_headset_captures = sync_headset_captures;
            self.look();
        }
    }

    pub fn set_host_state(&mut self, state: HostState) {
        let prev = self.host;
        self.host = state;
        if !state.host_running {
            self.abort_host_driven("The host stopped before the capture finished.");
        } else if prev.headset_connected && !state.headset_connected {
            if matches!(self.active, Some(Active::ScreenShare { .. })) {
                self.abort_active_non_adb("The headset disconnected before the screen share recording finished.");
            }
            if self.pending_async_shot.is_some() && matches!(self.capture_source, CaptureSource::HeadsetScreenShare | CaptureSource::Auto) {
                self.pending_async_shot = None;
                self.change_screenshot(|v| v.capturing = false);
                self.screenshot_note("The headset disconnected before the screenshot finished.");
            }
        }
        if prev != state {
            self.look();
        }
    }

    fn abort_host_driven(&mut self, reason: &str) {
        if matches!(self.active, Some(Active::Mac { .. } | Active::ScreenShare { .. })) {
            self.abort_active_non_adb(reason);
        }
        if self.pending_async_shot.take().is_some() {
            self.change_screenshot(|v| v.capturing = false);
            self.screenshot_note(reason);
        }
    }

    fn abort_active_non_adb(&mut self, reason: &str) {
        match self.active.take() {
            Some(Active::Mac { dir, mut sound, .. }) | Some(Active::ScreenShare { dir, mut sound, .. }) => {
                sound.end(Duration::from_secs(2));
                remove_parts(&dir);
                self.change(|v| {
                    v.since = None;
                    v.saving = false;
                });
                self.note(reason);
            }
            other => self.active = other,
        }
    }

    fn resolve_mode(&self, headsets: &Result<Vec<String>, String>) -> EffectiveMode {
        match self.capture_source {
            CaptureSource::HeadsetAdb => EffectiveMode::HeadsetAdb,
            CaptureSource::HeadsetScreenShare => EffectiveMode::HeadsetScreenShare,
            CaptureSource::HostDirect => EffectiveMode::Mac,
            CaptureSource::Auto => {
                if headsets.as_ref().is_ok_and(|serials| !serials.is_empty()) {
                    EffectiveMode::HeadsetAdb
                } else if self.host.headset_connected {
                    EffectiveMode::HeadsetScreenShare
                } else {
                    EffectiveMode::HeadsetAdb
                }
            }
        }
    }

    #[cfg(test)]
    pub fn view(&self) -> &View {
        &self.view
    }

    #[cfg(test)]
    pub fn screenshot_view(&self) -> &ScreenshotView {
        &self.screenshot
    }

    fn change(&mut self, update: impl FnOnce(&mut View)) {
        let before = self.view.clone();
        update(&mut self.view);
        if self.view != before {
            self.out.view(&self.view);
        }
    }

    fn change_screenshot(&mut self, update: impl FnOnce(&mut ScreenshotView)) {
        let before = self.screenshot.clone();
        update(&mut self.screenshot);
        if self.screenshot != before {
            self.out.screenshot_view(&self.screenshot);
        }
    }

    fn note(&mut self, text: &str) {
        self.out.log(text);
        let text = text.to_string();
        self.change(|view| {
            view.note = Some(text);
            view.note_id += 1;
        });
    }

    fn screenshot_note(&mut self, text: &str) {
        self.out.log_screenshot(text);
        let text = text.to_string();
        self.change_screenshot(|view| {
            view.note = Some(text);
            view.note_id += 1;
        });
    }

    /// Ensures `cranvr-quest-recorder.jar` has been pushed to `serial` at least once in this session.
    fn ensure_prepared(&mut self, serial: &str) -> Result<(), String> {
        if self.prepared.contains(serial) {
            return Ok(());
        }
        self.device.prepare(serial).map_err(|e| format!("the push of the recorder: {e}"))?;
        self.prepared.insert(serial.to_string());
        Ok(())
    }

    /// Runs `verb` on the headset's recorder, re-pushing the helper jar once if a cached device
    /// lost `/data/local/tmp/cranvr-quest-recorder.jar` (for example after a headset reboot).
    fn run_recorder(&mut self, serial: &str, verb: &str) -> Result<(), String> {
        let was_cached = self.prepared.contains(serial);
        if !was_cached {
            self.device.prepare(serial).map_err(|e| format!("the push of the recorder: {e}"))?;
            self.prepared.insert(serial.to_string());
        }
        match self.device.recorder(serial, verb) {
            Ok(()) => Ok(()),
            Err(first) if was_cached => {
                self.prepared.remove(serial);
                if self.device.prepare(serial).is_ok() {
                    self.prepared.insert(serial.to_string());
                    if self.device.recorder(serial, verb).is_ok() {
                        return Ok(());
                    }
                    self.prepared.remove(serial);
                }
                Err(first)
            }
            Err(e) => {
                self.prepared.remove(serial);
                Err(e)
            }
        }
    }

    /// A look every 2 s: the cable, the disk, the sound's messages, and the recordings that wait to
    /// be saved.
    pub fn look(&mut self) {
        if let Some(started) = self.pending_async_shot {
            if started.elapsed() > Duration::from_secs(20) {
                self.pending_async_shot = None;
                self.change_screenshot(|view| view.capturing = false);
                self.screenshot_note("The screenshot timed out.");
            }
        }
        let headsets = self.device.headsets();
        let shot_blocked = self.blocked_screenshot(&headsets);
        self.change_screenshot(|view| view.blocked = shot_blocked);
        match self.active.as_mut() {
            Some(Active::Adb(running)) => {
                let messages = running.sound.messages();
                // adb that gives no answer says nothing of the cable
                let on_cable = headsets.as_ref().ok().map(|serials| serials.contains(&running.journal.serial));
                running.missing = match on_cable {
                    Some(false) => running.missing + 1,
                    Some(true) => 0,
                    None => running.missing,
                };
                let (missing, cable_out) = (running.missing, running.cable_out);
                for message in messages {
                    self.note(&message);
                }
                if missing >= OUT_LOOKS && !cable_out {
                    if let Some(Active::Adb(r)) = self.active.as_mut() {
                        r.cable_out = true;
                    }
                    self.note(CABLE_OUT);
                } else if on_cable == Some(true) && cable_out {
                    self.note(CABLE_BACK);
                    self.stop_adb();
                } else if let Some(free) = self.disk_short().filter(|_| on_cable == Some(true)) {
                    self.note(&format!("The Mac has only {} free: the recording stops", gigabytes(free)));
                    self.stop_adb();
                }
                return;
            }
            Some(Active::Mac { sound, stopping, .. }) => {
                let messages = sound.messages();
                let is_stopping = *stopping;
                for message in messages {
                    self.note(&message);
                }
                if !is_stopping {
                    if let Some(free) = self.disk_short() {
                        self.note(&format!("The Mac has only {} free: the recording stops", gigabytes(free)));
                        self.stop_mac();
                    }
                }
                return;
            }
            Some(Active::ScreenShare { sound, stopping, .. }) => {
                let messages = sound.messages();
                let is_stopping = *stopping;
                for message in messages {
                    self.note(&message);
                }
                if !is_stopping {
                    if let Some(free) = self.disk_short() {
                        self.note(&format!("The Mac has only {} free: the recording stops", gigabytes(free)));
                        self.stop_screen_share();
                    }
                }
                return;
            }
            None => {}
        }
        let blocked = self.blocked(&headsets);
        self.change(|view| view.blocked = blocked);
        if let Ok(serials) = &headsets {
            if let Some((dir, journal)) = self.waiting(serials).into_iter().next() {
                self.finish(&dir, journal);
            }
        }
    }

    /// A press of the gem, the hand menu's row or the window's button.
    pub fn press(&mut self, microphone: bool) {
        match &self.active {
            Some(Active::Adb(running)) => {
                if running.cable_out {
                    self.note(CABLE_OUT);
                } else {
                    self.stop_adb();
                }
                return;
            }
            Some(Active::Mac { stopping: true, .. } | Active::ScreenShare { stopping: true, .. }) => {
                return;
            }
            Some(Active::Mac { .. }) => {
                self.stop_mac();
                return;
            }
            Some(Active::ScreenShare { .. }) => {
                self.stop_screen_share();
                return;
            }
            None => {}
        }
        let headsets = self.device.headsets();
        if let Some(why) = self.blocked(&headsets) {
            self.note(&why);
            return;
        }
        match self.resolve_mode(&headsets) {
            EffectiveMode::HeadsetAdb => {
                // A recording that waits to be saved goes first: its headset's recorder may still run
                for (dir, journal) in self.waiting(headsets.as_deref().unwrap_or_default()) {
                    self.finish(&dir, journal);
                }
                match self.start(microphone) {
                    Ok(running) => {
                        self.out.log(&format!("started ({}, the headset's file {})", running.journal.name, running.journal.video.as_deref().unwrap_or("?")));
                        self.active = Some(Active::Adb(running));
                        self.change(|view| view.since = Some(Instant::now()));
                    }
                    Err(e) => self.note(&format!("The recording did not start: {e}")),
                }
            }
            EffectiveMode::Mac => self.start_mac(microphone, None),
            EffectiveMode::HeadsetScreenShare => self.start_screen_share(microphone),
        }
    }

    /// Starts a Mac-side cropped display MP4 recording of `bounds_uv` on display `stream`.
    pub fn start_crop(&mut self, stream: u8, bounds_uv: [f32; 4], microphone: bool) {
        if self.active.is_some() {
            self.note("Stop the current recording before starting a display crop recording.");
            return;
        }
        if !self.host.host_running {
            self.note("Start cranvr before recording a display crop.");
            return;
        }
        if let Some(free) = self.disk_short() {
            self.note(&format!("The Mac has {} free: a recording needs 5 GB", gigabytes(free)));
            return;
        }
        self.start_mac(microphone, Some((stream, bounds_uv)));
    }

    fn start_mac(&mut self, microphone: bool, crop: Option<(u8, [f32; 4])>) {
        let prefix = if crop.is_some() { "cranvr-crop" } else { "cranvr" };
        let name = free_named(&self.movies, prefix, &local_stamp());
        let dir = self.movies.join(format!(".{}", name.trim_end_matches(".mp4")));
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.note(&format!("The recording did not start: {}: {e}", dir.display()));
            return;
        }
        let sound = match self.device.start_sound(&dir, microphone) {
            Ok(sound) => sound,
            Err(e) => {
                remove_parts(&dir);
                self.note(&format!("The recording did not start: the sound's recording: {e}"));
                return;
            }
        };
        let raw_video = dir.join("mac-raw.mp4");
        if let Err(e) = self.device.mac_record_start(&raw_video, crop) {
            let mut sound = sound;
            sound.end(Duration::from_secs(2));
            remove_parts(&dir);
            self.note(&format!("The recording did not start: {e}"));
            return;
        }
        self.out.log(&format!("started Mac recording ({name}, crop: {crop:?})"));
        self.active = Some(Active::Mac { dir, raw_video, name, sound, stopping: false });
        self.change(|view| view.since = Some(Instant::now()));
    }

    fn stop_mac(&mut self) {
        if let Some(Active::Mac { stopping, .. }) = self.active.as_mut() {
            if *stopping {
                return;
            }
            *stopping = true;
        } else {
            return;
        }
        self.change(|view| {
            view.since = None;
            view.saving = true;
        });
        if let Err(e) = self.device.mac_record_stop() {
            self.abort_active_non_adb(&format!("The Mac recording did not stop cleanly: {e}"));
        }
    }

    fn start_screen_share(&mut self, microphone: bool) {
        let name = free_name(&self.movies, &local_stamp());
        let dir = self.movies.join(format!(".{}", name.trim_end_matches(".mp4")));
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.note(&format!("The recording did not start: {}: {e}", dir.display()));
            return;
        }
        let sound = match self.device.start_sound(&dir, microphone) {
            Ok(sound) => sound,
            Err(e) => {
                remove_parts(&dir);
                self.note(&format!("The recording did not start: the sound's recording: {e}"));
                return;
            }
        };
        let cmd = json!({
            "StartVideo": {
                "width": 1920,
                "height": 1080,
                "fps": 60,
                "bitrate_bps": 12_000_000,
            }
        });
        if let Err(e) = self.device.send_client_capture(&cmd) {
            let mut sound = sound;
            sound.end(Duration::from_secs(2));
            remove_parts(&dir);
            self.note(&format!("The recording did not start: {e}"));
            return;
        }
        self.out.log(&format!("started Headset Screen share recording ({name})"));
        self.active = Some(Active::ScreenShare { dir, name, sound, confirmed: false, stopping: false });
        self.change(|view| view.since = Some(Instant::now()));
    }

    fn stop_screen_share(&mut self) {
        if let Some(Active::ScreenShare { stopping, .. }) = self.active.as_mut() {
            if *stopping {
                return;
            }
            *stopping = true;
        } else {
            return;
        }
        self.change(|view| {
            view.since = None;
            view.saving = true;
        });
        if let Err(e) = self.device.send_client_capture(&json!("StopVideo")) {
            self.abort_active_non_adb(&format!("Could not stop Screen share recording: {e}"));
        }
    }

    /// Processes asynchronous Mac direct capture and headset client capture events emitted by `cranvr-host`.
    pub fn on_host_event(&mut self, event: Value) {
        match event["type"].as_str() {
            Some("mac_screenshot") => {
                self.pending_async_shot = None;
                if event["ok"] == true {
                    if let Some(path_str) = event["path"].as_str() {
                        self.record_saved_screenshot(PathBuf::from(path_str), "Saved");
                        return;
                    }
                }
                let msg = event["message"].as_str().unwrap_or("Mac screenshot failed");
                self.fail_screenshot(msg);
            }
            Some("mac_record") => match event["event"].as_str() {
                Some("error") => {
                    let msg = event["message"].as_str().unwrap_or("Mac recording failed");
                    self.abort_active_non_adb(&format!("The recording failed: {msg}"));
                }
                Some("stopped") => {
                    let Some(Active::Mac { dir, raw_video, name, mut sound, .. }) = self.active.take() else {
                        return;
                    };
                    if event["ok"] != true {
                        sound.end(Duration::from_secs(2));
                        remove_parts(&dir);
                        let msg = event["message"].as_str().unwrap_or("no frames captured");
                        self.change(|v| {
                            v.since = None;
                            v.saving = false;
                        });
                        self.note(&format!("The recording {name} was not saved: {msg}"));
                        return;
                    }
                    if let Some(first_ns) = event["first_frame_ns"].as_u64() {
                        sound.set_first_frame(first_ns);
                    }
                    sound.end(Duration::from_secs(5));
                    self.finalize_non_adb_video(&raw_video, &dir, &name);
                }
                _ => {}
            },
            Some("client_capture") => match event["event"].as_str() {
                Some("state") => {
                    if event["recording"] == true {
                        if let Some(Active::ScreenShare { sound, confirmed, .. }) = self.active.as_mut() {
                            if !*confirmed {
                                *confirmed = true;
                                sound.mark_start();
                            }
                        }
                    }
                }
                Some("video_ready") => {
                    let Some(raw_str) = event["path"].as_str() else { return };
                    let raw_path = PathBuf::from(raw_str);
                    let Some(Active::ScreenShare { dir, name, mut sound, .. }) = self.active.take() else {
                        // Orphaned screen-share file without an active session: keep it directly in Movies.
                        let name = free_name(&self.movies, &local_stamp());
                        let out = free_file(&self.movies, &name);
                        if std::fs::rename(&raw_path, &out).is_ok() {
                            self.record_saved_video(out, "Saved");
                        }
                        return;
                    };
                    sound.end(Duration::from_secs(5));
                    self.finalize_non_adb_video(&raw_path, &dir, &name);
                    let _ = std::fs::remove_file(&raw_path);
                }
                Some("saved") => {
                    let Some(path_str) = event["path"].as_str() else { return };
                    let path = PathBuf::from(path_str);
                    let origin = event["origin"].as_str().unwrap_or("");
                    let kind = event["kind"].as_str().unwrap_or("");
                    let verb = if origin == "library_sync" { "Synced" } else { "Saved" };
                    if kind == "screenshot" {
                        if origin == "screen_share" {
                            self.pending_async_shot = None;
                        }
                        self.record_saved_screenshot(path, verb);
                    } else if kind == "video" {
                        self.record_saved_video(path, verb);
                    }
                }
                Some("error") => {
                    let msg = event["message"].as_str().unwrap_or("headset capture failed");
                    let origin = event["origin"].as_str().unwrap_or("");
                    let kind = event["kind"].as_str().unwrap_or("");
                    if origin == "screen_share" && kind == "screenshot" {
                        self.pending_async_shot = None;
                        self.fail_screenshot(msg);
                    } else if origin == "screen_share" && kind == "video" {
                        self.abort_active_non_adb(&format!("The recording failed: {msg}"));
                    } else {
                        self.out.log(&format!("headset sync error: {msg}"));
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn finalize_non_adb_video(&mut self, raw_video: &Path, dir: &Path, name: &str) {
        self.change(|v| v.saving = true);
        let out = free_file(&self.movies, name);
        let made = dir.join("final.mp4");
        let saved = match self.device.make_final(raw_video, dir, &made) {
            Ok(numbers) if numbers["checked"] == true => {
                match std::fs::rename(&made, &out) {
                    Ok(()) => {
                        self.out.log(&format!("saved {} ({numbers})", out.display()));
                        Ok(out)
                    }
                    Err(e) => Err(format!("{}: {e}", out.display())),
                }
            }
            failed => {
                let why = match failed {
                    Ok(numbers) => format!("check failed ({numbers})"),
                    Err(e) => e,
                };
                self.out.log(&format!("mux fell back to raw video ({why})"));
                let _ = std::fs::remove_file(&made);
                std::fs::rename(raw_video, &out)
                    .or_else(|_| std::fs::copy(raw_video, &out).map(drop))
                    .map(|()| out)
                    .map_err(|e| format!("{e}"))
            }
        };
        remove_parts(dir);
        self.change(|v| {
            v.since = None;
            v.saving = false;
        });
        match saved {
            Ok(path) => self.record_saved_video(path, "Saved"),
            Err(e) => self.note(&format!("The recording {name} was not saved: {e}")),
        }
    }

    fn record_saved_video(&mut self, path: PathBuf, verb: &str) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let saved = path.clone();
        self.change(|view| view.saved = Some(saved));
        self.note(&format!("{verb}: {name}"));
        self.out.saved(&path);
    }

    fn record_saved_screenshot(&mut self, path: PathBuf, verb: &str) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let note = format!("{verb}: {name}");
        self.out.log_screenshot(&format!("{verb} screenshot {}", path.display()));
        self.out.log_screenshot(&note);
        let saved = path.clone();
        self.change_screenshot(|view| {
            view.capturing = false;
            view.saved = Some(saved);
            view.note = Some(note);
            view.note_id += 1;
        });
        self.out.saved(&path);
    }

    fn fail_screenshot(&mut self, reason: &str) {
        let note = format!("The screenshot failed: {reason}");
        self.out.log_screenshot(&note);
        self.change_screenshot(|view| {
            view.capturing = false;
            view.note = Some(note);
            view.note_id += 1;
        });
    }

    /// A press of the screenshot gem, the hand menu's Screenshot button, or the window's button.
    pub fn take_screenshot(&mut self) {
        if self.pending_async_shot.is_some() {
            return;
        }
        let headsets = self.device.headsets();
        let blocked = self.blocked_screenshot(&headsets);
        self.change_screenshot(|view| view.blocked = blocked.clone());
        if let Some(why) = blocked {
            self.screenshot_note(&why);
            return;
        }
        match self.resolve_mode(&headsets) {
            EffectiveMode::HeadsetAdb => {
                let Some(serial) = headsets.ok().and_then(|list| list.into_iter().next()) else {
                    self.screenshot_note("Screenshots need the headset on the USB cable with USB debugging");
                    return;
                };
                self.change_screenshot(|view| view.capturing = true);
                match self.capture_screenshot(&serial) {
                    Ok(path) => self.record_saved_screenshot(path, "Saved"),
                    Err(e) => self.fail_screenshot(&e),
                }
            }
            EffectiveMode::Mac => {
                if let Err(e) = std::fs::create_dir_all(&self.pictures) {
                    self.fail_screenshot(&format!("{}: {e}", self.pictures.display()));
                    return;
                }
                let out = free_prefixed_screenshot_file(&self.pictures, "cranvr-mac", &local_stamp(), "png");
                self.change_screenshot(|view| view.capturing = true);
                match self.device.mac_screenshot(&out, None) {
                    Ok(()) => self.pending_async_shot = Some(Instant::now()),
                    Err(e) => self.fail_screenshot(&e),
                }
            }
            EffectiveMode::HeadsetScreenShare => {
                self.change_screenshot(|view| view.capturing = true);
                let cmd = json!({"TakeScreenshot": {"width": 1920, "height": 1080}});
                match self.device.send_client_capture(&cmd) {
                    Ok(()) => self.pending_async_shot = Some(Instant::now()),
                    Err(e) => self.fail_screenshot(&e),
                }
            }
        }
    }

    fn capture_screenshot(&mut self, serial: &str) -> Result<PathBuf, String> {
        self.ensure_prepared(serial)?;
        let before = self.device.screenshots(serial).map_err(|e| format!("the headset's screenshots: {e}"))?;
        self.run_recorder(serial, "photo").map_err(|e| format!("the headset's recorder: {e}"))?;
        let file = self.wait_screenshot(serial, &before)?;
        std::fs::create_dir_all(&self.pictures).map_err(|e| format!("{}: {e}", self.pictures.display()))?;
        let ext = Path::new(&file.name)
            .extension()
            .and_then(|ext| ext.to_str())
            .filter(|ext| matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png"))
            .unwrap_or("jpg")
            .to_ascii_lowercase();
        let out = free_screenshot_file(&self.pictures, &local_stamp(), &ext);
        let part = self.pictures.join(format!(".{}.part", out.file_name().and_then(|n| n.to_str()).unwrap_or("cranvr-headset")));
        std::fs::remove_file(&part).ok();
        self.device.pull_screenshot(serial, &file, &part).map_err(|e| format!("the pull of the screenshot: {e}"))?;
        let pulled = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
        if pulled != file.bytes {
            std::fs::remove_file(&part).ok();
            return Err(format!("the pull of the screenshot gave {pulled} of {} bytes", file.bytes));
        }
        std::fs::rename(&part, &out).map_err(|e| format!("{}: {e}", out.display()))?;
        match self.device.remove_screenshot(serial, &file.name) {
            Ok(()) => self.out.log_screenshot(&format!("the headset's screenshot {} is deleted: the Mac's copy is saved", file.name)),
            Err(e) => self.out.log_screenshot(&format!("the headset keeps its screenshot {}: its delete failed ({e})", file.name)),
        }
        Ok(out)
    }

    /// Waits for a new or updated screenshot file to appear on the headset and hold its size.
    fn wait_screenshot(&self, serial: &str, before: &[ScreenshotFile]) -> Result<ScreenshotFile, String> {
        let started = Instant::now();
        let mut last: Option<ScreenshotFile> = None;
        let mut errors = 0u32;
        while started.elapsed() < SHOT_WAIT {
            self.device.wait(SHOT_POLL);
            let now = match self.device.screenshots(serial) {
                Ok(list) => {
                    errors = 0;
                    list
                }
                Err(e) => {
                    errors += 1;
                    if errors >= OUT_LOOKS {
                        return Err(format!("the headset's screenshots: {e}"));
                    }
                    continue;
                }
            };
            let candidate = now
                .into_iter()
                .filter(|file| file.bytes > 0)
                .filter(|file| {
                    !before.iter().any(|old| old.name == file.name && old.bytes == file.bytes && old.mtime == file.mtime)
                })
                .max_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.name.cmp(&b.name)));
            if let Some(file) = candidate {
                if last.as_ref().is_some_and(|prev| prev.name == file.name && prev.bytes == file.bytes) {
                    return Ok(file);
                }
                last = Some(file);
            }
        }
        if let Some(file) = last {
            return Ok(file);
        }
        Err(format!("the headset wrote no screenshot in {} s", SHOT_WAIT.as_secs()))
    }

    /// The app ends: the active recorder and sound stop cleanly.
    pub fn quit(&mut self) {
        match self.active.take() {
            Some(Active::Adb(mut running)) => {
                let stopped = self.device.recorder(&running.journal.serial, "stop");
                running.sound.end(Duration::from_secs(2));
                // A recorder that did not answer may still record: the next start looks at its file
                if stopped.is_ok() {
                    running.journal.phase = Phase::Stopped;
                    running.journal.write(&running.dir);
                }
                let how = match &stopped {
                    Ok(()) => "the headset's recorder stopped".to_string(),
                    Err(e) => format!("the headset's recorder did not answer ({e})"),
                };
                self.out.log(&format!("the app ends: {how}; the next start of cranvr saves {}", running.journal.name));
                self.change(|view| view.since = None);
            }
            Some(Active::Mac { dir, mut sound, name, .. }) => {
                let _ = self.device.mac_record_stop();
                sound.end(Duration::from_secs(2));
                remove_parts(&dir);
                self.out.log(&format!("the app ends: stopped Mac recording {name}"));
                self.change(|view| {
                    view.since = None;
                    view.saving = false;
                });
            }
            Some(Active::ScreenShare { dir, mut sound, name, .. }) => {
                let _ = self.device.send_client_capture(&json!("StopVideo"));
                sound.end(Duration::from_secs(2));
                remove_parts(&dir);
                self.out.log(&format!("the app ends: stopped Screen share recording {name}"));
                self.change(|view| {
                    view.since = None;
                    view.saving = false;
                });
            }
            None => {}
        }
    }

    fn disk_short(&self) -> Option<u64> {
        let free = self.device.free_bytes(&self.movies)?;
        (free < LEAST_FREE).then_some(free)
    }

    fn blocked(&self, headsets: &Result<Vec<String>, String>) -> Option<String> {
        match self.resolve_mode(headsets) {
            EffectiveMode::HeadsetAdb => self
                .device
                .unready()
                .or_else(|| match headsets {
                    Ok(serials) if serials.is_empty() => Some("Recording needs the headset on the USB cable with USB debugging".into()),
                    Ok(_) => None,
                    Err(e) => Some(e.clone()),
                })
                .or_else(|| self.disk_short().map(|free| format!("The Mac has {} free: a recording needs 5 GB", gigabytes(free)))),
            EffectiveMode::Mac => (!self.host.host_running)
                .then(|| "Start cranvr to record on the Mac".into())
                .or_else(|| self.disk_short().map(|free| format!("The Mac has {} free: a recording needs 5 GB", gigabytes(free)))),
            EffectiveMode::HeadsetScreenShare => (!self.host.host_running || !self.host.headset_connected)
                .then(|| "Connect the headset to use Screen share".into())
                .or_else(|| (!self.host.headset_screen_capture).then(|| "Update the cranvr app on the headset for Screen share".into()))
                .or_else(|| self.disk_short().map(|free| format!("The Mac has {} free: a recording needs 5 GB", gigabytes(free)))),
        }
    }

    fn blocked_screenshot(&self, headsets: &Result<Vec<String>, String>) -> Option<String> {
        let low_disk = || {
            let free = self.device.free_bytes(&self.pictures)?;
            (free < LEAST_FREE_SHOT).then(|| format!("The Mac has {} free: a screenshot needs 50 MB", megabytes(free)))
        };
        match self.resolve_mode(headsets) {
            EffectiveMode::HeadsetAdb => self
                .device
                .unready()
                .or_else(|| match headsets {
                    Ok(serials) if serials.is_empty() => Some("Screenshots need the headset on the USB cable with USB debugging".into()),
                    Ok(_) => None,
                    Err(e) => Some(e.clone()),
                })
                .or_else(low_disk),
            EffectiveMode::Mac => (!self.host.host_running)
                .then(|| "Start cranvr to take screenshots on the Mac".into())
                .or_else(low_disk),
            EffectiveMode::HeadsetScreenShare => (!self.host.host_running || !self.host.headset_connected)
                .then(|| "Connect the headset to use Screen share".into())
                .or_else(|| (!self.host.headset_screen_capture).then(|| "Update the cranvr app on the headset for Screen share".into()))
                .or_else(low_disk),
        }
    }

    /// The recordings that wait to be saved on the headsets of `serials`, oldest first
    fn waiting(&self, serials: &[String]) -> Vec<(PathBuf, Journal)> {
        let mut found: Vec<(PathBuf, Journal)> = std::fs::read_dir(&self.movies)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".cranvr-"))
            .filter_map(|entry| Some((entry.path(), Journal::read(&entry.path())?)))
            .filter(|(_, journal)| journal.phase != Phase::Failed && serials.contains(&journal.serial))
            .collect();
        found.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        found
    }

    /// The name of a video that is new against `before` or larger than it was, the new ones first
    fn grown(before: &[Video], now: &[Video]) -> Option<String> {
        let new = now.iter().filter(|video| !before.iter().any(|old| old.name == video.name)).max_by(|a, b| a.name.cmp(&b.name));
        let larger = now.iter().find(|video| before.iter().any(|old| old.name == video.name && video.bytes > old.bytes));
        new.or(larger).map(|video| video.name.clone())
    }

    /// The video that the headset's recorder writes now, with the list of videos
    fn growing(&self, serial: &str) -> Result<(Option<String>, Vec<Video>), String> {
        let now = self.device.videos(serial)?;
        Ok((now.iter().filter(|video| video.writing).map(|video| video.name.clone()).max(), now))
    }

    fn start(&mut self, microphone: bool) -> Result<Running, String> {
        let serial = self.device.headsets()?.into_iter().next().ok_or("Recording needs the headset on the USB cable with USB debugging")?;
        self.ensure_prepared(&serial)?;
        let (grows, before) = self.growing(&serial).map_err(|e| format!("the headset's videos: {e}"))?;
        if grows.is_some() {
            return Err(RECORDS_ALREADY.into());
        }
        let name = free_name(&self.movies, &local_stamp());
        let dir = self.movies.join(format!(".{}", name.trim_end_matches(".mp4")));
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut journal = Journal { name, serial: serial.clone(), before, video: None, phase: Phase::Running, attempts: 0 };
        journal.write(&dir);
        let mut sound = match self.device.start_sound(&dir, microphone) {
            Ok(sound) => sound,
            Err(e) => {
                remove_parts(&dir);
                return Err(format!("the sound's recording: {e}"));
            }
        };
        if let Err(e) = self.run_recorder(&serial, "start") {
            sound.end(Duration::from_secs(2));
            remove_parts(&dir);
            return Err(format!("the headset's recorder: {e}"));
        }
        sound.mark_start();
        // The start counts once the recorder writes its file
        let started = Instant::now();
        while started.elapsed() < START_WAIT {
            self.device.wait(POLL);
            let now = self.device.videos(&serial).unwrap_or_default();
            if let Some(video) = now.iter().filter(|video| video.writing).map(|video| video.name.clone()).max().or_else(|| Self::grown(&journal.before, &now)) {
                journal.video = Some(video);
                journal.write(&dir);
                return Ok(Running { dir, journal, sound, missing: 0, cable_out: false });
            }
        }
        self.device.recorder(&serial, "stop").ok();
        sound.end(Duration::from_secs(2));
        remove_parts(&dir);
        Err(format!("the headset's recorder answered but wrote no file in {} s", START_WAIT.as_secs()))
    }

    /// Stops the ADB recording and saves its file. The recording runs on when the headset's recorder
    /// still records after its stop failed.
    fn stop_adb(&mut self) {
        let Some(Active::Adb(mut running)) = self.active.take() else { return };
        let serial = running.journal.serial.clone();
        if let Err(e) = self.run_recorder(&serial, "stop") {
            // A recorder that stopped by itself, such as from the headset's own menu, has a whole file
            let grows = self.growing(&serial).map(|(grows, _)| grows.is_some()).unwrap_or(true);
            if grows {
                self.active = Some(Active::Adb(running));
                self.note(&format!("The recording runs on: the headset's recorder did not stop ({e}). Press again."));
                return;
            }
            self.out.log(&format!("the headset's recorder had stopped already ({e})"));
        }
        running.sound.end(Duration::from_secs(5));
        running.journal.phase = Phase::Stopped;
        running.journal.write(&running.dir);
        self.change(|view| view.since = None);
        self.finish(&running.dir, running.journal);
    }

    /// Saves the recording of the journal in `dir`, and tells the user.
    fn finish(&mut self, dir: &Path, mut journal: Journal) {
        self.change(|view| view.saving = true);
        let result = self.save(dir, &mut journal);
        self.change(|view| view.saving = false);
        match result {
            Ok((path, numbers)) => {
                remove_parts(dir);
                self.out.log(&format!("saved {} ({numbers})", path.display()));
                let saved = path.clone();
                self.change(|view| view.saved = Some(saved));
                self.note(&format!("Saved: {}", journal.name));
                self.out.saved(&path);
            }
            Err(Unsaved::Never(e)) => {
                remove_parts(dir);
                self.note(&format!("The recording {} was not saved: {e}", journal.name));
            }
            Err(Unsaved::Later(e)) => {
                journal.attempts += 1;
                if journal.attempts >= MOST_ATTEMPTS {
                    journal.phase = Phase::Failed;
                    self.note(&format!("The recording {} was not saved: {e}. Its parts stay in {}; the headset keeps its file.", journal.name, dir.display()));
                } else {
                    self.note(&format!("The recording {} is not saved yet: {e}. The app tries again.", journal.name));
                }
                journal.write(dir);
            }
        }
    }

    fn save(&mut self, dir: &Path, journal: &mut Journal) -> Result<(PathBuf, Value), Unsaved> {
        let serial = journal.serial.clone();
        if journal.phase == Phase::Running {
            // The app that started this recording ended without stopping the headset's recorder: a kill
            // or a crash. The recorder may still record.
            let (grows, now) = self.growing(&serial).map_err(later("the headset's videos"))?;
            if journal.video.is_none() {
                journal.video = Self::grown(&journal.before, &now);
            }
            if grows.is_some() {
                self.run_recorder(&serial, "stop").map_err(later("the stop of the headset's recorder"))?;
                self.out.log(&format!("the recording {} of an earlier start of cranvr: the headset's recorder still ran, and it stopped now", journal.name));
            } else {
                self.out.log(&format!("the recording {} of an earlier start of cranvr: the headset's recorder had stopped", journal.name));
            }
            journal.phase = Phase::Stopped;
            journal.write(dir);
        }
        let name = match journal.video.clone() {
            Some(name) => name,
            None => Self::grown(&journal.before, &self.device.videos(&serial).map_err(later("the headset's videos"))?).ok_or(Unsaved::Never("the headset holds no file of it".into()))?,
        };
        let video = self.whole(&serial, &name)?;
        let local = dir.join("headset.mp4");
        let part = dir.join("headset.mp4.part");
        std::fs::remove_file(&part).ok();
        self.device.pull(&serial, &video, &part).map_err(later("the pull of the headset's file"))?;
        let pulled = std::fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
        if pulled != video.bytes {
            return Err(Unsaved::Later(format!("the pull of the headset's file gave {pulled} of {} bytes", video.bytes)));
        }
        std::fs::rename(&part, &local).map_err(|e| Unsaved::Later(format!("{}: {e}", local.display())))?;
        let out = free_file(&self.movies, &journal.name);
        let made = dir.join("final.mp4");
        let numbers = match self.device.make_final(&local, dir, &made) {
            Ok(numbers) if numbers["checked"] == true => {
                std::fs::rename(&made, &out).map_err(|e| Unsaved::Later(format!("{}: {e}", out.display())))?;
                numbers
            }
            failed => {
                // The headset's own file is a whole recording with the headset's sound
                let why = match failed {
                    Ok(numbers) => format!("the final file did not pass its check ({numbers})"),
                    Err(e) => e,
                };
                std::fs::remove_file(&made).ok();
                std::fs::rename(&local, &out).map_err(|e| Unsaved::Later(format!("{}: {e}", out.display())))?;
                // Nothing checked that this copy plays: the headset keeps its own
                json!({"sound": {"source": "headset", "why": format!("the Mac's sound could not be added: {why}")}, "checked": false})
            }
        };
        if numbers["checked"] == true {
            match self.device.remove(&serial, &video.name) {
                Ok(()) => self.out.log(&format!("the headset's copy {} ({}) is deleted: the Mac's file passed its check", video.name, megabytes(video.bytes))),
                Err(e) => self.out.log(&format!("the headset keeps its copy {}: its delete failed ({e})", video.name)),
            }
        } else {
            self.out.log(&format!("the headset keeps its copy {}: no check passed the Mac's file", video.name));
        }
        Ok((out, numbers))
    }

    /// The headset's video `name` once its recorder has finished writing it: its header is whole and
    /// its size held for a look
    fn whole(&self, serial: &str, name: &str) -> Result<Video, Unsaved> {
        let started = Instant::now();
        let mut last: Option<Video> = None;
        while started.elapsed() < FILE_WAIT {
            let now = self.device.videos(serial).map_err(|e| Unsaved::Later(format!("the headset's videos: {e}")))?;
            let Some(video) = now.into_iter().find(|video| video.name == name) else {
                return Err(Unsaved::Never(format!("the headset's file {name} is gone")));
            };
            // The age of the last write grows with each look: the size alone tells a whole file
            if !video.writing && last.as_ref().is_some_and(|before| before.bytes == video.bytes) {
                return Ok(video);
            }
            last = Some(video);
            self.device.wait(POLL);
        }
        Err(Unsaved::Later(format!("the headset's file {name} still grew after {} s", FILE_WAIT.as_secs())))
    }
}

/// A line of the headset's list of videos, `SIZE MTIME xHEX NAME`, at the headset's time `now`
fn parse_video(line: &str, now: u64) -> Option<Video> {
    let mut parts = line.splitn(4, ' ');
    let (bytes, written, hex, name) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let hex = hex.strip_prefix('x')?;
    let header: Vec<u8> = (0..hex.len() / 2).filter_map(|at| u8::from_str_radix(hex.get(at * 2..at * 2 + 2)?, 16).ok()).collect();
    let age_s = now.saturating_sub(written.parse().ok()?);
    Some(Video { name: name.to_string(), bytes: bytes.parse().ok()?, writing: mp4_writing(&header) && age_s < WRITE_RECENT_S, age_s })
}

/// A line of the headset's list of screenshots, `SIZE MTIME NAME`
fn parse_screenshot(line: &str) -> Option<ScreenshotFile> {
    let mut parts = line.splitn(3, ' ');
    let (bytes, mtime, name) = (parts.next()?, parts.next()?, parts.next()?);
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some(ScreenshotFile { name: name.to_string(), bytes: bytes.parse().ok()?, mtime: mtime.parse().ok()? })
}

/// The shell line that deletes the video `name` in the folder `dir`. Only a plain name of an mp4
/// file counts: never a path elsewhere. Any app on the headset can name a file in the recorder's
/// folder. adb joins the words of `adb shell` with spaces, and the headset's shell reads the line
/// again. So the path goes as one quoted word, and no character of the name can end it.
fn remove_line(dir: &str, name: &str) -> Result<String, String> {
    if name.contains('/') || !name.ends_with(".mp4") {
        return Err(format!("{name} is no video of the headset's recorder"));
    }
    let path = format!("{dir}/{name}").replace('\'', r"'\''");
    Ok(format!("rm -- '{path}'"))
}

/// The shell line that deletes the screenshot `name` in `dir`. Only plain `.jpg`, `.jpeg`, or
/// `.png` file names count: never a path elsewhere.
fn remove_screenshot_line(dir: &str, name: &str) -> Result<String, String> {
    let lower = name.to_ascii_lowercase();
    let valid_ext = lower.ends_with(".jpg") || lower.ends_with(".jpeg") || lower.ends_with(".png");
    if name.contains('/') || !valid_ext {
        return Err(format!("{name} is no screenshot of the headset's recorder"));
    }
    let path = format!("{dir}/{name}").replace('\'', r"'\''");
    Ok(format!("rm -- '{path}'"))
}

/// A reason of a failure that a later try may not have
fn later(what: &'static str) -> impl Fn(String) -> Unsaved {
    move |e| Unsaved::Later(format!("{what}: {e}"))
}

/// `NAME.mp4`, or `NAME-2.mp4` and so on when the folder holds that name already
fn numbered(name: &str, count: u32) -> String {
    let stem = name.trim_end_matches(".mp4");
    if count == 1 { format!("{stem}.mp4") } else { format!("{stem}-{count}.mp4") }
}

/// The name of a new recording, `PREFIX-STAMP.mp4`, that neither a file nor the parts of another
/// recording use.
fn free_named(movies: &Path, prefix: &str, stamp: &str) -> String {
    (1..)
        .map(|count| numbered(&format!("{prefix}-{stamp}"), count))
        .find(|name| !movies.join(name).exists() && !movies.join(format!(".{}", name.trim_end_matches(".mp4"))).exists())
        .expect("a free name")
}

/// The name of a new recording, `cranvr-STAMP.mp4`, that neither a file nor the parts of another
/// recording use
fn free_name(movies: &Path, stamp: &str) -> String {
    free_named(movies, "cranvr", stamp)
}

/// The path of the final file `name`, or of `name-2` and so on when a file holds that name already
fn free_file(movies: &Path, name: &str) -> PathBuf {
    (1..).map(|count| movies.join(numbered(name, count))).find(|path| !path.exists()).expect("a free name")
}

/// The path of a new screenshot, `PREFIX-STAMP.EXT` (or `-2`, `-3`, ...).
fn free_prefixed_screenshot_file(pictures: &Path, prefix: &str, stamp: &str, ext: &str) -> PathBuf {
    (1u32..)
        .map(|count| {
            let name = if count == 1 {
                format!("{prefix}-{stamp}.{ext}")
            } else {
                format!("{prefix}-{stamp}-{count}.{ext}")
            };
            pictures.join(name)
        })
        .find(|path| !path.exists())
        .expect("a free screenshot name")
}

/// The path of a new headset screenshot, `cranvr-headset-STAMP.EXT` (or `-2`, `-3`, ...).
fn free_screenshot_file(pictures: &Path, stamp: &str, ext: &str) -> PathBuf {
    free_prefixed_screenshot_file(pictures, "cranvr-headset", stamp, ext)
}

fn gigabytes(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

fn megabytes(bytes: u64) -> String {
    format!("{:.0} MB", bytes as f64 / 1e6)
}

/// Deletes the parts of a recording and their folder. The parts may hold the room, so none stays.
fn remove_parts(dir: &Path) {
    let parts = [
        "headset.mp4", "headset.mp4.part", "mac-raw.mp4", "final.mp4", "sound.wav", "microphone.wav", "sound.json", "sound.json.part",
        "final-sound.wav", "final-sound.m4a", JOURNAL, "recording.json.part",
    ];
    for part in parts {
        std::fs::remove_file(dir.join(part)).ok();
    }
    std::fs::remove_dir(dir).ok();
}

/// The local time as YYYY-MM-DD-HHMMSS
fn local_stamp() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as libc::time_t).unwrap_or(0);
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r fills `parts` from `now`
    unsafe { libc::localtime_r(&now, &mut parts) };
    format!("{:04}-{:02}-{:02}-{:02}{:02}{:02}", parts.tm_year + 1900, parts.tm_mon + 1, parts.tm_mday, parts.tm_hour, parts.tm_min, parts.tm_sec)
}

// The app's one recorder on its own thread

enum Ask {
    // A test's press counts in `TOGGLES` and sends nothing
    #[cfg_attr(test, allow(dead_code))]
    Toggle { microphone: bool },
    #[cfg_attr(test, allow(dead_code))]
    StartCrop { stream: u8, bounds_uv: [f32; 4], microphone: bool },
    // A test's press counts in `SCREENSHOTS_TAKEN` and sends nothing
    #[cfg_attr(test, allow(dead_code))]
    Screenshot,
    #[cfg_attr(test, allow(dead_code))]
    Configure { source: CaptureSource, sync_headset_captures: bool },
    #[cfg_attr(test, allow(dead_code))]
    HostState(HostState),
    #[cfg_attr(test, allow(dead_code))]
    HostEvent(Value),
    /// The app ends: stop the active recorder cleanly
    Quit(Sender<()>),
}

static VIEW: Mutex<Option<View>> = Mutex::new(None);
static SCREENSHOT_VIEW: Mutex<Option<ScreenshotView>> = Mutex::new(None);
static ASK: OnceLock<Mutex<Sender<Ask>>> = OnceLock::new();

pub fn view() -> View {
    VIEW.lock().unwrap().clone().unwrap_or_default()
}

pub fn screenshot_view() -> ScreenshotView {
    SCREENSHOT_VIEW.lock().unwrap().clone().unwrap_or_default()
}

/// The presses of the window's Record button that a test saw
#[cfg(test)]
pub static TOGGLES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The presses of the window's Screenshot button that a test saw
#[cfg(test)]
pub static SCREENSHOTS_TAKEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Starts a recording, or stops the one that runs. `microphone` is the setting "Microphone in
/// recordings".
pub fn toggle(microphone: bool) {
    #[cfg(test)]
    {
        let _ = microphone;
        TOGGLES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(not(test))]
    {
        start_thread();
        if let Some(ask) = ASK.get() {
            ask.lock().unwrap().send(Ask::Toggle { microphone }).ok();
        }
    }
}

/// Starts a cropped display MP4 recording on the Mac for `bounds_uv` of display `stream`.
pub fn start_crop(stream: u8, bounds_uv: [f32; 4], microphone: bool) {
    #[cfg(test)]
    {
        let _ = (stream, bounds_uv, microphone);
        TOGGLES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(not(test))]
    {
        start_thread();
        if let Some(ask) = ASK.get() {
            ask.lock().unwrap().send(Ask::StartCrop { stream, bounds_uv, microphone }).ok();
        }
    }
}

/// Captures a screenshot using the configured capture source and saves it under `~/Pictures/cranvr`.
pub fn take_screenshot() {
    #[cfg(test)]
    {
        SCREENSHOTS_TAKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(not(test))]
    {
        start_thread();
        if let Some(ask) = ASK.get() {
            ask.lock().unwrap().send(Ask::Screenshot).ok();
        }
    }
}

/// Updates the active capture source and native capture auto-sync setting.
pub fn configure(source: CaptureSource, sync_headset_captures: bool) {
    #[cfg(test)]
    {
        let _ = (source, sync_headset_captures);
    }
    #[cfg(not(test))]
    {
        start_thread();
        if let Some(ask) = ASK.get() {
            ask.lock().unwrap().send(Ask::Configure { source, sync_headset_captures }).ok();
        }
    }
}

/// Updates the recorder with the running host and connected headset capabilities.
pub fn set_host_state(host_running: bool, headset_connected: bool, headset_screen_capture: bool, headset_media_sync: bool) {
    #[cfg(test)]
    {
        let _ = (host_running, headset_connected, headset_screen_capture, headset_media_sync);
    }
    #[cfg(not(test))]
    {
        start_thread();
        if let Some(ask) = ASK.get() {
            ask.lock()
                .unwrap()
                .send(Ask::HostState(HostState { host_running, headset_connected, headset_screen_capture, headset_media_sync }))
                .ok();
        }
    }
}

/// Delivers an asynchronous `mac_screenshot`, `mac_record`, or `client_capture` host status event.
pub fn on_host_event(event: Value) {
    #[cfg(test)]
    {
        let _ = event;
    }
    #[cfg(not(test))]
    {
        start_thread();
        if let Some(ask) = ASK.get() {
            ask.lock().unwrap().send(Ask::HostEvent(event)).ok();
        }
    }
}

/// Stops a recording that runs as the app ends: the headset's recorder and the sound stop, and the
/// next start of the app saves the recording. Waits up to 12 s.
pub fn stop_at_exit() {
    if !view().running() {
        return;
    }
    if let Some(ask) = ASK.get() {
        let (done, wait) = mpsc::channel();
        ask.lock().unwrap().send(Ask::Quit(done)).ok();
        wait.recv_timeout(Duration::from_secs(12)).ok();
    }
}

/// Tells the host the recording and screenshot state, as after a new start of the host.
pub fn announce() {
    backend::tell_host_recording(&view().to_headset());
    backend::tell_host_screenshot(&screenshot_view().to_headset());
}

/// Starts the thread, once. It looks at the cable and the disk every 2 s.
pub fn start_thread() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let (sender, receiver) = mpsc::channel();
        ASK.set(Mutex::new(sender)).ok();
        thread::Builder::new().name("cranvr-recorder".into()).spawn(move || run(&receiver)).ok();
    });
}

fn run(asks: &mpsc::Receiver<Ask>) {
    let mut recorder = Recorder::new(Real::default(), AppOut, movies_dir(), pictures_dir());
    recorder.look();
    loop {
        let ask = match asks.recv_timeout(LOOK_EVERY) {
            Ok(ask) => ask,
            Err(RecvTimeoutError::Timeout) => {
                recorder.look();
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        match ask {
            Ask::Toggle { microphone } => {
                let pressed = Instant::now();
                recorder.press(microphone);
                // Presses that came while a long save ran would start a recording that nobody asked for
                // now: the user presses again
                if pressed.elapsed() > LOOK_EVERY {
                    loop {
                        match asks.try_recv() {
                            Ok(Ask::Toggle { .. } | Ask::Screenshot | Ask::StartCrop { .. }) => continue,
                            Ok(Ask::Configure { source, sync_headset_captures }) => {
                                recorder.set_config(source, sync_headset_captures);
                            }
                            Ok(Ask::HostState(state)) => recorder.set_host_state(state),
                            Ok(Ask::HostEvent(ev)) => recorder.on_host_event(ev),
                            Ok(Ask::Quit(done)) => {
                                recorder.quit();
                                done.send(()).ok();
                                return;
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
            Ask::StartCrop { stream, bounds_uv, microphone } => {
                recorder.start_crop(stream, bounds_uv, microphone);
            }
            Ask::Screenshot => {
                recorder.take_screenshot();
                // Drop queued duplicate clicks accumulated while pulling the photo.
                while let Ok(next) = asks.try_recv() {
                    match next {
                        Ask::Screenshot => continue,
                        Ask::Toggle { microphone } => {
                            recorder.press(microphone);
                            break;
                        }
                        Ask::StartCrop { stream, bounds_uv, microphone } => {
                            recorder.start_crop(stream, bounds_uv, microphone);
                            break;
                        }
                        Ask::Configure { source, sync_headset_captures } => {
                            recorder.set_config(source, sync_headset_captures);
                        }
                        Ask::HostState(state) => recorder.set_host_state(state),
                        Ask::HostEvent(ev) => recorder.on_host_event(ev),
                        Ask::Quit(done) => {
                            recorder.quit();
                            done.send(()).ok();
                            return;
                        }
                    }
                }
            }
            Ask::Configure { source, sync_headset_captures } => {
                recorder.set_config(source, sync_headset_captures);
            }
            Ask::HostState(state) => recorder.set_host_state(state),
            Ask::HostEvent(ev) => recorder.on_host_event(ev),
            Ask::Quit(done) => {
                recorder.quit();
                done.send(()).ok();
                return;
            }
        }
    }
}

/// The app's state, log and notices
struct AppOut;

impl Out for AppOut {
    fn view(&self, view: &View) {
        *VIEW.lock().unwrap() = Some(view.clone());
        backend::tell_host_recording(&view.to_headset());
    }

    fn screenshot_view(&self, view: &ScreenshotView) {
        *SCREENSHOT_VIEW.lock().unwrap() = Some(view.clone());
        backend::tell_host_screenshot(&view.to_headset());
    }

    /// A line of the recording for the Log tab, also kept in `recordings.log` in the cranvr folder: a
    /// recording's numbers and its failures stay there after the app ends.
    fn log(&self, line: &str) {
        self.write_log("Recording", line);
    }

    fn log_screenshot(&self, line: &str) {
        self.write_log("Screenshot", line);
    }

    fn saved(&self, path: &Path) {
        backend::notify_saved(path);
    }
}

impl AppOut {
    fn write_log(&self, label: &str, line: &str) {
        let stamp = local_stamp();
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(config_dir().join("recordings.log")) {
            writeln!(file, "{stamp} {line}").ok();
        }
        backend::log(format!("{label}: {line}"));
    }
}

/// `~/Movies/cranvr`
pub fn movies_dir() -> PathBuf {
    std::env::var_os("CRANVR_RECORDINGS").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Movies/cranvr"))
}

/// `~/Pictures/cranvr`
pub fn pictures_dir() -> PathBuf {
    std::env::var_os("CRANVR_SCREENSHOTS").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Pictures/cranvr"))
}

/// The Mac and the headset as they are: adb, the host's binary and the disk
#[derive(Default)]
struct Real {
    /// Whether each device on the cable has the headset's own recorder, by its serial: a phone with
    /// cranvr's phone build has none
    has_recorder: Mutex<Vec<(String, bool)>>,
}

impl Real {
    /// The adb tool and the serials of the devices on the USB cable. The cable thread knows them. The
    /// app with no window runs no cable thread: it asks adb itself.
    fn cabled() -> Result<(PathBuf, Vec<String>), String> {
        const NO_ADB: &str = "Recording and screenshots need adb: press Add USB support in the Connection settings";
        if crate::usb::watching() {
            let status = crate::usb::status();
            let adb = status.adb.ok_or(NO_ADB)?;
            return Ok((adb, status.headsets.into_iter().map(|headset| headset.serial).collect()));
        }
        let adb = crate::usb::locate_adb().ok_or(NO_ADB)?;
        let listed = crate::usb::call(&adb, &["devices", "-l"], ADB_CALL).map(|text| crate::usb::parse_devices(&text)).unwrap_or_default();
        let serials = listed.into_iter().filter(|device| device.usb && device.state == crate::usb::DeviceState::Device).map(|device| device.serial).collect();
        Ok((adb, serials))
    }

    /// The adb tool, as the cable thread found it, or found here for the app with no window
    fn tool() -> Result<PathBuf, String> {
        let tool = if crate::usb::watching() { crate::usb::status().adb } else { crate::usb::locate_adb() };
        tool.ok_or_else(|| "Recording and screenshots need adb: press Add USB support in the Connection settings".to_string())
    }

    fn adb(serial: &str, args: &[&str], limit: Duration) -> Result<String, String> {
        let tool = Self::tool()?;
        let mut all = vec!["-s", serial];
        all.extend_from_slice(args);
        crate::usb::call(&tool, &all, limit)
    }

    /// The program for the headset: in the app bundle's Resources, or in the build folder
    fn program() -> Result<PathBuf, String> {
        let bundled = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.parent()?.join("Resources/cranvr-quest-recorder.jar")));
        let built = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target/quest-recorder/cranvr-quest-recorder.jar");
        [bundled, Some(built)].into_iter().flatten().find(|path| path.exists()).ok_or_else(|| "this build of cranvr has no recorder for the headset (scripts/build-quest-recorder.sh)".into())
    }

    /// A test makes the cable look pulled while the file `CRANVR_TEST_CABLE_OUT` names exists
    fn cable_out_in_test() -> bool {
        std::env::var_os("CRANVR_TEST_CABLE_OUT").is_some_and(|path| Path::new(&path).exists())
    }
}

impl Device for Real {
    fn unready(&self) -> Option<String> {
        Self::program().err()
    }

    fn headsets(&self) -> Result<Vec<String>, String> {
        let (adb, serials) = Self::cabled()?;
        if Self::cable_out_in_test() {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        for serial in serials {
            let known = self.has_recorder.lock().unwrap().iter().find(|(seen, _)| *seen == serial).map(|(_, has)| *has);
            let has = match known {
                Some(has) => has,
                None => {
                    let Ok(path) = crate::usb::call(&adb, &["-s", &serial, "shell", "pm", "path", RECORDER_APP], ADB_CALL) else { continue };
                    let has = path.contains("package:");
                    self.has_recorder.lock().unwrap().push((serial.clone(), has));
                    has
                }
            };
            if has {
                found.push(serial);
            }
        }
        Ok(found)
    }

    fn prepare(&self, serial: &str) -> Result<(), String> {
        Self::adb(serial, &["push", &Self::program()?.display().to_string(), ON_HEADSET], ADB_CALL).map(drop)
    }

    fn videos(&self, serial: &str) -> Result<Vec<Video>, String> {
        // A folder that does not exist yet holds no videos: the headset has recorded nothing yet. The
        // first line holds the headset's time, each other line a video's size, the time of its last
        // write, its first 64 bytes in hex and its name.
        let line = format!("date +now%s; cd {VIDEOS} 2> /dev/null && for f in *.mp4; do [ -e \"$f\" ] && echo \"$(stat -c '%s %Y' \"$f\") x$(head -c 64 \"$f\" | od -An -tx1 | tr -d ' \\n') $f\"; done; echo end");
        let listed = Self::adb(serial, &["shell", &line], ADB_CALL)?;
        if !listed.lines().any(|line| line.trim() == "end") {
            return Err(format!("the headset's list of videos ended early: {}", listed.trim()));
        }
        let now = listed.lines().find_map(|line| line.trim().strip_prefix("now")?.parse::<u64>().ok()).ok_or("the headset's list of videos has no time")?;
        Ok(listed.lines().filter_map(|line| parse_video(line.trim(), now)).collect())
    }

    fn screenshots(&self, serial: &str) -> Result<Vec<ScreenshotFile>, String> {
        let line = format!("cd {SCREENSHOTS} 2> /dev/null && for f in *.jpg *.jpeg *.png; do [ -e \"$f\" ] && echo \"$(stat -c '%s %Y' \"$f\") $f\"; done; echo end");
        let listed = Self::adb(serial, &["shell", &line], ADB_CALL)?;
        if !listed.lines().any(|line| line.trim() == "end") {
            return Err(format!("the headset's list of screenshots ended early: {}", listed.trim()));
        }
        Ok(listed.lines().filter_map(|line| parse_screenshot(line.trim())).collect())
    }

    /// Runs the program on the headset: `start`, `stop`, or `photo`
    fn recorder(&self, serial: &str, verb: &str) -> Result<(), String> {
        let line = format!("CLASSPATH={ON_HEADSET} app_process / dev.cranvr.recorder.Main {verb}");
        let answer = Self::adb(serial, &["shell", &line], ADB_CALL).map_err(|e| format!("adb: {e}"))?;
        let answer = answer.trim();
        match answer.strip_prefix("ok") {
            Some(_) => Ok(()),
            None => Err(answer.strip_prefix("error ").unwrap_or(answer).to_string()),
        }
    }

    fn pull(&self, serial: &str, video: &Video, to: &Path) -> Result<(), String> {
        let limit = ADB_CALL * (1 + u32::try_from(video.bytes / 10_000_000).unwrap_or(u32::MAX));
        Self::adb(serial, &["pull", &format!("{VIDEOS}/{}", video.name), &to.display().to_string()], limit).map(drop)
    }

    fn remove(&self, serial: &str, name: &str) -> Result<(), String> {
        Self::adb(serial, &["shell", &remove_line(VIDEOS, name)?], ADB_CALL).map(drop)
    }

    fn pull_screenshot(&self, serial: &str, file: &ScreenshotFile, to: &Path) -> Result<(), String> {
        let limit = ADB_CALL * (1 + u32::try_from(file.bytes / 10_000_000).unwrap_or(u32::MAX));
        Self::adb(serial, &["pull", &format!("{SCREENSHOTS}/{}", file.name), &to.display().to_string()], limit).map(drop)
    }

    fn remove_screenshot(&self, serial: &str, name: &str) -> Result<(), String> {
        Self::adb(serial, &["shell", &remove_screenshot_line(SCREENSHOTS, name)?], ADB_CALL).map(drop)
    }

    /// The free disk where the final files go. A test names a file that holds the number instead
    /// (`CRANVR_TEST_FREE_DISK`).
    fn free_bytes(&self, dir: &Path) -> Option<u64> {
        if let Some(path) = std::env::var_os("CRANVR_TEST_FREE_DISK") {
            return std::fs::read_to_string(path).ok()?.trim().parse().ok();
        }
        let existing = dir.ancestors().find(|dir| dir.exists())?;
        let c_path = std::ffi::CString::new(existing.as_os_str().as_encoded_bytes()).ok()?;
        let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: a plain query of the file system that holds `c_path`
        (unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) } == 0).then(|| u64::from(stats.f_bavail) * stats.f_frsize)
    }

    fn start_sound(&self, dir: &Path, microphone: bool) -> Result<Box<dyn Sound>, String> {
        let mut command = Command::new(backend::host_binary()?);
        command.arg("--record-sound").arg(dir);
        if microphone {
            command.arg("--microphone").arg(config_dir().join("microphone.pcm"));
        }
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
        let messages = Arc::new(Mutex::new(Vec::new()));
        if let Some(out) = child.stdout.take() {
            let messages = Arc::clone(&messages);
            thread::spawn(move || {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    if let Some(message) = line.strip_prefix("@cranvr ").and_then(|text| serde_json::from_str::<Value>(text).ok()).and_then(|v| v["message"].as_str().map(String::from)) {
                        messages.lock().unwrap().push(message);
                    }
                }
            });
        }
        Ok(Box::new(SoundProcess { child, messages }))
    }

    fn make_final(&self, video: &Path, dir: &Path, out: &Path) -> Result<Value, String> {
        let mux = Command::new(backend::host_binary()?).arg("--mux-recording").args([video, dir, out]).stderr(Stdio::null()).output().map_err(|e| format!("the final file: {e}"))?;
        let line = String::from_utf8_lossy(&mux.stdout).lines().filter_map(|line| line.strip_prefix("@cranvr ")).filter_map(|text| serde_json::from_str::<Value>(text).ok()).find(|v| v["type"] == "recording_file").unwrap_or(Value::Null);
        if line["ok"] != true {
            return Err(line["message"].as_str().unwrap_or("the final file was not made").to_string());
        }
        Ok(line["numbers"].clone())
    }

    fn wait(&self, time: Duration) {
        thread::sleep(time);
    }

    fn mac_screenshot(&self, out: &Path, crop: Option<(u8, [f32; 4])>) -> Result<(), String> {
        backend::tell_host_mac_screenshot(out, crop)
    }

    fn mac_record_start(&self, out: &Path, crop: Option<(u8, [f32; 4])>) -> Result<(), String> {
        backend::tell_host_mac_record_start(out, crop)
    }

    fn mac_record_stop(&self) -> Result<(), String> {
        backend::tell_host_mac_record_stop()
    }

    fn send_client_capture(&self, cmd: &Value) -> Result<(), String> {
        backend::tell_host_client_capture(cmd)
    }
}

/// The process that records the Mac's sound (`cranvr-host --record-sound`)
struct SoundProcess {
    child: Child,
    messages: Arc<Mutex<Vec<String>>>,
}

impl Sound for SoundProcess {
    fn mark_start(&mut self) {
        if let Some(input) = self.child.stdin.as_mut() {
            input.write_all(b"start\n").and_then(|()| input.flush()).ok();
        }
    }

    fn set_first_frame(&mut self, ns: u64) {
        if let Some(input) = self.child.stdin.as_mut() {
            input.write_all(format!("first_frame {ns}\n").as_bytes()).and_then(|()| input.flush()).ok();
        }
    }

    fn end(&mut self, limit: Duration) {
        // The end of its input ends the sound's recording, which then writes its files
        drop(self.child.stdin.take());
        let started = Instant::now();
        while started.elapsed() < limit {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        self.child.kill().ok();
        self.child.wait().ok();
    }

    fn messages(&mut self) -> Vec<String> {
        std::mem::take(&mut *self.messages.lock().unwrap())
    }
}

#[cfg(test)]
#[path = "tests/recorder.rs"]
mod tests;
