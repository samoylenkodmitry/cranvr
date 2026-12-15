//! Reusable shared-memory NVENC encoder implementing [`DesktopEncoder`] over
//! [`NvencClient::register_shm_slot`] and [`NvencClient::encode_shm_slot`].

use crate::desktop_backend::{DesktopEncoder, DesktopEncoderConfig, DesktopFrame};
use crate::nvenc_client::{NvencClient, NvencFormat, NvencInit, NvencSlot};
use cranvr_host_core::PixelFormat;
use std::fs::File;
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const SHM_SLOT_ID: u32 = 0;

/// Hardware desktop/window-crop encoder that opens an isolated UNIX socket connection to
/// `cranos_nvenc_worker` and streams linear 32-bit frames through one reusable shared-memory slot.
pub struct NvencDesktopEncoder {
    socket_path: PathBuf,
    timeout: Duration,
    session: Option<ActiveShmSession>,
}

struct ActiveShmSession {
    client: NvencClient,
    cfg: DesktopEncoderConfig,
    shm: ShmBuffer,
    frame_index: u64,
}

impl Drop for ActiveShmSession {
    fn drop(&mut self) {
        let _ = self.client.unregister_slot(SHM_SLOT_ID);
        let _ = self.client.close_session();
    }
}

impl NvencDesktopEncoder {
    /// Creates an encoder backed by the isolated NVENC worker at `socket_path`.
    pub fn new(socket_path: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            socket_path: socket_path.into(),
            timeout,
            session: None,
        }
    }

    fn open_session(&mut self, cfg: DesktopEncoderConfig) -> Result<(), String> {
        if cfg.width == 0 || cfg.height == 0 {
            return Err("desktop encoder requires non-zero dimensions".to_string());
        }
        let pitch = cfg
            .width
            .checked_mul(4)
            .ok_or_else(|| "desktop encoder width overflow".to_string())?;
        let mem_size = (pitch as usize)
            .checked_mul(cfg.height as usize)
            .ok_or_else(|| "desktop encoder buffer size overflow".to_string())?;
        // Drop any previous session before opening the replacement so the worker releases slots.
        self.session = None;
        let shm = ShmBuffer::allocate(mem_size)?;
        let mut client = NvencClient::connect(&self.socket_path, self.timeout)
            .map_err(|err| format!("connect NVENC worker: {err}"))?;
        let bitrate = cfg.bitrate_bps.clamp(500_000, u32::MAX as u64) as u32;
        let max_bitrate = bitrate.saturating_add(bitrate / 4);
        client
            .init(NvencInit {
                width: cfg.width,
                height: cfg.height,
                fps_num: cfg.fps.max(1),
                fps_den: 1,
                bitrate_bps: bitrate,
                max_bitrate_bps: max_bitrate,
                codec: cfg.codec,
                format: nvenc_format(cfg.format),
            })
            .map_err(|err| format!("init NVENC desktop session: {err}"))?;
        client
            .register_shm_slot(
                NvencSlot {
                    slot_id: SHM_SLOT_ID,
                    pitch,
                    mem_size: mem_size as u64,
                    offset: 0,
                },
                shm.raw_fd(),
            )
            .map_err(|err| format!("register NVENC SHM slot: {err}"))?;
        self.session = Some(ActiveShmSession {
            client,
            cfg,
            shm,
            frame_index: 0,
        });
        Ok(())
    }
}

impl DesktopEncoder for NvencDesktopEncoder {
    fn configure(&mut self, cfg: DesktopEncoderConfig) -> Result<(), String> {
        if let Some(session) = self.session.as_mut() {
            if session.cfg.width == cfg.width
                && session.cfg.height == cfg.height
                && session.cfg.codec == cfg.codec
                && session.cfg.format == cfg.format
            {
                if session.cfg.bitrate_bps != cfg.bitrate_bps || session.cfg.fps != cfg.fps {
                    let bitrate = cfg.bitrate_bps.clamp(500_000, u32::MAX as u64) as u32;
                    let max_bitrate = bitrate.saturating_add(bitrate / 4);
                    session
                        .client
                        .reconfigure(bitrate, max_bitrate, cfg.fps.max(1), 1)
                        .map_err(|err| format!("reconfigure NVENC desktop session: {err}"))?;
                    session.cfg = cfg;
                }
                return Ok(());
            }
        }
        self.open_session(cfg)
    }

