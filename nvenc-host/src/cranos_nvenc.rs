//! CranOS app-guest side-channel client (`0xD000_5000` `/dev/hvc*`) for zero-copy hardware NVENC.
//!
//! Unlike [`crate::NvencClient`], which runs inside the host/GPU-service namespace and passes
//! `OPAQUE_FD` handles over a local UNIX socket (`SCM_RIGHTS`), an isolated CranOS Linux app guest
//! has no direct GPU driver or cross-VM file descriptors. Instead, it identifies its own Venus
//! swapchain buffers by guest `virtio-gpu` `res_handle` (`DRM_IOCTL_VIRTGPU_RESOURCE_INFO`) and
//! exchanges bounded binary `"CNVG"` frames with CranOS over a raw-mode `virtio-console` device.
//! CranOS verifies `ClientGrant` ownership and immutable `resource_incarnation`, returns a
//! monotonic `slot_generation` per bind, forwards `OP_NVENC_*` to the GPU-service micro-VM, and
//! routes verified Annex B frames either to this guest or directly to the host VR session.

use crate::nvenc_client::{
    EncodeOutput, NvencError, NvencInit, NvencSession, NvencSlot, FLAG_FORCE_IDR, MAX_BITSTREAM,
    MAX_SLOTS,
};
use cranos_runtime::nvenc_bridge::{GUEST_OP_ENCODE_TO_VR_BUS, NVENC_FLAG_SUBMIT_VR_BUS};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// Wire magic `"CNVG"` (`0x434E_5647`), distinct from the host UNIX worker `"CNVE"` magic so an
/// accidental wrong device or port fails the `OP_HELLO` handshake closed.
pub const CRANOS_NVENC_GUEST_MAGIC: u32 = 0x434E_5647;
/// Wire protocol version for the CranOS guest NVENC side channel.
pub const CRANOS_NVENC_GUEST_VERSION: u16 = 1;
/// Fixed header byte size matching CranOS's `nvenc_bridge` framing.
pub const CRANOS_NVENC_HDR_LEN: usize = 24;

/// Guest-to-host NVENC side-channel opcodes.
pub const OP_HELLO: u16 = 1;
pub const OP_INIT: u16 = 2;
pub const OP_BIND_RESOURCE: u16 = 3;
pub const OP_ENCODE_SLOT: u16 = 4;
pub const OP_UNBIND_SLOT: u16 = 5;
pub const OP_SHUTDOWN: u16 = 6;

const STATUS_INVALID: u32 = 1;
const STATUS_BUSY: u32 = 3;
const STATUS_CAPACITY: u32 = 5;

/// Status code returned by CranOS when a slot's `slot_generation` was invalidated by resource
/// destruction, recreation, or session reset.
pub const STATUS_STALE_SLOT: u32 = 4;

const HELLO_RESP_LEN: usize = 16;
const BIND_RESP_LEN: usize = 8;
const ENCODE_RESP_LEN: usize = 24;

/// Capabilities reported by CranOS during the `OP_HELLO` raw-TTY handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CranosNvencHello {
    pub max_slots: u32,
    pub max_bitstream_bytes: u32,
    pub nvenc_available: bool,
}

/// Byte transport used by [`CranosNvencClient`] with optional absolute per-RPC deadlines.
pub trait CranosTransport: Read + Write {
    /// Default total deadline budget for one request-and-reply RPC, if bounded.
    fn rpc_timeout(&self) -> Option<Duration> {
        None
    }

    /// Sets or clears the active absolute deadline shared across every write and read of one RPC.
    fn set_deadline(&mut self, _deadline: Option<Instant>) {}
}

impl CranosTransport for std::os::unix::net::UnixStream {}
impl CranosTransport for File {}

/// Polling I/O adapter for a raw-mode character device (`/dev/hvc0`, PTY) with bounded deadlines.
pub struct RawDeviceIo {
    file: File,
    timeout: Duration,
    deadline: Option<Instant>,
}

