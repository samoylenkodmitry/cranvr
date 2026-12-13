//! UNIX-socket (`SCM_RIGHTS`) receiver for exported VRAM swapchain slot descriptors.

use crate::cranos_nvenc::{resolve_virtgpu_res_handle, CranosNvencClient, CranosTransport};
use crate::nvenc_client::{send_bytes_with_fd, NvencClient, NvencError, NvencSession, NvencSlot};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAGIC: u32 = 0x4356_534C;
const VERSION: u16 = 1;
const MSG_LEN: usize = 32;
const OP_REGISTER: u16 = 1;
const OP_UNREGISTER: u16 = 2;
const OP_CLEAR_ALL: u16 = 3;
const OP_REGISTER_RESOURCE: u16 = 4;
const STATUS_OK: u8 = 0;
const STATUS_INVALID: u8 = 1;

/// Maximum swapchain slots tracked by [`SlotReceiver`].
pub const MAX_SLOTS: usize = 8;

enum SlotBacking {
    Fd(OwnedFd),
    ResourceHandle(u32),
}

impl SlotBacking {
    fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Fd(fd) => Ok(Self::Fd(fd.try_clone()?)),
            Self::ResourceHandle(res_handle) => Ok(Self::ResourceHandle(*res_handle)),
        }
    }
}

struct SlotEntry {
    generation: u64,
    slot: Option<(NvencSlot, SlotBacking)>,
}

struct SlotState {
    next_gen: u64,
    entries: [SlotEntry; MAX_SLOTS],
}

impl SlotState {
    fn new() -> Self {
        Self {
            next_gen: 1,
            entries: std::array::from_fn(|_| SlotEntry {
                generation: 0,
                slot: None,
            }),
        }
    }

    fn set(&mut self, slot: NvencSlot, backing: SlotBacking) {
        let idx = slot.slot_id as usize;
        let gen_id = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        self.entries[idx].generation = gen_id;
        self.entries[idx].slot = Some((slot, backing));
    }

    fn remove(&mut self, slot_id: usize) {
        if self.entries[slot_id].slot.take().is_some() {
            let gen_id = self.next_gen;
            self.next_gen = self.next_gen.wrapping_add(1).max(1);
            self.entries[slot_id].generation = gen_id;
        }
    }

    fn clear(&mut self) {
        for i in 0..MAX_SLOTS {
            self.remove(i);
        }
    }
}

/// Receives exported Vulkan VRAM file descriptors over a UNIX socket and synchronizes them to
/// [`NvencClient`] sessions across headset reconnects.
pub struct SlotReceiver {
    path: PathBuf,
    state: Arc<Mutex<SlotState>>,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SlotReceiver {
    /// Binds a UNIX socket at `socket_path` and starts accepting slot updates.
    pub fn bind(socket_path: impl AsRef<Path>) -> io::Result<Self> {
        let path = socket_path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        let state = Arc::new(Mutex::new(SlotState::new()));
        let stopped = Arc::new(AtomicBool::new(false));

        let accept_state = Arc::clone(&state);
        let accept_stopped = Arc::clone(&stopped);
        let thread = thread::Builder::new()
            .name("cranvr-slot-receiver".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if accept_stopped.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = incoming else { continue };
                    handle_slot_client(stream, &accept_state);
                }
            })?;

