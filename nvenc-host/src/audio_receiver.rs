//! Receives raw 48 kHz 16-bit interleaved stereo PCM datagrams over a local Unix datagram socket
//! and forwards them to the active Quest headset session as `HostDatagram::Audio`.
//!
//! Keeping capture out-of-process over `SOCK_DGRAM` lets `cranvr-nvenc-host` stay pure Rust with
//! no C audio library dependency while the guest's ALSA loopback capture helper pushes 5 ms
//! (240-frame, 960-byte) chunks directly into the active session.

use crate::stream_server::AudioSlot;
use std::io;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Stereo sample rate expected on the PCM socket (`48 kHz`, matching `AudioFormat::HOST_CAPTURE`).
pub const AUDIO_SAMPLE_RATE: u32 = cranvr_proto::message::AudioFormat::HOST_CAPTURE.sample_rate;
/// Stereo channel count expected on the PCM socket.
pub const AUDIO_CHANNELS: usize = 2;
/// Bytes per interleaved 16-bit stereo frame (`2 ch * 2 B`).
pub const AUDIO_BYTES_PER_FRAME: usize = AUDIO_CHANNELS * 2;
/// Default frames per `HostDatagram::Audio` packet (`240 frames = 5 ms = 960 B`).
pub const AUDIO_FRAMES_PER_DATAGRAM: usize = 240;

const MAX_RECV_BYTES: usize = 8192;

/// Background Unix datagram receiver forwarding guest PCM frames to the active headset session.
pub struct AudioReceiver {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    datagrams_in: Arc<AtomicU64>,
    frames_forwarded: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl AudioReceiver {
    /// Binds a Unix `SOCK_DGRAM` socket at `path` and spawns the forwarding thread.
    pub fn bind(path: impl AsRef<Path>, slot: AudioSlot) -> io::Result<Self> {
        Self::forward(path, move |pcm| slot.send_pcm(pcm))
    }

    pub(crate) fn forward(
        path: impl AsRef<Path>,
        mut send_pcm: impl FnMut(&[u8]) -> usize + Send + 'static,
    ) -> io::Result<Self> {
        let socket_path = path.as_ref().to_path_buf();
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }
        let sock = UnixDatagram::bind(&socket_path)?;
        sock.set_read_timeout(Some(Duration::from_millis(50)))?;

        let stop = Arc::new(AtomicBool::new(false));
        let datagrams_in = Arc::new(AtomicU64::new(0));
        let frames_forwarded = Arc::new(AtomicU64::new(0));

        let stop_bg = Arc::clone(&stop);
        let dgs_bg = Arc::clone(&datagrams_in);
        let frames_bg = Arc::clone(&frames_forwarded);
        let thread = thread::Builder::new()
            .name("cranvr-nvenc-audio-rx".into())
            .spawn(move || {
                let mut buf = [0u8; MAX_RECV_BYTES];
                while !stop_bg.load(Ordering::Acquire) {
                    match sock.recv(&mut buf) {
                        Ok(n) if n >= AUDIO_BYTES_PER_FRAME => {
                            dgs_bg.fetch_add(1, Ordering::Relaxed);
                            let aligned = n - (n % AUDIO_BYTES_PER_FRAME);
                            let sent = send_pcm(&buf[..aligned]);
                            if sent > 0 {
                                frames_bg.fetch_add(sent as u64, Ordering::Relaxed);
                            }
                        }
                        Ok(_) => {}
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::Interrupted
                            ) => {}
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            socket_path,
            stop,
            datagrams_in,
            frames_forwarded,
            thread: Some(thread),
        })
    }

    /// Returns the bound Unix datagram socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Total PCM datagrams received on the local socket.
    pub fn datagrams_received(&self) -> u64 {
        self.datagrams_in.load(Ordering::Relaxed)
    }

    /// Total stereo audio frames forwarded to connected headsets.
    pub fn frames_forwarded(&self) -> u64 {
        self.frames_forwarded.load(Ordering::Relaxed)
    }
}

impl Drop for AudioReceiver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}
