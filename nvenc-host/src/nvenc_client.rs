//! UNIX-socket (`SCM_RIGHTS`) client for the isolated hardware NVENC worker (`cranos_nvenc_worker`).

use crate::annex_b::CodecKind;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;
use thiserror::Error;

const MAGIC: u32 = 0x434E_5645;
const VERSION: u16 = 1;
const HDR_LEN: usize = 24;
const ENCODE_RESP_LEN: usize = 24;
pub(crate) const MAX_BITSTREAM: usize = 4 * 1024 * 1024;
pub(crate) const MAX_SLOTS: u32 = 8;

const OP_INIT: u16 = 1;
const OP_ENCODE_FD: u16 = 2;
const OP_RECONFIGURE: u16 = 3;
const OP_SHUTDOWN: u16 = 4;
const OP_REGISTER_SLOT: u16 = 5;
const OP_ENCODE_SLOT: u16 = 6;
const OP_UNREGISTER_SLOT: u16 = 7;
/// Closes this client's NVENC session without signaling the multi-session worker daemon to exit.
pub const OP_CLOSE_SESSION: u16 = 8;
/// Registers a reusable host-RAM shared-memory buffer FD (`memfd`/tmpfile) in one slot for
/// desktop or window-crop encoding without copying raw pixels over the control socket.
pub const OP_REGISTER_SHM_SLOT: u16 = 10;
/// Encodes a previously registered host-RAM shared-memory slot via `cuMemcpyHtoD` + NVENC.
pub const OP_ENCODE_SHM_SLOT: u16 = 11;

pub(crate) const FLAG_FORCE_IDR: u32 = 1 << 0;

/// Codec selected for the hardware NVENC session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum NvencCodec {
    Hevc = 0,
    H264 = 1,
}

impl NvencCodec {
    /// Converts to the Annex-B codec classifier.
    pub fn kind(self) -> CodecKind {
        match self {
            Self::Hevc => CodecKind::Hevc,
            Self::H264 => CodecKind::H264,
        }
    }
}

/// Surface pixel format imported from Vulkan VRAM into NVENC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum NvencFormat {
    Bgra8 = 0,
    Rgba8 = 1,
}

/// Initialization parameters for one hardware NVENC session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvencInit {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub bitrate_bps: u32,
    pub max_bitrate_bps: u32,
    pub codec: NvencCodec,
    pub format: NvencFormat,
}

/// Cached VRAM swapchain slot registered with the NVENC worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvencSlot {
    pub slot_id: u32,
    pub pitch: u32,
    pub mem_size: u64,
    pub offset: u64,
}

/// Metadata returned by one hardware encode call. The bitstream bytes live in the caller's buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeOutput {
    pub frame_index: u64,
    pub encode_us: u32,
    pub picture_type: u32,
    pub bitstream_bytes: usize,
}

/// Errors produced by the NVENC worker transport.
#[derive(Debug, Error)]
pub enum NvencError {
    #[error("NVENC socket I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("NVENC worker rejected opcode {opcode} with status {status}")]
    WorkerStatus { opcode: u16, status: u32 },
    #[error("CranOS could not confirm encode completion (status {status})")]
    EncodeUnconfirmed { status: u32 },
    #[error("NVENC worker reply header is malformed: {0}")]
    Malformed(&'static str),
    #[error("NVENC client stream was invalidated after a prior transport error")]
    Disconnected,
    #[error("invalid NVENC slot id {0} (limit is {MAX_SLOTS})")]
    InvalidSlot(u32),
    #[error("CranOS NVENC slot {0} generation was invalidated")]
    StaleSlot(u32),
}

/// Common hardware NVENC session interface shared by the host UNIX worker client
/// ([`NvencClient`]) and the CranOS guest side-channel client ([`crate::CranosNvencClient`]).
pub trait NvencSession {
    /// Initializes the hardware NVENC encoder session.
    fn init(&mut self, cfg: NvencInit) -> Result<(), NvencError>;

    /// Encodes a previously bound swapchain `slot_id` into `bitstream_out`.
    fn encode_slot(
        &mut self,
        slot_id: u32,
        frame_index: u64,
        force_idr: bool,
        bitstream_out: &mut Vec<u8>,
    ) -> Result<EncodeOutput, NvencError>;