impl RawDeviceIo {
    /// Opens `path`, configures raw TTY mode (`cfmakeraw` + post-check if it is a TTY), and wraps
    /// it with bounded `poll()` read/write timeouts.
    pub fn open(path: impl AsRef<Path>, timeout: Duration) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(path)?;
        configure_raw_tty(file.as_raw_fd())?;
        Ok(Self { file, timeout, deadline: None })
    }

    /// Wraps an already open file descriptor (e.g., a PTY slave in tests), verifying raw TTY mode.
    pub fn from_file(file: File, timeout: Duration) -> io::Result<Self> {
        configure_raw_tty(file.as_raw_fd())?;
        Ok(Self { file, timeout, deadline: None })
    }

    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self { file: self.file.try_clone()?, timeout: self.timeout, deadline: None })
    }

    fn effective_deadline(&self) -> Instant {
        self.deadline.unwrap_or_else(|| Instant::now() + self.timeout)
    }
}

impl CranosTransport for RawDeviceIo {
    fn rpc_timeout(&self) -> Option<Duration> {
        Some(self.timeout)
    }

    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }
}

impl Read for RawDeviceIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let deadline = self.effective_deadline();
        poll_fd_until(self.file.as_raw_fd(), libc::POLLIN, deadline)?;
        self.file.read(buf)
    }
}

impl Write for RawDeviceIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let deadline = self.effective_deadline();
        poll_fd_until(self.file.as_raw_fd(), libc::POLLOUT, deadline)?;
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn poll_fd_until(fd: RawFd, events: libc::c_short, deadline: Instant) -> io::Result<()> {
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "CranOS NVENC side channel timed out",
            ));
        }
        let wait_ms = rem.as_millis().min(i32::MAX as u128).max(1) as libc::c_int;
        let mut pfd = libc::pollfd { fd, events, revents: 0 };
        let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            continue;
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "CranOS NVENC side channel error",
            ));
        }
        if (pfd.revents & (events | libc::POLLHUP)) != 0 {
            return Ok(());
        }
    }
}

fn configure_raw_tty(fd: RawFd) -> io::Result<()> {
    let mut tio: libc::termios = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::tcgetattr(fd, &mut tio) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::ENOTTY | libc::EINVAL)) {
            return Ok(());
        }
        return Err(err);
    }
    unsafe { libc::cfmakeraw(&mut tio) };
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &tio) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::tcflush(fd, libc::TCIOFLUSH) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut verify: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut verify) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let bad_lflag = libc::ECHO | libc::ICANON | libc::ISIG;
    let bad_iflag = libc::IXON | libc::ICRNL;
    let bad_oflag = libc::OPOST;
    if (verify.c_lflag & bad_lflag) != 0
        || (verify.c_iflag & bad_iflag) != 0
        || (verify.c_oflag & bad_oflag) != 0
    {
        return Err(io::Error::other(
            "failed to verify raw TTY attributes on CranOS NVENC device",
        ));
    }
    Ok(())
}

/// Guest-side NVENC client speaking CranOS's `"CNVG"` v1 framed side channel.
pub struct CranosNvencClient<T: CranosTransport = RawDeviceIo> {
    io: T,
    seq: u64,
    broken: bool,
    hello: CranosNvencHello,
    slot_generations: [u64; MAX_SLOTS as usize],
}

impl CranosNvencClient<RawDeviceIo> {
    /// Opens a CranOS `virtio-console` device (e.g. `/dev/hvc0`), verifies raw TTY framing, and
    /// performs the `OP_HELLO` identity handshake.
    pub fn open_device(path: impl AsRef<Path>, timeout: Duration) -> Result<Self, NvencError> {
        let dev = RawDeviceIo::open(path, timeout)?;
        Self::from_io(dev)
    }
}

enum Delivery<'a> {
    Guest(&'a mut Vec<u8>),
    Host {
        frame: &'a crate::GameFrame,
        eye_poses: [cranvr_proto::wire::Pose; 2],
        target_display_ns: u64,
    },
}