        Ok(Self {
            path,
            state,
            stopped,
            thread: Some(thread),
        })
    }

    /// Returns the filesystem path of the bound UNIX socket.
    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    /// Reports whether `slot_id` currently holds a registered VRAM descriptor.
    pub fn has_slot(&self, slot_id: u32) -> bool {
        let idx = slot_id as usize;
        if idx >= MAX_SLOTS {
            return false;
        }
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries[idx].slot.is_some()
    }

    /// Drops every stored slot descriptor so the next sync unregisters them from NVENC.
    pub fn clear(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    /// Evicts a direct `virtio-gpu` resource-handle entry for `slot_id` (e.g. after `STALE_SLOT`)
    /// ONLY when its stored generation still matches `expected_generation`, so a fresh producer
    /// registration that arrived while the stale encode was in flight is preserved untouched.
    ///
    /// Slots backed by an owned DMA-BUF file descriptor keep their kernel object lifetime and are
    /// left intact so they can be re-resolved and rebound cleanly.
    pub fn invalidate_resource_slot(&self, slot_id: u32, expected_generation: u64) -> bool {
        let idx = slot_id as usize;
        if idx >= MAX_SLOTS || expected_generation == 0 {
            return false;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.entries[idx].generation == expected_generation
            && matches!(
                guard.entries[idx].slot,
                Some((_, SlotBacking::ResourceHandle(_)))
            )
        {
            guard.remove(idx);
            return true;
        }
        false
    }

    /// Synchronizes changed or newly reconnected slots into `nvenc` without holding locks across I/O.
    pub fn sync_to_nvenc(
        &self,
        nvenc: &mut NvencClient,
        synced: &mut [u64; MAX_SLOTS],
    ) -> Result<(), NvencError> {
        let current = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            std::array::from_fn::<u64, MAX_SLOTS, _>(|i| guard.entries[i].generation)
        };
        if current == *synced {
            return Ok(());
        }
        for (i, &cur_gen) in current.iter().enumerate() {
            if cur_gen == synced[i] {
                continue;
            }
            let snapshot = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let entry = &guard.entries[i];
                let cloned = match &entry.slot {
                    Some((meta, backing)) => Some((*meta, backing.try_clone()?)),
                    None => None,
                };
                (entry.generation, cloned)
            };
            match snapshot.1 {
                Some((meta, SlotBacking::Fd(fd))) => {
                    nvenc.register_slot(meta, fd.as_raw_fd())?;
                }
                Some((_, SlotBacking::ResourceHandle(_))) => {
                    return Err(NvencError::Malformed(
                        "UNIX NVENC worker requires an exported DMA-BUF fd, not a virtio-gpu resource handle",
                    ));
                }
                None => {
                    if synced[i] != 0 {
                        nvenc.unregister_slot(i as u32)?;
                    }
                }
            }
            synced[i] = snapshot.0;
        }
        Ok(())
    }

    /// Synchronizes changed, reconnected, or invalidated slots into a [`CranosNvencClient`],
    /// resolving DMA-BUF file descriptors via `drm_node` when needed or binding explicit
    /// `virtio-gpu` `res_handle` entries directly.
    ///
    /// Owned DMA-BUF file descriptors (`SlotBacking::Fd`) may be re-bound automatically when a
    /// slot generation clears because the fd pins the kernel object's lifetime; direct numeric
    /// `res_handle` entries are NEVER auto-rebound from an unchanged record and require fresh
    /// producer registration.
    pub fn sync_to_cranos_nvenc<T: CranosTransport>(
        &self,
        nvenc: &mut CranosNvencClient<T>,
        drm_node: &Path,
        synced: &mut [u64; MAX_SLOTS],
    ) -> Result<(), NvencError> {
        let (current, fd_backed) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                std::array::from_fn::<u64, MAX_SLOTS, _>(|i| guard.entries[i].generation),
                std::array::from_fn::<bool, MAX_SLOTS, _>(|i| {
                    matches!(guard.entries[i].slot, Some((_, SlotBacking::Fd(_))))
                }),
            )
        };
        let needs_fd_rebind =
            (0..MAX_SLOTS).any(|i| fd_backed[i] && nvenc.slot_generation(i as u32).is_none());
        if current == *synced && !needs_fd_rebind {
            return Ok(());
        }
        for (i, &cur_gen) in current.iter().enumerate() {
            let fd_stale = fd_backed[i] && nvenc.slot_generation(i as u32).is_none();
            if cur_gen == synced[i] && !fd_stale {
                continue;
            }
            let snapshot = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let entry = &guard.entries[i];
                let cloned = match &entry.slot {
                    Some((meta, backing)) => Some((*meta, backing.try_clone()?)),
                    None => None,
                };
                (entry.generation, cloned)
            };
            match snapshot.1 {
                Some((meta, SlotBacking::ResourceHandle(res_handle))) => {
                    nvenc.bind_resource(meta, res_handle)?;
                }
                Some((meta, SlotBacking::Fd(fd))) => {
                    let res_handle = resolve_virtgpu_res_handle(drm_node, fd.as_raw_fd())?;
                    nvenc.bind_resource(meta, res_handle)?;
                }
                None => {
                    if nvenc.slot_generation(i as u32).is_some() {
                        nvenc.unregister_slot(i as u32)?;
                    }
                }
            }
            synced[i] = snapshot.0;
        }
        Ok(())
    }
}