    /// Releases a bound swapchain slot.
    fn unregister_slot(&mut self, slot_id: u32) -> Result<(), NvencError>;

    /// Tears down the active encoder session.
    fn shutdown(&mut self) -> Result<(), NvencError>;
}

/// Blocking UNIX-socket client talking to `cranos_nvenc_worker`.
pub struct NvencClient {
    stream: UnixStream,
    seq: u64,
    broken: bool,
}

impl NvencClient {
    /// Connects to `socket_path` with bounded read and write timeouts.
    pub fn connect(socket_path: impl AsRef<Path>, timeout: Duration) -> Result<Self, NvencError> {
        let stream = UnixStream::connect(socket_path)?;
        Self::from_stream(stream, timeout)
    }

    /// Wraps an already connected UNIX stream (for tests or pre-opened socketpairs).
    pub fn from_stream(stream: UnixStream, timeout: Duration) -> Result<Self, NvencError> {
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(Self { stream, seq: 0, broken: false })
    }

    fn invalidate(&mut self) {
        self.broken = true;
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    /// Initializes the hardware NVENC encoder session.
    pub fn init(&mut self, cfg: NvencInit) -> Result<(), NvencError> {
        let mut payload = [0u8; 32];
        payload[0..4].copy_from_slice(&cfg.width.to_le_bytes());
        payload[4..8].copy_from_slice(&cfg.height.to_le_bytes());
        payload[8..12].copy_from_slice(&cfg.fps_num.to_le_bytes());
        payload[12..16].copy_from_slice(&cfg.fps_den.to_le_bytes());
        payload[16..20].copy_from_slice(&cfg.bitrate_bps.to_le_bytes());
        payload[20..24].copy_from_slice(&cfg.max_bitrate_bps.to_le_bytes());
        payload[24..28].copy_from_slice(&(cfg.codec as u32).to_le_bytes());
        payload[28..32].copy_from_slice(&(cfg.format as u32).to_le_bytes());
        let seq = self.send_req(OP_INIT, &payload, None)?;
        let mut empty = Vec::new();
        self.recv_reply(OP_INIT, seq, 0, &mut empty)?;
        Ok(())
    }

    /// Registers an exported VRAM file descriptor in swapchain slot `slot.slot_id`.
    pub fn register_slot(&mut self, slot: NvencSlot, fd: RawFd) -> Result<(), NvencError> {
        if slot.slot_id >= MAX_SLOTS {
            return Err(NvencError::InvalidSlot(slot.slot_id));
        }
        let mut payload = [0u8; 24];
        payload[0..4].copy_from_slice(&slot.slot_id.to_le_bytes());
        payload[4..8].copy_from_slice(&slot.pitch.to_le_bytes());
        payload[8..16].copy_from_slice(&slot.mem_size.to_le_bytes());
        payload[16..24].copy_from_slice(&slot.offset.to_le_bytes());
        let seq = self.send_req(OP_REGISTER_SLOT, &payload, Some(fd))?;
        let mut empty = Vec::new();
        self.recv_reply(OP_REGISTER_SLOT, seq, 0, &mut empty)?;
        Ok(())
    }

    /// Encodes a previously registered VRAM slot into `bitstream_out` without per-frame allocations.
    pub fn encode_slot(
        &mut self,
        slot_id: u32,
        frame_index: u64,
        force_idr: bool,
        bitstream_out: &mut Vec<u8>,
    ) -> Result<EncodeOutput, NvencError> {
        if slot_id >= MAX_SLOTS {
            return Err(NvencError::InvalidSlot(slot_id));
        }
        let mut payload = [0u8; 16];
        payload[0..4].copy_from_slice(&slot_id.to_le_bytes());
        payload[4..8].copy_from_slice(&(if force_idr { FLAG_FORCE_IDR } else { 0 }).to_le_bytes());
        payload[8..16].copy_from_slice(&frame_index.to_le_bytes());
        let seq = self.send_req(OP_ENCODE_SLOT, &payload, None)?;
        self.recv_encode_reply(OP_ENCODE_SLOT, seq, bitstream_out)
    }

    /// Encodes a one-shot exported VRAM file descriptor into `bitstream_out`.
    pub fn encode_fd(
        &mut self,
        fd: RawFd,
        slot: NvencSlot,
        frame_index: u64,
        force_idr: bool,
        bitstream_out: &mut Vec<u8>,
    ) -> Result<EncodeOutput, NvencError> {
        let mut payload = [0u8; 32];
        payload[0..8].copy_from_slice(&slot.mem_size.to_le_bytes());
        payload[8..16].copy_from_slice(&slot.offset.to_le_bytes());
        payload[16..20].copy_from_slice(&slot.pitch.to_le_bytes());
        payload[20..24].copy_from_slice(&(if force_idr { FLAG_FORCE_IDR } else { 0 }).to_le_bytes());
        payload[24..32].copy_from_slice(&frame_index.to_le_bytes());
        let seq = self.send_req(OP_ENCODE_FD, &payload, Some(fd))?;
        self.recv_encode_reply(OP_ENCODE_FD, seq, bitstream_out)
    }

    /// Registers a reusable host-RAM shared-memory file descriptor in `slot.slot_id` for linear
    /// desktop or cropped window encoding.
    pub fn register_shm_slot(&mut self, slot: NvencSlot, fd: RawFd) -> Result<(), NvencError> {
        if slot.slot_id >= MAX_SLOTS {
            return Err(NvencError::InvalidSlot(slot.slot_id));
        }
        let mut payload = [0u8; 24];
        payload[0..4].copy_from_slice(&slot.slot_id.to_le_bytes());
        payload[4..8].copy_from_slice(&slot.pitch.to_le_bytes());
        payload[8..16].copy_from_slice(&slot.mem_size.to_le_bytes());
        payload[16..24].copy_from_slice(&slot.offset.to_le_bytes());
        let seq = self.send_req(OP_REGISTER_SHM_SLOT, &payload, Some(fd))?;
        let mut empty = Vec::new();
        self.recv_reply(OP_REGISTER_SHM_SLOT, seq, 0, &mut empty)?;
        Ok(())
    }

    /// Encodes a previously registered host-RAM shared-memory slot into `bitstream_out`.
    pub fn encode_shm_slot(
        &mut self,
        slot_id: u32,
        frame_index: u64,
        force_idr: bool,
        bitstream_out: &mut Vec<u8>,
    ) -> Result<EncodeOutput, NvencError> {
        if slot_id >= MAX_SLOTS {
            return Err(NvencError::InvalidSlot(slot_id));
        }
        let mut payload = [0u8; 16];
        payload[0..4].copy_from_slice(&slot_id.to_le_bytes());
        payload[4..8].copy_from_slice(&(if force_idr { FLAG_FORCE_IDR } else { 0 }).to_le_bytes());
        payload[8..16].copy_from_slice(&frame_index.to_le_bytes());
        let seq = self.send_req(OP_ENCODE_SHM_SLOT, &payload, None)?;
        self.recv_encode_reply(OP_ENCODE_SHM_SLOT, seq, bitstream_out)
    }

    /// Releases a cached VRAM swapchain slot in the worker.
    pub fn unregister_slot(&mut self, slot_id: u32) -> Result<(), NvencError> {
        if slot_id >= MAX_SLOTS {
            return Err(NvencError::InvalidSlot(slot_id));
        }
        let mut payload = [0u8; 8];
        payload[0..4].copy_from_slice(&slot_id.to_le_bytes());
        let seq = self.send_req(OP_UNREGISTER_SLOT, &payload, None)?;
        let mut empty = Vec::new();
        self.recv_reply(OP_UNREGISTER_SLOT, seq, 0, &mut empty)?;
        Ok(())
    }

    /// Reconfigures bitrate and frame rate without tearing down the encoder session.
    pub fn reconfigure(
        &mut self,
        bitrate_bps: u32,
        max_bitrate_bps: u32,
        fps_num: u32,
        fps_den: u32,
    ) -> Result<(), NvencError> {
        let mut payload = [0u8; 16];
        payload[0..4].copy_from_slice(&bitrate_bps.to_le_bytes());
        payload[4..8].copy_from_slice(&max_bitrate_bps.to_le_bytes());
        payload[8..12].copy_from_slice(&fps_num.to_le_bytes());
        payload[12..16].copy_from_slice(&fps_den.to_le_bytes());
        let seq = self.send_req(OP_RECONFIGURE, &payload, None)?;
        let mut empty = Vec::new();
        self.recv_reply(OP_RECONFIGURE, seq, 0, &mut empty)?;
        Ok(())
    }

    /// Closes this client's NVENC session without terminating the shared worker daemon.
    pub fn close_session(&mut self) -> Result<(), NvencError> {
        let seq = self.send_req(OP_CLOSE_SESSION, &[], None)?;
        let mut empty = Vec::new();
        self.recv_reply(OP_CLOSE_SESSION, seq, 0, &mut empty)?;
        Ok(())
    }

    /// Shuts down the worker session cleanly.
    pub fn shutdown(&mut self) -> Result<(), NvencError> {
        let seq = self.send_req(OP_SHUTDOWN, &[], None)?;
        let mut empty = Vec::new();
        self.recv_reply(OP_SHUTDOWN, seq, 0, &mut empty)?;
        Ok(())
    }

    fn send_req(
        &mut self,
        opcode: u16,
        payload: &[u8],
        fd: Option<RawFd>,
    ) -> Result<u64, NvencError> {
        if self.broken {
            return Err(NvencError::Disconnected);
        }
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let mut hdr = [0u8; HDR_LEN];
        hdr[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        hdr[4..6].copy_from_slice(&VERSION.to_le_bytes());
        hdr[6..8].copy_from_slice(&opcode.to_le_bytes());
        hdr[8..12].copy_from_slice(&0u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        hdr[16..24].copy_from_slice(&seq.to_le_bytes());

        let res = (|| -> Result<(), NvencError> {
            if let Some(raw_fd) = fd {
                send_bytes_with_fd(self.stream.as_raw_fd(), &hdr, raw_fd)?;
            } else {
                self.stream.write_all(&hdr)?;
            }
            if !payload.is_empty() {
                self.stream.write_all(payload)?;
            }
            Ok(())
        })();
        if let Err(err) = res {
            self.invalidate();
            return Err(err);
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
        let mut hdr = [0u8; HDR_LEN];
        if let Err(err) = self.stream.read_exact(&mut hdr) {
            self.invalidate();
            return Err(NvencError::Io(err));
        }
        let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let version = u16::from_le_bytes(hdr[4..6].try_into().unwrap());
        let opcode = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
        let status = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let payload_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
        let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());

        if magic != MAGIC || version != VERSION {
            self.invalidate();
            return Err(NvencError::Malformed("magic or version mismatch"));
        }
        if opcode != expected_op || seq != expected_seq {
            self.invalidate();
            return Err(NvencError::Malformed("opcode or sequence mismatch"));
        }
        if status != 0 {
            if payload_len > MAX_BITSTREAM {
                self.invalidate();
                return Err(NvencError::Malformed("error reply payload exceeds limit"));
            }
            if payload_len > 0 {
                let mut discard = vec![0u8; payload_len];
                if let Err(err) = self.stream.read_exact(&mut discard) {
                    self.invalidate();
                    return Err(NvencError::Io(err));
                }
            }
            return Err(NvencError::WorkerStatus { opcode, status });
        }
        if payload_len > max_payload {
            self.invalidate();
            return Err(NvencError::Malformed("reply payload exceeds limit"));
        }
        out.resize(payload_len, 0);
        if payload_len > 0 {
            if let Err(err) = self.stream.read_exact(out) {
                self.invalidate();
                return Err(NvencError::Io(err));
            }
        }
        Ok(payload_len)
    }

    fn recv_encode_reply(
        &mut self,
        expected_op: u16,
        expected_seq: u64,
        bitstream_out: &mut Vec<u8>,
    ) -> Result<EncodeOutput, NvencError> {
        let mut hdr = [0u8; HDR_LEN];
        if let Err(err) = self.stream.read_exact(&mut hdr) {
            self.invalidate();
            return Err(NvencError::Io(err));
        }
        let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let version = u16::from_le_bytes(hdr[4..6].try_into().unwrap());
        let opcode = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
        let status = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let payload_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
        let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());

        if magic != MAGIC || version != VERSION || opcode != expected_op || seq != expected_seq {
            self.invalidate();
            return Err(NvencError::Malformed("encode reply header mismatch"));
        }
        if status != 0 {
            if payload_len > ENCODE_RESP_LEN + MAX_BITSTREAM {
                self.invalidate();
                return Err(NvencError::Malformed("error encode reply payload exceeds limit"));
            }
            if payload_len > 0 {
                let mut discard = vec![0u8; payload_len];
                if let Err(err) = self.stream.read_exact(&mut discard) {
                    self.invalidate();
                    return Err(NvencError::Io(err));
                }
            }
            return Err(NvencError::WorkerStatus { opcode, status });
        }
        if !(ENCODE_RESP_LEN..=ENCODE_RESP_LEN + MAX_BITSTREAM).contains(&payload_len) {
            self.invalidate();
            return Err(NvencError::Malformed("invalid encode reply length"));
        }

        let mut resp = [0u8; ENCODE_RESP_LEN];
        if let Err(err) = self.stream.read_exact(&mut resp) {
            self.invalidate();
            return Err(NvencError::Io(err));
        }
        let frame_index = u64::from_le_bytes(resp[0..8].try_into().unwrap());
        let bitstream_bytes = u32::from_le_bytes(resp[8..12].try_into().unwrap()) as usize;
        let encode_us = u32::from_le_bytes(resp[12..16].try_into().unwrap());
        let picture_type = u32::from_le_bytes(resp[16..20].try_into().unwrap());
        if bitstream_bytes == 0 || bitstream_bytes != payload_len - ENCODE_RESP_LEN {
            self.invalidate();
            return Err(NvencError::Malformed("invalid or empty encode bitstream length"));
        }

        bitstream_out.resize(bitstream_bytes, 0);
        if bitstream_bytes > 0 {
            if let Err(err) = self.stream.read_exact(bitstream_out) {
                self.invalidate();
                return Err(NvencError::Io(err));
            }
        }
        Ok(EncodeOutput { frame_index, encode_us, picture_type, bitstream_bytes })
    }
}

impl NvencSession for NvencClient {
    fn init(&mut self, cfg: NvencInit) -> Result<(), NvencError> {
        NvencClient::init(self, cfg)
    }

    fn encode_slot(
        &mut self,
        slot_id: u32,
        frame_index: u64,
        force_idr: bool,
        bitstream_out: &mut Vec<u8>,
    ) -> Result<EncodeOutput, NvencError> {
        NvencClient::encode_slot(self, slot_id, frame_index, force_idr, bitstream_out)
    }

    fn unregister_slot(&mut self, slot_id: u32) -> Result<(), NvencError> {
        NvencClient::unregister_slot(self, slot_id)
    }

    fn shutdown(&mut self) -> Result<(), NvencError> {
        NvencClient::shutdown(self)
    }
}

#[repr(C)]
union AlignedCmsgBuf {
    bytes: [u8; 64],
    _align: libc::cmsghdr,
}

pub(crate) fn send_bytes_with_fd(sock: RawFd, hdr: &[u8], fd: RawFd) -> io::Result<()> {
    let mut sent = 0usize;
    let mut fd_pending = true;
    while sent < hdr.len() {
        let mut iov = libc::iovec {
            iov_base: hdr[sent..].as_ptr() as *mut libc::c_void,
            iov_len: hdr.len() - sent,
        };
        let mut cmsg_buf = AlignedCmsgBuf { bytes: [0u8; 64] };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if fd_pending {
            let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as libc::c_uint) };
            assert!((space as usize) <= std::mem::size_of::<AlignedCmsgBuf>());
            msg.msg_control = unsafe { cmsg_buf.bytes.as_mut_ptr() as *mut libc::c_void };
            msg.msg_controllen = space as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len =
                    libc::CMSG_LEN(std::mem::size_of::<RawFd>() as libc::c_uint) as _;
                std::ptr::copy_nonoverlapping(
                    &fd as *const RawFd as *const u8,
                    libc::CMSG_DATA(cmsg),
                    std::mem::size_of::<RawFd>(),
                );
            }
        }
        let n = unsafe { libc::sendmsg(sock, &msg, 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "UNIX socket closed during sendmsg",
            ));
        }
        sent += n as usize;
        fd_pending = false;
    }
    Ok(())
}