impl<T: CranosTransport> CranosNvencClient<T> {
    /// Wraps an arbitrary byte stream and immediately runs the `OP_HELLO` identity handshake.
    pub fn from_io(io: T) -> Result<Self, NvencError> {
        let mut client = Self {
            io,
            seq: 0,
            broken: false,
            hello: CranosNvencHello {
                max_slots: 0,
                max_bitstream_bytes: 0,
                nvenc_available: false,
            },
            slot_generations: [0; MAX_SLOTS as usize],
        };
        let hello = client.with_rpc_deadline(|this| this.handshake())?;
        if !hello.nvenc_available || hello.max_slots == 0 || hello.max_bitstream_bytes == 0 {
            client.invalidate();
            return Err(NvencError::Malformed("CranOS NVENC service reported unavailable"));
        }
        client.hello = hello;
        Ok(client)
    }

    fn with_rpc_deadline<R>(
        &mut self,
        op: impl FnOnce(&mut Self) -> Result<R, NvencError>,
    ) -> Result<R, NvencError> {
        let deadline = self.io.rpc_timeout().map(|t| Instant::now() + t);
        self.io.set_deadline(deadline);
        let result = op(self);
        self.io.set_deadline(None);
        result
    }

    /// Capabilities negotiated during the initial `OP_HELLO` handshake.
    pub fn hello(&self) -> CranosNvencHello {
        self.hello
    }

    /// Binds guest `virtio-gpu` resource handle `res_handle` into NVENC swapchain `slot.slot_id`
    /// and stores the host-assigned immutable `slot_generation`.
    pub fn bind_resource(&mut self, slot: NvencSlot, res_handle: u32) -> Result<u64, NvencError> {
        if slot.slot_id >= self.effective_max_slots() {
            return Err(NvencError::InvalidSlot(slot.slot_id));
        }
        if res_handle == 0 || slot.mem_size == 0 || slot.offset >= slot.mem_size {
            return Err(NvencError::Malformed("invalid NVENC resource handle or memory bounds"));
        }
        let mut payload = [0u8; 32];
        payload[0..4].copy_from_slice(&res_handle.to_le_bytes());
        payload[4..8].copy_from_slice(&slot.slot_id.to_le_bytes());
        payload[8..12].copy_from_slice(&slot.pitch.to_le_bytes());
        payload[12..16].copy_from_slice(&0u32.to_le_bytes());
        payload[16..24].copy_from_slice(&slot.mem_size.to_le_bytes());
        payload[24..32].copy_from_slice(&slot.offset.to_le_bytes());
        self.with_rpc_deadline(|this| {
            let seq = this.send_req(OP_BIND_RESOURCE, &payload)?;
            let mut body = Vec::new();
            this.recv_reply(OP_BIND_RESOURCE, seq, BIND_RESP_LEN, &mut body)?;
            if body.len() != BIND_RESP_LEN {
                this.invalidate();
                return Err(NvencError::Malformed("BIND_RESOURCE reply length mismatch"));
            }
            let slot_gen = u64::from_le_bytes(body[0..8].try_into().unwrap());
            if slot_gen == 0 {
                this.invalidate();
                return Err(NvencError::Malformed("BIND_RESOURCE returned zero slot_generation"));
            }
            this.slot_generations[slot.slot_id as usize] = slot_gen;
            Ok(slot_gen)
        })
    }

    /// Returns the currently tracked immutable `slot_generation` for `slot_id`, if bound.
    pub fn slot_generation(&self, slot_id: u32) -> Option<u64> {
        let g = *self.slot_generations.get(slot_id as usize)?;
        (g != 0).then_some(g)
    }

    fn effective_max_slots(&self) -> u32 {
        self.hello.max_slots.min(MAX_SLOTS)
    }

    fn max_bitstream_limit(&self) -> usize {
        (self.hello.max_bitstream_bytes as usize).min(MAX_BITSTREAM)
    }

    fn invalidate(&mut self) {
        self.broken = true;
        self.slot_generations.fill(0);
    }