impl Drop for SlotReceiver {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        let _ = UnixStream::connect(&self.path);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

/// Registers an exported VRAM file descriptor with a running [`SlotReceiver`].
pub fn send_slot_fd(socket_path: impl AsRef<Path>, slot: NvencSlot, fd: RawFd) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let msg = encode_slot_msg(OP_REGISTER, slot);
    send_bytes_with_fd(stream.as_raw_fd(), &msg, fd)?;
    read_slot_ack(&mut stream)
}

/// Registers a CranOS guest `virtio-gpu` resource handle (`res_handle`) with a running
/// [`SlotReceiver`].
pub fn send_slot_resource(
    socket_path: impl AsRef<Path>,
    slot: NvencSlot,
    res_handle: u32,
) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut msg = [0u8; MSG_LEN + 4];
    msg[0..MSG_LEN].copy_from_slice(&encode_slot_msg(OP_REGISTER_RESOURCE, slot));
    msg[MSG_LEN..MSG_LEN + 4].copy_from_slice(&res_handle.to_le_bytes());
    stream.write_all(&msg)?;
    read_slot_ack(&mut stream)
}

/// Removes a registered slot descriptor from a running [`SlotReceiver`].
pub fn send_slot_unregister(socket_path: impl AsRef<Path>, slot_id: u32) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let msg = encode_slot_msg(
        OP_UNREGISTER,
        NvencSlot { slot_id, pitch: 0, mem_size: 0, offset: 0 },
    );
    stream.write_all(&msg)?;
    read_slot_ack(&mut stream)
}

/// Clears every registered slot descriptor in a running [`SlotReceiver`].
pub fn send_slot_clear(socket_path: impl AsRef<Path>) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let msg = encode_slot_msg(
        OP_CLEAR_ALL,
        NvencSlot { slot_id: 0, pitch: 0, mem_size: 0, offset: 0 },
    );
    stream.write_all(&msg)?;
    read_slot_ack(&mut stream)
}

fn encode_slot_msg(op: u16, slot: NvencSlot) -> [u8; MSG_LEN] {
    let mut out = [0u8; MSG_LEN];
    out[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    out[4..6].copy_from_slice(&VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&op.to_le_bytes());
    out[8..12].copy_from_slice(&slot.slot_id.to_le_bytes());
    out[12..16].copy_from_slice(&slot.pitch.to_le_bytes());
    out[16..24].copy_from_slice(&slot.mem_size.to_le_bytes());
    out[24..32].copy_from_slice(&slot.offset.to_le_bytes());
    out
}

fn read_slot_ack(stream: &mut UnixStream) -> io::Result<()> {
    let mut status = [0u8; 1];
    stream.read_exact(&mut status)?;
    if status[0] != STATUS_OK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "slot receiver rejected request",
        ));
    }
    Ok(())
}