    fn encode_frame(
        &mut self,
        frame: &DesktopFrame,
        crop: Option<[u32; 4]>,
        force_idr: bool,
        bitstream_out: &mut Vec<u8>,
    ) -> Result<(), String> {
        let [cx, cy, cw, ch] = crop.unwrap_or([0, 0, frame.width, frame.height]);
        if cw == 0 || ch == 0 {
            return Err("empty encode rect".to_string());
        }
        let max_x = cx
            .checked_add(cw)
            .ok_or_else(|| "crop x overflow".to_string())?;
        let max_y = cy
            .checked_add(ch)
            .ok_or_else(|| "crop y overflow".to_string())?;
        if max_x > frame.width || max_y > frame.height {
            return Err("crop rect exceeds frame bounds".to_string());
        }
        let min_stride = (frame.width as usize)
            .checked_mul(4)
            .ok_or_else(|| "frame stride overflow".to_string())?;
        if frame.stride < min_stride {
            return Err("frame stride is smaller than width * 4".to_string());
        }
        let needed_src = frame
            .stride
            .checked_mul(frame.height as usize)
            .ok_or_else(|| "frame buffer size overflow".to_string())?;
        if frame.pixels.len() < needed_src {
            return Err("frame pixel buffer is truncated".to_string());
        }

        let needs_reopen = match self.session.as_ref() {
            Some(s) => s.cfg.width != cw || s.cfg.height != ch || s.cfg.format != frame.format,
            None => true,
        };
        if needs_reopen {
            let mut next = self
                .session
                .as_ref()
                .map(|s| s.cfg)
                .ok_or_else(|| "NVENC desktop encoder was not configured".to_string())?;
            next.width = cw;
            next.height = ch;
            next.format = frame.format;
            self.open_session(next)?;
        }

        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "NVENC desktop encoder session unavailable".to_string())?;
        let dst_pitch = (cw as usize) * 4;
        let src_x_off = (cx as usize) * 4;
        let dst = session.shm.as_mut_slice();
        for row in 0..ch as usize {
            let src_start = (cy as usize + row) * frame.stride + src_x_off;
            let dst_start = row * dst_pitch;
            dst[dst_start..dst_start + dst_pitch]
                .copy_from_slice(&frame.pixels[src_start..src_start + dst_pitch]);
        }

        let frame_index = session.frame_index;
        session.frame_index = session.frame_index.wrapping_add(1);
        let encode_res = session.client.encode_shm_slot(
            SHM_SLOT_ID,
            frame_index,
            force_idr || frame_index == 0,
            bitstream_out,
        );
        if let Err(err) = encode_res {
            // Invalidate the broken socket so the next configure/frame reconnects cleanly.
            self.session = None;
            return Err(format!("NVENC SHM encode failed: {err}"));
        }
        Ok(())
    }
}

fn nvenc_format(format: PixelFormat) -> NvencFormat {
    match format {
        PixelFormat::Bgrx8 => NvencFormat::Bgra8,
        PixelFormat::Rgbx8 => NvencFormat::Rgba8,
    }
}

/// Owned, page-mapped shared-memory buffer passed to `cranos_nvenc_worker` via `SCM_RIGHTS`.
struct ShmBuffer {
    _file: File,
    ptr: NonNull<u8>,
    len: usize,
}

// `ShmBuffer` exclusively owns its mmap region and backing descriptor.
unsafe impl Send for ShmBuffer {}

impl ShmBuffer {
    fn allocate(len: usize) -> Result<Self, String> {
        let (file, sealable) = create_shm_file()?;
        file.set_len(len as u64)
            .map_err(|err| format!("size SHM slot to {len} bytes: {err}"))?;
        if sealable {
            seal_shm_size(&file)?;
        }
        // SAFETY: `file` is a valid open descriptor sized to `len` bytes; we check `MAP_FAILED`
        // immediately and unmap the exact `(ptr, len)` pair in `Drop`.
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(format!(
                "mmap SHM slot ({len} bytes): {}",
                std::io::Error::last_os_error()
            ));
        }
        let ptr = NonNull::new(mapped.cast::<u8>())
            .ok_or_else(|| "mmap returned null pointer".to_string())?;
        Ok(Self {
            _file: file,
            ptr,
            len,
        })
    }

    fn raw_fd(&self) -> i32 {
        self._file.as_raw_fd()
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `ptr` points to a valid writable `MAP_SHARED` mapping of `len` bytes owned
        // exclusively by `self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        // SAFETY: `ptr` and `len` come from a successful `mmap` in `ShmBuffer::allocate`.
        unsafe {
            let _ = libc::munmap(self.ptr.as_ptr().cast::<libc::c_void>(), self.len);
        }
    }
}

fn seal_shm_size(_file: &File) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        // Lock the memfd size before passing it to the NVENC worker so the worker can validate
        // F_SEAL_SHRINK and safely mmap it without risking SIGBUS.
        let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        // SAFETY: `_file` is a valid `MFD_ALLOW_SEALING` memfd owned by this process.
        let rc = unsafe { libc::fcntl(_file.as_raw_fd(), libc::F_ADD_SEALS, seals) };
        if rc != 0 {
            return Err(format!(
                "seal SHM slot memfd: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn create_shm_file() -> Result<(File, bool), String> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: static nul-terminated name string; returned fd is checked >= 0 before wrapping.
        let fd = unsafe {
            libc::memfd_create(
                c"cranvr-desktop-slot".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if fd >= 0 {
            // SAFETY: `fd` is a newly created descriptor owned by this function.
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            return Ok((File::from(owned), true));
        }
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("cranvr-shm-slot-{pid}-{seq}.bin"));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|err| format!("create SHM backing file: {err}"))?;
    let _ = std::fs::remove_file(&path);
    Ok((file, false))
}