    fn handshake(&mut self) -> Result<CranosNvencHello, NvencError> {
        let seq = self.send_req(OP_HELLO, &[])?;
        let mut body = Vec::new();
        self.recv_reply(OP_HELLO, seq, HELLO_RESP_LEN, &mut body)?;
        if body.len() != HELLO_RESP_LEN {
            self.invalidate();
            return Err(NvencError::Malformed("OP_HELLO reply length mismatch"));
        }
        let max_slots = u32::from_le_bytes(body[0..4].try_into().unwrap());
        let max_bitstream_bytes = u32::from_le_bytes(body[4..8].try_into().unwrap());
        let nvenc_available = u32::from_le_bytes(body[8..12].try_into().unwrap()) != 0;
        let reserved = u32::from_le_bytes(body[12..16].try_into().unwrap());
        if reserved != 0 {
            self.invalidate();
            return Err(NvencError::Malformed("OP_HELLO reserved field non-zero"));
        }
        Ok(CranosNvencHello {
            max_slots,
            max_bitstream_bytes,
            nvenc_available,
        })
    }

    /// The host keeps the compressed frame and returns only completion metadata.
    pub fn encode_to_vr_bus(
        &mut self,
        frame: &crate::GameFrame,
        eye_poses: [cranvr_proto::wire::Pose; 2],
        target_display_ns: u64,
        force_idr: bool,
    ) -> Result<EncodeOutput, NvencError> {
        self.encode(
            frame.slot(),
            frame.number,
            force_idr,
            Delivery::Host {
                frame,
                eye_poses,
                target_display_ns,
            },
        )
    }