fn handle_slot_client(mut stream: UnixStream, state: &Arc<Mutex<SlotState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    loop {
        let Ok((msg, rx_fd, cmsg_err)) = recv_msg_with_fd(stream.as_raw_fd()) else {
            return;
        };
        let magic = u32::from_le_bytes(msg[0..4].try_into().unwrap());
        let version = u16::from_le_bytes(msg[4..6].try_into().unwrap());
        let op = u16::from_le_bytes(msg[6..8].try_into().unwrap());
        let slot_id = u32::from_le_bytes(msg[8..12].try_into().unwrap());
        let pitch = u32::from_le_bytes(msg[12..16].try_into().unwrap());
        let mem_size = u64::from_le_bytes(msg[16..24].try_into().unwrap());
        let offset = u64::from_le_bytes(msg[24..32].try_into().unwrap());

        if magic != MAGIC || version != VERSION || cmsg_err {
            let _ = stream.write_all(&[STATUS_INVALID]);
            return;
        }
        let status = match op {
            OP_REGISTER => {
                if (slot_id as usize) >= MAX_SLOTS || mem_size == 0 || offset >= mem_size {
                    STATUS_INVALID
                } else if let Some(fd) = rx_fd {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.set(
                        NvencSlot { slot_id, pitch, mem_size, offset },
                        SlotBacking::Fd(fd),
                    );
                    STATUS_OK
                } else {
                    STATUS_INVALID
                }
            }
            OP_REGISTER_RESOURCE => {
                let mut extra = [0u8; 4];
                if stream.read_exact(&mut extra).is_err() {
                    return;
                }
                let res_handle = u32::from_le_bytes(extra);
                if rx_fd.is_some()
                    || res_handle == 0
                    || (slot_id as usize) >= MAX_SLOTS
                    || mem_size == 0
                    || offset >= mem_size
                {
                    STATUS_INVALID
                } else {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.set(
                        NvencSlot { slot_id, pitch, mem_size, offset },
                        SlotBacking::ResourceHandle(res_handle),
                    );
                    STATUS_OK
                }
            }
            OP_UNREGISTER => {
                if rx_fd.is_some() || (slot_id as usize) >= MAX_SLOTS {
                    STATUS_INVALID
                } else {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.remove(slot_id as usize);
                    STATUS_OK
                }
            }
            OP_CLEAR_ALL => {
                if rx_fd.is_some() {
                    STATUS_INVALID
                } else {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.clear();
                    STATUS_OK
                }
            }
            _ => STATUS_INVALID,
        };
        if stream.write_all(&[status]).is_err() {
            return;
        }
    }
}

#[repr(C)]
union AlignedRecvCmsg {
    bytes: [u8; 128],
    _align: libc::cmsghdr,
}

fn recv_msg_with_fd(sock: RawFd) -> io::Result<([u8; MSG_LEN], Option<OwnedFd>, bool)> {
    let mut buf = [0u8; MSG_LEN];
    let mut got = 0usize;
    let mut received_fd: Option<OwnedFd> = None;
    let mut cmsg_err = false;

    while got < MSG_LEN {
        let mut iov = libc::iovec {
            iov_base: buf[got..].as_mut_ptr() as *mut libc::c_void,
            iov_len: MSG_LEN - got,
        };
        let mut cmsg_buf = AlignedRecvCmsg { bytes: [0u8; 128] };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = unsafe { cmsg_buf.bytes.as_mut_ptr() as *mut libc::c_void };
        msg.msg_controllen = std::mem::size_of::<AlignedRecvCmsg>() as _;

        #[cfg(target_os = "linux")]
        let flags = libc::MSG_CMSG_CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = 0;

        let n = unsafe { libc::recvmsg(sock, &mut msg, flags) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "slot socket closed"));
        }
        if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
            cmsg_err = true;
        }
        unsafe {
            let mut cm = libc::CMSG_FIRSTHDR(&msg);
            while !cm.is_null() {
                if (*cm).cmsg_level == libc::SOL_SOCKET && (*cm).cmsg_type == libc::SCM_RIGHTS {
                    let hdr_len = libc::CMSG_LEN(0) as usize;
                    let total_len = (*cm).cmsg_len as usize;
                    if total_len >= hdr_len {
                        let count = (total_len - hdr_len) / std::mem::size_of::<RawFd>();
                        let data = libc::CMSG_DATA(cm);
                        for i in 0..count {
                            let mut raw: RawFd = -1;
                            std::ptr::copy_nonoverlapping(
                                data.add(i * std::mem::size_of::<RawFd>()),
                                &mut raw as *mut RawFd as *mut u8,
                                std::mem::size_of::<RawFd>(),
                            );
                            if raw < 0 {
                                continue;
                            }
                            #[cfg(not(target_os = "linux"))]
                            {
                                let _ = libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
                            }
                            let owned = OwnedFd::from_raw_fd(raw);
                            if !cmsg_err && received_fd.is_none() {
                                received_fd = Some(owned);
                            } else {
                                cmsg_err = true;
                            }
                        }
                    }
                }
                cm = libc::CMSG_NXTHDR(&msg, cm);
            }
        }
        if cmsg_err {
            received_fd = None;
        }
        got += n as usize;
    }

    Ok((buf, received_fd, cmsg_err))
}