    fn encode(
        &mut self,
        slot_id: u32,
        frame_index: u64,
        force_idr: bool,
        delivery: Delivery<'_>,
    ) -> Result<EncodeOutput, NvencError> {
        if slot_id >= self.effective_max_slots() {
            return Err(NvencError::InvalidSlot(slot_id));
        }
        let slot_gen = self.slot_generations[slot_id as usize];
        if slot_gen == 0 {
            return Err(NvencError::InvalidSlot(slot_id));
        }
        let mut payload = [0u8; 96];
        let mut flags = if force_idr { FLAG_FORCE_IDR } else { 0 };
        let (opcode, size) = match &delivery {
            Delivery::Guest(_) => (OP_ENCODE_SLOT, 24),
            Delivery::Host {
                frame,
                eye_poses,
                target_display_ns,
            } => {
                flags |= NVENC_FLAG_SUBMIT_VR_BUS;
                payload[24..32].copy_from_slice(&frame.tracking_ns.to_le_bytes());
                payload[32..40].copy_from_slice(&target_display_ns.to_le_bytes());
                for (eye, bytes) in eye_poses.iter().zip(payload[40..].as_chunks_mut::<28>().0) {
                    let pose = eye.orientation.iter().chain(&eye.position);
                    for (v, dst) in pose.zip(bytes.as_chunks_mut::<4>().0) {
                        dst.copy_from_slice(&v.to_le_bytes());
                    }
                }
                (GUEST_OP_ENCODE_TO_VR_BUS, 96)
            }
        };
        payload[0..4].copy_from_slice(&slot_id.to_le_bytes());
        payload[4..8].copy_from_slice(&flags.to_le_bytes());
        payload[8..16].copy_from_slice(&slot_gen.to_le_bytes());
        payload[16..24].copy_from_slice(&frame_index.to_le_bytes());

        self.with_rpc_deadline(|this| {
            let seq = this.send_req(opcode, &payload[..size])?;
            let max_bs = this.max_bitstream_limit();

            let mut hdr = [0u8; CRANOS_NVENC_HDR_LEN];
            if let Err(err) = this.io.read_exact(&mut hdr) {
                this.invalidate();
                return Err(NvencError::Io(err));
            }
            let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let version = u16::from_le_bytes(hdr[4..6].try_into().unwrap());
            let reply_op = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
            let status = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
            let payload_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
            let reply_seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());

            if magic != CRANOS_NVENC_GUEST_MAGIC
                || version != CRANOS_NVENC_GUEST_VERSION
                || reply_op != opcode
                || reply_seq != seq
            {
                this.invalidate();
                return Err(NvencError::Malformed("CranOS NVENC encode reply header mismatch"));
            }
            if status != 0 {
                if payload_len > ENCODE_RESP_LEN + MAX_BITSTREAM {
                    this.invalidate();
                    return Err(NvencError::Malformed("CranOS NVENC error encode payload exceeds limit"));
                }
                if payload_len > 0 {
                    let mut discard = vec![0u8; payload_len];
                    if let Err(err) = this.io.read_exact(&mut discard) {
                        this.invalidate();
                        return Err(NvencError::Io(err));
                    }
                }
                if status == STATUS_STALE_SLOT {
                    // STALE_SLOT: clear cached generation; direct resource handles require fresh
                    // producer registration while owned DMA-BUF fds may re-resolve and rebind.
                    this.slot_generations[slot_id as usize] = 0;
                    return Err(NvencError::StaleSlot(slot_id));
                }
                // CranOS can report a worker timeout in a valid reply. Only a known rejection
                // proves the slot is free. Keep the transport open for the shutdown fence.
                return Err(match status {
                    STATUS_INVALID | STATUS_BUSY | STATUS_CAPACITY => {
                        NvencError::WorkerStatus { opcode, status }
                    }
                    _ => NvencError::EncodeUnconfirmed { status },
                });
            }
            if !(ENCODE_RESP_LEN..=ENCODE_RESP_LEN + max_bs).contains(&payload_len) {
                this.invalidate();
                return Err(NvencError::Malformed("CranOS NVENC invalid encode reply length"));
            }

            let mut resp = [0u8; ENCODE_RESP_LEN];
            if let Err(err) = this.io.read_exact(&mut resp) {
                this.invalidate();
                return Err(NvencError::Io(err));
            }
            let out_frame_index = u64::from_le_bytes(resp[0..8].try_into().unwrap());
            let bitstream_bytes = u32::from_le_bytes(resp[8..12].try_into().unwrap()) as usize;
            let encode_us = u32::from_le_bytes(resp[12..16].try_into().unwrap());
            let picture_type = u32::from_le_bytes(resp[16..20].try_into().unwrap());
            if out_frame_index != frame_index
                || bitstream_bytes == 0
                || bitstream_bytes > max_bs
                || match delivery {
                    Delivery::Guest(_) => payload_len != ENCODE_RESP_LEN + bitstream_bytes,
                    Delivery::Host { .. } => payload_len != ENCODE_RESP_LEN,
                }
            {
                this.invalidate();
                return Err(NvencError::Malformed("CranOS NVENC invalid encode metadata"));
            }
            if let Delivery::Guest(out) = delivery {
                out.resize(bitstream_bytes, 0);
                if let Err(err) = this.io.read_exact(out) {
                    this.invalidate();
                    return Err(NvencError::Io(err));
                }
            }
            Ok(EncodeOutput {
                frame_index: out_frame_index,
                encode_us,
                picture_type,
                bitstream_bytes,
            })
        })
    }

    fn send_req(&mut self, opcode: u16, payload: &[u8]) -> Result<u64, NvencError> {
        if self.broken {
            return Err(NvencError::Disconnected);
        }
        self.seq = self.seq.wrapping_add(1).max(1);
        let seq = self.seq;
        let mut hdr = [0u8; CRANOS_NVENC_HDR_LEN];
        hdr[0..4].copy_from_slice(&CRANOS_NVENC_GUEST_MAGIC.to_le_bytes());
        hdr[4..6].copy_from_slice(&CRANOS_NVENC_GUEST_VERSION.to_le_bytes());
        hdr[6..8].copy_from_slice(&opcode.to_le_bytes());
        hdr[8..12].copy_from_slice(&0u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        hdr[16..24].copy_from_slice(&seq.to_le_bytes());

        let res = (|| -> io::Result<()> {
            self.io.write_all(&hdr)?;
            if !payload.is_empty() {
                self.io.write_all(payload)?;
            }
            self.io.flush()?;
            Ok(())
        })();
        if let Err(err) = res {
            self.invalidate();
            return Err(NvencError::Io(err));
        }
        Ok(seq)
    }

    fn recv_reply(
        &mut self,
        expected_op: u16,
        expected_seq: u64,
        max_payload: usize,
        out: &mut Vec<u8>,
    ) -> Result<usize, NvencError> {
        let mut hdr = [0u8; CRANOS_NVENC_HDR_LEN];
        if let Err(err) = self.io.read_exact(&mut hdr) {
            self.invalidate();
            return Err(NvencError::Io(err));
        }
        let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let version = u16::from_le_bytes(hdr[4..6].try_into().unwrap());
        let opcode = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
        let status = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let payload_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
        let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());

        if magic != CRANOS_NVENC_GUEST_MAGIC || version != CRANOS_NVENC_GUEST_VERSION {
            self.invalidate();
            return Err(NvencError::Malformed("CranOS NVENC magic or version mismatch"));
        }
        if opcode != expected_op || seq != expected_seq {
            self.invalidate();
            return Err(NvencError::Malformed("CranOS NVENC opcode or sequence mismatch"));
        }
        if status != 0 {
            if payload_len > ENCODE_RESP_LEN + MAX_BITSTREAM {
                self.invalidate();
                return Err(NvencError::Malformed("CranOS NVENC error reply exceeds limit"));
            }
            if payload_len > 0 {
                let mut discard = vec![0u8; payload_len];
                if let Err(err) = self.io.read_exact(&mut discard) {
                    self.invalidate();
                    return Err(NvencError::Io(err));
                }
            }
            return Err(NvencError::WorkerStatus { opcode, status });
        }
        if payload_len > max_payload {
            self.invalidate();
            return Err(NvencError::Malformed("CranOS NVENC reply payload exceeds limit"));
        }
        out.resize(payload_len, 0);
        if payload_len > 0 {
            if let Err(err) = self.io.read_exact(out) {
                self.invalidate();
                return Err(NvencError::Io(err));
            }
        }
        Ok(payload_len)
    }
}

impl<T: CranosTransport> NvencSession for CranosNvencClient<T> {
    fn init(&mut self, cfg: NvencInit) -> Result<(), NvencError> {
        let mut payload = [0u8; 32];
        payload[0..4].copy_from_slice(&cfg.width.to_le_bytes());
        payload[4..8].copy_from_slice(&cfg.height.to_le_bytes());
        payload[8..12].copy_from_slice(&cfg.fps_num.to_le_bytes());
        payload[12..16].copy_from_slice(&cfg.fps_den.to_le_bytes());
        payload[16..20].copy_from_slice(&cfg.bitrate_bps.to_le_bytes());
        payload[20..24].copy_from_slice(&cfg.max_bitrate_bps.to_le_bytes());
        payload[24..28].copy_from_slice(&(cfg.codec as u32).to_le_bytes());
        payload[28..32].copy_from_slice(&(cfg.format as u32).to_le_bytes());
        self.with_rpc_deadline(|this| {
            let seq = this.send_req(OP_INIT, &payload)?;
            let mut empty = Vec::new();
            this.recv_reply(OP_INIT, seq, 0, &mut empty)?;
            // New encoder session invalidates any prior slot generations.
            this.slot_generations.fill(0);
            Ok(())
        })
    }

    fn encode_slot(
        &mut self,
        slot_id: u32,
        frame_index: u64,
        force_idr: bool,
        bitstream_out: &mut Vec<u8>,
    ) -> Result<EncodeOutput, NvencError> {
        self.encode(slot_id, frame_index, force_idr, Delivery::Guest(bitstream_out))
    }

    fn unregister_slot(&mut self, slot_id: u32) -> Result<(), NvencError> {
        if slot_id >= self.effective_max_slots() {
            return Err(NvencError::InvalidSlot(slot_id));
        }
        self.slot_generations[slot_id as usize] = 0;
        let mut payload = [0u8; 8];
        payload[0..4].copy_from_slice(&slot_id.to_le_bytes());
        self.with_rpc_deadline(|this| {
            let seq = this.send_req(OP_UNBIND_SLOT, &payload)?;
            let mut empty = Vec::new();
            this.recv_reply(OP_UNBIND_SLOT, seq, 0, &mut empty)?;
            Ok(())
        })
    }

    fn shutdown(&mut self) -> Result<(), NvencError> {
        self.slot_generations.fill(0);
        self.with_rpc_deadline(|this| {
            let seq = this.send_req(OP_SHUTDOWN, &[])?;
            let mut empty = Vec::new();
            this.recv_reply(OP_SHUTDOWN, seq, 0, &mut empty)?;
            Ok(())
        })
    }
}

/// Resolves a guest-local DRM PRIME DMA-BUF file descriptor to its `virtio-gpu` resource handle
/// (`res_handle`) on `drm_node` (e.g. `/dev/dri/renderD128`) without leaking temporary GEM handles.
#[cfg(target_os = "linux")]
pub fn resolve_virtgpu_res_handle(drm_node: &Path, prime_fd: RawFd) -> io::Result<u32> {
    #[repr(C)]
    struct DrmPrimeHandle {
        handle: u32,
        flags: u32,
        fd: i32,
    }
    #[repr(C)]
    struct DrmVirtgpuResourceInfo {
        bo_handle: u32,
        res_handle: u32,
        size: u32,
        blob_mem: u32,
    }
    #[repr(C)]
    struct DrmGemClose {
        handle: u32,
        pad: u32,
    }

    // Linux x86_64/aarch64 DRM ioctl numbers:
    // DRM_IOCTL_GEM_CLOSE             = _IOW('d', 0x09, struct drm_gem_close)
    // DRM_IOCTL_PRIME_FD_TO_HANDLE    = _IOWR('d', 0x2e, struct drm_prime_handle)
    // DRM_IOCTL_VIRTGPU_RESOURCE_INFO = _IOWR('d', 0x45, struct drm_virtgpu_resource_info)
    const DRM_IOCTL_GEM_CLOSE: libc::Ioctl = 0x4008_6409_u32 as libc::Ioctl;
    const DRM_IOCTL_PRIME_FD_TO_HANDLE: libc::Ioctl = 0xC00C_642E_u32 as libc::Ioctl;
    const DRM_IOCTL_VIRTGPU_RESOURCE_INFO: libc::Ioctl = 0xC010_6445_u32 as libc::Ioctl;

    let drm = OpenOptions::new().read(true).write(true).open(drm_node)?;
    let mut prime = DrmPrimeHandle { handle: 0, flags: 0, fd: prime_fd };
    if unsafe { libc::ioctl(drm.as_raw_fd(), DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut prime) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut info = DrmVirtgpuResourceInfo {
        bo_handle: prime.handle,
        res_handle: 0,
        size: 0,
        blob_mem: 0,
    };
    let info_res = if unsafe {
        libc::ioctl(drm.as_raw_fd(), DRM_IOCTL_VIRTGPU_RESOURCE_INFO, &mut info)
    } == 0
    {
        Ok(info.res_handle)
    } else {
        Err(io::Error::last_os_error())
    };
    let mut close_req = DrmGemClose { handle: prime.handle, pad: 0 };
    let _ = unsafe { libc::ioctl(drm.as_raw_fd(), DRM_IOCTL_GEM_CLOSE, &mut close_req) };
    match info_res {
        Ok(0) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "DRM_IOCTL_VIRTGPU_RESOURCE_INFO returned res_handle 0",
        )),
        other => other,
    }
}

/// Non-Linux stub returning `Unsupported` so `cranvr-nvenc-host` builds and tests cleanly on macOS.
#[cfg(not(target_os = "linux"))]
pub fn resolve_virtgpu_res_handle(_drm_node: &Path, _prime_fd: RawFd) -> io::Result<u32> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "virtio-gpu DRM handle resolution is only available on Linux",
    ))
}
