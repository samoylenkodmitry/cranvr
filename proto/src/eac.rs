//! Wire framing and strip-parallel LZ4 + XOR delta transport for 11-bit Khronos `EAC-NV12` frames.
//!
//! Layout inside one media unit payload (52-byte little-endian header followed by up to 4 strips):
//! - `[0..2]`: visible combined stereo width (`u16`)
//! - `[2..4]`: visible height (`u16`)
//! - `[4]`: flags (bit 0 = keyframe, bit 1 = full range)
//! - `[5]`: 11-bit temporal deadzone tolerance used by the encoder (`u8`)
//! - `[6]`: strip count (`1..=4`)
//! - `[7]`: bitmask of strips compressed with raw LZ4 block (`strip_lz4_mask`)
//! - `[8..12]`: monotonic frame sequence (`u32`, checked for gapless XOR deltas)
//! - `[12..20]`: `dirty_bands` bitmask (`u64`, one bit per `band_rows(height)` luma rows)
//! - `[20..36]`: `strip_lens: [u32; 4]` (encoded byte lengths on the wire)
//! - `[36..52]`: `strip_raw_lens: [u32; 4]` (uncompressed byte lengths of `[dirty Y | dirty UV]`)
//!
//! Each strip packs only the dirty bands inside its `[start_band..end_band)` slice. Both host and
//! client process the 4 strips concurrently over disjoint plane slices without heap allocations on
//! steady frames.

use crate::wire::Error;
use std::{
    mem,
    ops::Range,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
};

/// Number of horizontal strips used for parallel LZ4 and XOR work.
pub const STRIP_COUNT: usize = 4;
/// Number of persistent background helper threads alongside the caller (strip 0).
const WORKER_COUNT: usize = STRIP_COUNT - 1;
/// Fixed header size in bytes at the front of every `Codec::Eac` unit payload.
pub const HEADER_LEN: usize = 52;
/// Minimum reported USB link speed (kbps) for `StreamCodec::Auto` to select `Codec::Eac`.
pub const MIN_USB3_KBPS: u32 = 2_000_000;

const DEFAULT_BAND_ROWS: u32 = 32;
const Y_BLOCK_BYTES: usize = 8;
const UV_BLOCK_BYTES: usize = 16;
const FLAG_KEY: u8 = 1;
const FLAG_FULL_RANGE: u8 = 2;
/// Only wake persistent worker threads when at least two strips carry this many bytes together.
const PARALLEL_THRESHOLD_BYTES: usize = 32 * 1024;
/// Accept LZ4 output only when it shrinks a strip by at least 4% (avoids decode work on noise).
const LZ4_GAIN_NUM: usize = 96;
const LZ4_GAIN_DEN: usize = 100;

const EAC_MOD_TABLES: [[i16; 8]; 16] = [
    [-3, -6, -9, -15, 2, 5, 8, 14],
    [-3, -7, -10, -13, 2, 6, 9, 12],
    [-2, -5, -8, -13, 1, 4, 7, 12],
    [-2, -4, -6, -13, 1, 3, 5, 12],
    [-3, -6, -8, -12, 2, 5, 7, 11],
    [-3, -7, -9, -11, 2, 6, 8, 10],
    [-4, -7, -8, -11, 3, 6, 7, 10],
    [-3, -5, -8, -11, 2, 4, 7, 10],
    [-2, -6, -8, -10, 1, 5, 7, 9],
    [-2, -5, -8, -10, 1, 4, 7, 9],
    [-2, -4, -8, -10, 1, 3, 7, 9],
    [-2, -5, -7, -10, 1, 4, 6, 9],
    [-3, -4, -7, -10, 2, 3, 6, 9],
    [-1, -2, -3, -10, 0, 1, 2, 9],
    [-4, -6, -8, -9, 3, 5, 7, 8],
    [-3, -5, -7, -9, 2, 4, 6, 8],
];

const fn align_up(value: u32, align: u32) -> u32 {
    let rem = value % align;
    if rem == 0 {
        value
    } else {
        value.saturating_add(align - rem)
    }
}

/// Padded 4-aligned dimensions of the `GL_COMPRESSED_R11_EAC` luma plane.
pub const fn y_tex_size(width: u32, height: u32) -> (u32, u32) {
    (align_up(width, 4), align_up(height, 4))
}

/// Padded 4-aligned dimensions of the half-resolution `GL_COMPRESSED_RG11_EAC` chroma plane.
pub const fn uv_tex_size(width: u32, height: u32) -> (u32, u32) {
    (align_up(width.div_ceil(2), 4), align_up(height.div_ceil(2), 4))
}

/// Required byte length of the `GL_COMPRESSED_R11_EAC` luma plane.
pub const fn y_byte_len(width: u32, height: u32) -> usize {
    let (w, h) = y_tex_size(width, height);
    (w as usize / 4) * (h as usize / 4) * Y_BLOCK_BYTES
}

/// Required byte length of the `GL_COMPRESSED_RG11_EAC` chroma plane.
pub const fn uv_byte_len(width: u32, height: u32) -> usize {
    let (w, h) = uv_tex_size(width, height);
    (w as usize / 4) * (h as usize / 4) * UV_BLOCK_BYTES
}

/// Bytes per 4-row block stride of the luma plane.
pub const fn y_block_row_bytes(width: u32) -> usize {
    (align_up(width, 4) as usize / 4) * Y_BLOCK_BYTES
}

/// Bytes per 4-row block stride of the half-resolution chroma plane.
pub const fn uv_block_row_bytes(width: u32) -> usize {
    (align_up(width.div_ceil(2), 4) as usize / 4) * UV_BLOCK_BYTES
}

/// Height in luma rows represented by one bit in `dirty_bands` (always a multiple of 8).
pub const fn band_rows(height: u32) -> u32 {
    if height <= DEFAULT_BAND_ROWS * 64 {
        DEFAULT_BAND_ROWS
    } else {
        align_up(height.div_ceil(64), 8)
    }
}

/// Number of horizontal bands covering `height` (at most 64).
pub const fn band_count(height: u32) -> u32 {
    if height == 0 {
        0
    } else {
        height.div_ceil(band_rows(height))
    }
}

/// Bitmask with every valid band bit set for `height`.
pub const fn all_bands(height: u32) -> u64 {
    let count = band_count(height);
    if count == 0 {
        0
    } else if count >= 64 {
        u64::MAX
    } else {
        (1_u64 << count) - 1
    }
}

/// Band index range `[start..end)` owned by strip `strip` out of `total_strips`.
pub const fn strip_band_range(total_bands: u32, strip: usize, total_strips: usize) -> (u32, u32) {
    let start = (total_bands as usize * strip / total_strips) as u32;
    let end = (total_bands as usize * (strip + 1) / total_strips) as u32;
    (start, end)
}

/// Byte slice offset range in `y_blocks` covered by `band`.
pub fn band_y_range(width: u32, height: u32, band: u32) -> Range<usize> {
    let (_, y_tex_h) = y_tex_size(width, height);
    let rows = band_rows(height);
    let stride = y_block_row_bytes(width);
    let y0 = (band * rows).min(y_tex_h);
    let y1 = ((band + 1) * rows).min(y_tex_h);
    (y0 as usize / 4) * stride..(y1 as usize / 4) * stride
}

/// Byte slice offset range in `uv_blocks` covered by `band`.
pub fn band_uv_range(width: u32, height: u32, band: u32) -> Range<usize> {
    let (_, uv_tex_h) = uv_tex_size(width, height);
    let rows = band_rows(height);
    let stride = uv_block_row_bytes(width);
    let uv0 = ((band * rows) / 2).min(uv_tex_h);
    let uv1 = (((band + 1) * rows) / 2).min(uv_tex_h);
    (uv0 as usize / 4) * stride..(uv1 as usize / 4) * stride
}

/// Bitmask covering `[start_band..end_band)`.
const fn range_mask(start_band: u32, end_band: u32) -> u64 {
    let len = end_band.saturating_sub(start_band);
    if len == 0 {
        0
    } else if len >= 64 {
        u64::MAX
    } else {
        ((1_u64 << len) - 1) << start_band
    }
}

/// Parsed 52-byte header at the start of an `EAC-NV12` media unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EacHeader {
    pub width: u16,
    pub height: u16,
    pub key: bool,
    pub full_range: bool,
    pub deadzone_tol: u8,
    pub strip_count: u8,
    pub strip_lz4_mask: u8,
    pub seq: u32,
    pub dirty_bands: u64,
    pub strip_lens: [u32; STRIP_COUNT],
    pub strip_raw_lens: [u32; STRIP_COUNT],
}

impl EacHeader {
    /// Writes the 52-byte header into `dst`.
    pub fn write_into(&self, dst: &mut [u8; HEADER_LEN]) {
        dst[0..2].copy_from_slice(&self.width.to_le_bytes());
        dst[2..4].copy_from_slice(&self.height.to_le_bytes());
        dst[4] = (u8::from(self.key) * FLAG_KEY) | (u8::from(self.full_range) * FLAG_FULL_RANGE);
        dst[5] = self.deadzone_tol;
        dst[6] = self.strip_count;
        dst[7] = self.strip_lz4_mask;
        dst[8..12].copy_from_slice(&self.seq.to_le_bytes());
        dst[12..20].copy_from_slice(&self.dirty_bands.to_le_bytes());
        for i in 0..STRIP_COUNT {
            let off_l = 20 + i * 4;
            let off_r = 36 + i * 4;
            dst[off_l..off_l + 4].copy_from_slice(&self.strip_lens[i].to_le_bytes());
            dst[off_r..off_r + 4].copy_from_slice(&self.strip_raw_lens[i].to_le_bytes());
        }
    }

    /// Parses and validates a payload's header and returns the strip body slice.
    pub fn parse(payload: &[u8]) -> Result<(Self, &[u8]), Error> {
        if payload.len() < HEADER_LEN {
            return Err(Error::Malformed("EAC header too short"));
        }
        let u16_at = |at: usize| u16::from_le_bytes([payload[at], payload[at + 1]]);
        let u32_at = |at: usize| u32::from_le_bytes([payload[at], payload[at + 1], payload[at + 2], payload[at + 3]]);
        let width = u16_at(0);
        let height = u16_at(2);
        let flags = payload[4];
        let strip_count = payload[6];
        if width == 0 || height == 0 || strip_count == 0 || strip_count as usize > STRIP_COUNT {
            return Err(Error::Malformed("EAC header dimensions or strip count"));
        }
        let dirty_bands = u64::from_le_bytes(payload[12..20].try_into().expect("8-byte slice"));
        let mut strip_lens = [0_u32; STRIP_COUNT];
        let mut strip_raw_lens = [0_u32; STRIP_COUNT];
        let mut body_total = 0_usize;
        for i in 0..STRIP_COUNT {
            strip_lens[i] = u32_at(20 + i * 4);
            strip_raw_lens[i] = u32_at(36 + i * 4);
            if i >= strip_count as usize && (strip_lens[i] != 0 || strip_raw_lens[i] != 0) {
                return Err(Error::Malformed("EAC unused strip non-zero"));
            }
            body_total = body_total.checked_add(strip_lens[i] as usize).ok_or(Error::Malformed("EAC body overflow"))?;
        }
        let body = &payload[HEADER_LEN..];
        if body.len() != body_total {
            return Err(Error::Malformed("EAC payload length mismatch"));
        }
        Ok((
            Self {
                width,
                height,
                key: flags & FLAG_KEY != 0,
                full_range: flags & FLAG_FULL_RANGE != 0,
                deadzone_tol: payload[5],
                strip_count,
                strip_lz4_mask: payload[7],
                seq: u32_at(8),
                dirty_bands: dirty_bands & all_bands(u32::from(height)),
                strip_lens,
                strip_raw_lens,
            },
            body,
        ))
    }
}

/// Parameters describing one host-side frame fed to [`StripPacker::pack`].
#[derive(Clone, Copy, Debug)]
pub struct PackInput<'a> {
    pub width: u32,
    pub height: u32,
    pub seq: u32,
    pub key: bool,
    pub full_range: bool,
    pub deadzone_tol: u8,
    pub dirty_bands: u64,
    pub y_src: &'a [u8],
    pub uv_src: &'a [u8],
}

enum WorkerMsg<S, J> {
    Idle,
    Run(S, J),
    Done(S),
    Stop,
}

struct WorkerChannel<S, J> {
    msg: Mutex<WorkerMsg<S, J>>,
    ready: Condvar,
}

/// One lazily spawned persistent background thread that owns strip state `S` only while running.
/// Between frames `S` lives in `idle`, so sequential frames touch no mutex and spawn no thread.
struct StripWorker<S: Send + 'static, J: Send + 'static> {
    name: &'static str,
    run: fn(&mut S, J),
    idle: Option<S>,
    chan: Option<Arc<WorkerChannel<S, J>>>,
    handle: Option<JoinHandle<()>>,
}

impl<S: Default + Send + 'static, J: Send + 'static> StripWorker<S, J> {
    fn new(name: &'static str, run: fn(&mut S, J)) -> Self {
        Self { name, run, idle: Some(S::default()), chan: None, handle: None }
    }

    fn state(&self) -> &S {
        self.idle.as_ref().expect("strip worker idle")
    }

    fn state_mut(&mut self) -> &mut S {
        self.idle.as_mut().expect("strip worker idle")
    }

    fn dispatch(&mut self, job: J) {
        if self.handle.is_none() {
            let chan = Arc::new(WorkerChannel { msg: Mutex::new(WorkerMsg::Idle), ready: Condvar::new() });
            let worker_chan = Arc::clone(&chan);
            let run = self.run;
            if let Ok(handle) = thread::Builder::new().name(self.name.into()).spawn(move || {
                loop {
                    let next = {
                        let mut guard = worker_chan.msg.lock().unwrap_or_else(|e| e.into_inner());
                        while matches!(*guard, WorkerMsg::Idle | WorkerMsg::Done(_)) {
                            guard = worker_chan.ready.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        mem::replace(&mut *guard, WorkerMsg::Idle)
                    };
                    match next {
                        WorkerMsg::Run(mut state, job) => {
                            run(&mut state, job);
                            let mut guard = worker_chan.msg.lock().unwrap_or_else(|e| e.into_inner());
                            *guard = WorkerMsg::Done(state);
                            worker_chan.ready.notify_one();
                        }
                        WorkerMsg::Stop => break,
                        WorkerMsg::Idle | WorkerMsg::Done(_) => {}
                    }
                }
            }) {
                self.chan = Some(chan);
                self.handle = Some(handle);
            } else {
                (self.run)(self.state_mut(), job);
                return;
            }
        }
        let state = self.idle.take().expect("strip worker idle");
        let chan = self.chan.as_ref().expect("worker channel");
        let mut guard = chan.msg.lock().unwrap_or_else(|e| e.into_inner());
        *guard = WorkerMsg::Run(state, job);
        chan.ready.notify_one();
    }

    fn wait(&mut self) -> &mut S {
        if self.idle.is_none() {
            let chan = self.chan.as_ref().expect("worker channel");
            let mut guard = chan.msg.lock().unwrap_or_else(|e| e.into_inner());
            while !matches!(*guard, WorkerMsg::Done(_)) {
                guard = chan.ready.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            if let WorkerMsg::Done(state) = mem::replace(&mut *guard, WorkerMsg::Idle) {
                self.idle = Some(state);
            }
        }
        self.idle.as_mut().expect("strip worker finished")
    }
}

impl<S: Send + 'static, J: Send + 'static> Drop for StripWorker<S, J> {
    fn drop(&mut self) {
        if let (Some(chan), Some(handle)) = (self.chan.take(), self.handle.take()) {
            let mut guard = chan.msg.lock().unwrap_or_else(|e| e.into_inner());
            if self.idle.is_none() {
                while !matches!(*guard, WorkerMsg::Done(_)) {
                    guard = chan.ready.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
            *guard = WorkerMsg::Stop;
            chan.ready.notify_one();
            drop(guard);
            let _ = handle.join();
        }
    }
}

#[derive(Default)]
struct PackSlot {
    raw: Vec<u8>,
    lz4: Vec<u8>,
    use_lz4: bool,
    encoded_len: usize,
    raw_len: usize,
}

impl PackSlot {
    fn clear_empty(&mut self) {
        self.raw_len = 0;
        self.encoded_len = 0;
        self.use_lz4 = false;
    }

    fn encoded_bytes(&self) -> &[u8] {
        if self.use_lz4 {
            &self.lz4[..self.encoded_len]
        } else {
            &self.raw[..self.encoded_len]
        }
    }
}

fn fill_pack_raw(slot: &mut PackSlot, input: &PackInput<'_>, b0: u32, b1: u32, mask: u64) {
    let raw_len = expected_strip_raw_bytes(input.width, input.height, b0, b1, mask);
    slot.raw.clear();
    if slot.raw.capacity() < raw_len {
        slot.raw.reserve(raw_len - slot.raw.capacity());
    }
    for b in b0..b1 {
        if (mask & (1_u64 << b)) != 0 {
            let yr = band_y_range(input.width, input.height, b);
            slot.raw.extend_from_slice(&input.y_src[yr]);
        }
    }
    for b in b0..b1 {
        if (mask & (1_u64 << b)) != 0 {
            let uvr = band_uv_range(input.width, input.height, b);
            slot.raw.extend_from_slice(&input.uv_src[uvr]);
        }
    }
    slot.raw_len = slot.raw.len();
}

fn compress_pack_slot(slot: &mut PackSlot, (): ()) {
    let max_out = lz4_flex::block::get_maximum_output_size(slot.raw_len);
    if slot.lz4.len() < max_out {
        slot.lz4.resize(max_out, 0);
    }
    match lz4_flex::block::compress_into(&slot.raw, &mut slot.lz4) {
        Ok(n) if n.saturating_mul(LZ4_GAIN_DEN) < slot.raw_len.saturating_mul(LZ4_GAIN_NUM) => {
            slot.use_lz4 = true;
            slot.encoded_len = n;
        }
        _ => {
            slot.use_lz4 = false;
            slot.encoded_len = slot.raw_len;
        }
    }
}

/// Reusable 4-strip parallel LZ4 packer backed by 3 persistent worker threads for host-side
/// `EAC-NV12` frames.
pub struct StripPacker {
    strip0: PackSlot,
    workers: [StripWorker<PackSlot, ()>; WORKER_COUNT],
}

impl Default for StripPacker {
    fn default() -> Self {
        Self::new()
    }
}

impl StripPacker {
    /// Creates an empty packer whose buffers grow once to match the stream resolution.
    pub fn new() -> Self {
        Self {
            strip0: PackSlot::default(),
            workers: [
                StripWorker::new("eac-pack-1", compress_pack_slot),
                StripWorker::new("eac-pack-2", compress_pack_slot),
                StripWorker::new("eac-pack-3", compress_pack_slot),
            ],
        }
    }

    /// Packs the dirty bands of `input` (absolute blocks on keyframes, XOR delta blocks otherwise)
    /// into `out`, replacing its previous contents while keeping capacity.
    pub fn pack(&mut self, input: &PackInput<'_>, out: &mut Vec<u8>) -> Result<(), Error> {
        let width_u16 = u16::try_from(input.width).map_err(|_| Error::TooLarge(input.width as usize))?;
        let height_u16 = u16::try_from(input.height).map_err(|_| Error::TooLarge(input.height as usize))?;
        if input.width == 0 || input.height == 0 {
            return Err(Error::Malformed("EAC pack zero size"));
        }
        if input.y_src.len() != y_byte_len(input.width, input.height)
            || input.uv_src.len() != uv_byte_len(input.width, input.height)
        {
            return Err(Error::Malformed("EAC plane byte length mismatch"));
        }
        let valid_bands = all_bands(input.height);
        let dirty = if input.key { valid_bands } else { input.dirty_bands & valid_bands };
        let total_bands = band_count(input.height);

        let mut active = 0_usize;
        let mut approx_bytes = 0_usize;
        let mut ranges = [(0_u32, 0_u32, 0_u64); STRIP_COUNT];
        for (s, entry) in ranges.iter_mut().enumerate() {
            let (b0, b1) = strip_band_range(total_bands, s, STRIP_COUNT);
            let mask = dirty & range_mask(b0, b1);
            *entry = (b0, b1, mask);
            if mask != 0 {
                active += 1;
                approx_bytes += expected_strip_raw_bytes(input.width, input.height, b0, b1, mask);
            }
        }

        let parallel = active >= 2 && approx_bytes >= PARALLEL_THRESHOLD_BYTES;
        // Fill and wake workers 1..3 first so their LZ4 compression overlaps with remaining copies
        // and strip 0 on the calling thread.
        for (idx, worker) in self.workers.iter_mut().enumerate() {
            let (b0, b1, mask) = ranges[idx + 1];
            if mask == 0 {
                worker.state_mut().clear_empty();
            } else {
                fill_pack_raw(worker.state_mut(), input, b0, b1, mask);
                if parallel {
                    worker.dispatch(());
                } else {
                    compress_pack_slot(worker.state_mut(), ());
                }
            }
        }
        let (b0, b1, mask0) = ranges[0];
        if mask0 == 0 {
            self.strip0.clear_empty();
        } else {
            fill_pack_raw(&mut self.strip0, input, b0, b1, mask0);
            compress_pack_slot(&mut self.strip0, ());
        }
        if parallel {
            for worker in &mut self.workers {
                let _ = worker.wait();
            }
        }

        let mut strip_lens = [0_u32; STRIP_COUNT];
        let mut strip_raw_lens = [0_u32; STRIP_COUNT];
        let mut strip_lz4_mask = 0_u8;
        let mut total_body = 0_usize;
        let slots: [&PackSlot; STRIP_COUNT] = [
            &self.strip0,
            self.workers[0].state(),
            self.workers[1].state(),
            self.workers[2].state(),
        ];
        for (s, slot) in slots.iter().enumerate() {
            strip_lens[s] = slot.encoded_len as u32;
            strip_raw_lens[s] = slot.raw_len as u32;
            if slot.use_lz4 {
                strip_lz4_mask |= 1_u8 << s;
            }
            total_body += slot.encoded_len;
        }
        let header = EacHeader {
            width: width_u16,
            height: height_u16,
            key: input.key,
            full_range: input.full_range,
            deadzone_tol: input.deadzone_tol,
            strip_count: STRIP_COUNT as u8,
            strip_lz4_mask,
            seq: input.seq,
            dirty_bands: dirty,
            strip_lens,
            strip_raw_lens,
        };
        out.clear();
        out.reserve(HEADER_LEN + total_body);
        let mut hdr_bytes = [0_u8; HEADER_LEN];
        header.write_into(&mut hdr_bytes);
        out.extend_from_slice(&hdr_bytes);
        for slot in slots {
            if slot.encoded_len != 0 {
                out.extend_from_slice(slot.encoded_bytes());
            }
        }
        Ok(())
    }
}

fn expected_strip_raw_bytes(width: u32, height: u32, b0: u32, b1: u32, mask: u64) -> usize {
    let mut total = 0_usize;
    for b in b0..b1 {
        if (mask & (1_u64 << b)) != 0 {
            let yr = band_y_range(width, height, b);
            let uvr = band_uv_range(width, height, b);
            total += (yr.end - yr.start) + (uvr.end - uvr.start);
        }
    }
    total
}

/// Reason a compressed `EAC-NV12` payload could not be applied to [`EacMirror`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnpackError {
    /// A delta arrived before any keyframe, after a sequence gap, or after a resolution change.
    NeedKeyFrame,
    /// The header, strip lengths, or LZ4 payload failed validation.
    Malformed(&'static str),
}

/// Summary returned by [`EacMirror::apply`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppliedFrame {
    pub width: u32,
    pub height: u32,
    pub dirty_bands: u64,
    pub full_range: bool,
    pub deadzone_tol: u8,
    pub key: bool,
    pub seq: u32,
}

struct MirrorSlot {
    y_mirror: Vec<u8>,
    uv_mirror: Vec<u8>,
    wire: Vec<u8>,
    scratch: Vec<u8>,
    result: Result<(), UnpackError>,
}

impl Default for MirrorSlot {
    fn default() -> Self {
        Self {
            y_mirror: Vec::new(),
            uv_mirror: Vec::new(),
            wire: Vec::new(),
            scratch: Vec::new(),
            result: Ok(()),
        }
    }
}

#[derive(Clone, Copy)]
struct MirrorJob {
    width: u32,
    height: u32,
    b0: u32,
    b1: u32,
    smask: u64,
    key: bool,
    is_lz4: bool,
    raw_len: usize,
    y_base: usize,
    uv_base: usize,
}

fn run_mirror_slot(slot: &mut MirrorSlot, job: MirrorJob) {
    slot.result = apply_mirror_bytes(
        &job,
        &slot.wire,
        &mut slot.scratch,
        &mut slot.y_mirror,
        &mut slot.uv_mirror,
    );
}

fn apply_mirror_bytes(
    job: &MirrorJob,
    wire: &[u8],
    scratch: &mut Vec<u8>,
    y_mirror: &mut [u8],
    uv_mirror: &mut [u8],
) -> Result<(), UnpackError> {
    let src: &[u8] = if job.smask == 0 {
        return Ok(());
    } else if job.is_lz4 {
        if scratch.len() < job.raw_len {
            scratch.resize(job.raw_len, 0);
        }
        let decoded = lz4_flex::block::decompress_into(wire, &mut scratch[..job.raw_len])
            .map_err(|_| UnpackError::Malformed("EAC LZ4 decode"))?;
        if decoded != job.raw_len {
            return Err(UnpackError::Malformed("EAC LZ4 decoded length"));
        }
        &scratch[..job.raw_len]
    } else {
        wire
    };

    let mut cursor = 0_usize;
    for b in job.b0..job.b1 {
        if (job.smask & (1_u64 << b)) != 0 {
            let yr = band_y_range(job.width, job.height, b);
            let rel = (yr.start - job.y_base)..(yr.end - job.y_base);
            let len = rel.end - rel.start;
            let chunk = &src[cursor..cursor + len];
            cursor += len;
            let m = &mut y_mirror[rel];
            if job.key {
                m.copy_from_slice(chunk);
            } else {
                xor_in_place(m, chunk);
            }
        }
    }
    for b in job.b0..job.b1 {
        if (job.smask & (1_u64 << b)) != 0 {
            let uvr = band_uv_range(job.width, job.height, b);
            let rel = (uvr.start - job.uv_base)..(uvr.end - job.uv_base);
            let len = rel.end - rel.start;
            let chunk = &src[cursor..cursor + len];
            cursor += len;
            let m = &mut uv_mirror[rel];
            if job.key {
                m.copy_from_slice(chunk);
            } else {
                xor_in_place(m, chunk);
            }
        }
    }
    Ok(())
}

fn copy_stale_bands(
    job: &MirrorJob,
    cmask: u64,
    y_mirror: &[u8],
    uv_mirror: &[u8],
    dst_y: &mut [u8],
    dst_uv: &mut [u8],
) {
    if cmask == 0 {
        return;
    }
    // Coalesce contiguous stale bands into one slice copy per plane run.
    let mut b = job.b0;
    while b < job.b1 {
        if (cmask & (1_u64 << b)) == 0 {
            b += 1;
            continue;
        }
        let start = b;
        while b < job.b1 && (cmask & (1_u64 << b)) != 0 {
            b += 1;
        }
        let y0 = band_y_range(job.width, job.height, start).start;
        let y1 = band_y_range(job.width, job.height, b - 1).end;
        dst_y[y0..y1].copy_from_slice(&y_mirror[(y0 - job.y_base)..(y1 - job.y_base)]);
        let uv0 = band_uv_range(job.width, job.height, start).start;
        let uv1 = band_uv_range(job.width, job.height, b - 1).end;
        dst_uv[uv0..uv1].copy_from_slice(&uv_mirror[(uv0 - job.uv_base)..(uv1 - job.uv_base)]);
    }
}

fn strip_byte_bounds(width: u32, height: u32, total_bands: u32, b0: u32, b1: u32) -> (usize, usize, usize, usize) {
    let y_start = if b0 < total_bands { band_y_range(width, height, b0).start } else { y_byte_len(width, height) };
    let y_end = if b1 > 0 && b1 <= total_bands { band_y_range(width, height, b1 - 1).end } else { y_start };
    let uv_start = if b0 < total_bands { band_uv_range(width, height, b0).start } else { uv_byte_len(width, height) };
    let uv_end = if b1 > 0 && b1 <= total_bands { band_uv_range(width, height, b1 - 1).end } else { uv_start };
    (y_start, y_end, uv_start, uv_end)
}

/// Client-side persistent `EAC-NV12` reference mirror with per-slot staleness tracking and 3
/// persistent worker threads so recycled output buffers only copy modified bands with zero
/// per-frame thread creation or heap allocation.
pub struct EacMirror {
    width: u32,
    height: u32,
    strip_count: usize,
    last_seq: Option<u32>,
    slot_dirty: Vec<u64>,
    strip0: MirrorSlot,
    workers: [StripWorker<MirrorSlot, MirrorJob>; WORKER_COUNT],
}

impl Default for EacMirror {
    fn default() -> Self {
        Self::new()
    }
}

impl EacMirror {
    /// Creates an empty mirror awaiting its first keyframe.
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            strip_count: 0,
            last_seq: None,
            slot_dirty: Vec::new(),
            strip0: MirrorSlot::default(),
            workers: [
                StripWorker::new("eac-unpack-1", run_mirror_slot),
                StripWorker::new("eac-unpack-2", run_mirror_slot),
                StripWorker::new("eac-unpack-3", run_mirror_slot),
            ],
        }
    }

    /// Resets sequence tracking so the next accepted frame must be a keyframe.
    pub fn reset(&mut self) {
        self.last_seq = None;
        let all = all_bands(self.height);
        self.slot_dirty.fill(all);
    }

    fn slot_mut(&mut self, index: usize) -> &mut MirrorSlot {
        if index == 0 { &mut self.strip0 } else { self.workers[index - 1].state_mut() }
    }

    /// Decompresses `payload`, applies it onto the internal reference mirror, and copies all bands
    /// stale for `dst_slot` into `(dst_y, dst_uv)`.
    pub fn apply(
        &mut self,
        payload: &[u8],
        dst_slot: usize,
        dst_y: &mut [u8],
        dst_uv: &mut [u8],
    ) -> Result<AppliedFrame, UnpackError> {
        let (header, body) = EacHeader::parse(payload).map_err(|_| UnpackError::Malformed("EAC header"))?;
        let width = u32::from(header.width);
        let height = u32::from(header.height);
        if dst_y.len() != y_byte_len(width, height) || dst_uv.len() != uv_byte_len(width, height) {
            return Err(UnpackError::Malformed("EAC destination buffer length"));
        }
        let strip_count = usize::from(header.strip_count);
        let layout_changed = self.width != width || self.height != height || self.strip_count != strip_count;
        if !header.key && (layout_changed || self.last_seq != Some(header.seq.wrapping_sub(1))) {
            return Err(UnpackError::NeedKeyFrame);
        }
        let valid_bands = all_bands(height);
        let total_bands = band_count(height);
        if layout_changed {
            self.width = width;
            self.height = height;
            self.strip_count = strip_count;
            for s in 0..STRIP_COUNT {
                if s < strip_count {
                    let (b0, b1) = strip_band_range(total_bands, s, strip_count);
                    let (y0, y1, uv0, uv1) = strip_byte_bounds(width, height, total_bands, b0, b1);
                    let slot = self.slot_mut(s);
                    slot.y_mirror.resize(y1 - y0, 0);
                    slot.uv_mirror.resize(uv1 - uv0, 0);
                } else {
                    let slot = self.slot_mut(s);
                    slot.y_mirror.clear();
                    slot.uv_mirror.clear();
                }
            }
            self.slot_dirty.fill(valid_bands);
        }
        if self.slot_dirty.len() <= dst_slot {
            self.slot_dirty.resize(dst_slot + 1, valid_bands);
        }

        let dirty = if header.key { valid_bands } else { header.dirty_bands & valid_bands };
        let copy_mask = if header.key { valid_bands } else { (dirty | self.slot_dirty[dst_slot]) & valid_bands };

        // Validate wire offsets and expected unpacked strip byte lengths before mutating mirrors.
        let mut strip_bodies: [&[u8]; STRIP_COUNT] = [&[]; STRIP_COUNT];
        let mut jobs = [MirrorJob {
            width,
            height,
            b0: 0,
            b1: 0,
            smask: 0,
            key: header.key,
            is_lz4: false,
            raw_len: 0,
            y_base: 0,
            uv_base: 0,
        }; STRIP_COUNT];
        let mut cmasks = [0_u64; STRIP_COUNT];
        let mut cursor = 0_usize;
        let mut active_decode = 0_usize;
        let mut total_decode_bytes = 0_usize;
        for s in 0..strip_count {
            let (b0, b1) = strip_band_range(total_bands, s, strip_count);
            let smask = dirty & range_mask(b0, b1);
            let expected_raw = expected_strip_raw_bytes(width, height, b0, b1, smask);
            let wire_len = header.strip_lens[s] as usize;
            let raw_len = header.strip_raw_lens[s] as usize;
            if raw_len != expected_raw {
                return Err(UnpackError::Malformed("EAC strip raw length"));
            }
            let is_lz4 = (header.strip_lz4_mask & (1_u8 << s)) != 0;
            if !is_lz4 && wire_len != raw_len {
                return Err(UnpackError::Malformed("EAC raw strip length"));
            }
            strip_bodies[s] = &body[cursor..cursor + wire_len];
            cursor += wire_len;
            let (y_base, _, uv_base, _) = strip_byte_bounds(width, height, total_bands, b0, b1);
            jobs[s] = MirrorJob { width, height, b0, b1, smask, key: header.key, is_lz4, raw_len, y_base, uv_base };
            cmasks[s] = copy_mask & range_mask(b0, b1);
            if smask != 0 && (is_lz4 || !header.key) {
                active_decode += 1;
                total_decode_bytes += raw_len;
            }
        }

        let parallel = active_decode >= 2 && total_decode_bytes >= PARALLEL_THRESHOLD_BYTES;
        let mut dispatched = [false; WORKER_COUNT];
        // Pipeline worker dispatch: copy each worker's small compressed strip and wake it before
        // processing the next strip, overlapping LZ4 + XOR across all 4 CPU cores.
        for s in 1..strip_count {
            let job = jobs[s];
            let worker = &mut self.workers[s - 1];
            if job.smask == 0 {
                worker.state_mut().result = Ok(());
            } else if parallel && (job.is_lz4 || !job.key) {
                let st = worker.state_mut();
                st.wire.clear();
                st.wire.extend_from_slice(strip_bodies[s]);
                worker.dispatch(job);
                dispatched[s - 1] = true;
            } else {
                let st = worker.state_mut();
                st.result = apply_mirror_bytes(&job, strip_bodies[s], &mut st.scratch, &mut st.y_mirror, &mut st.uv_mirror);
            }
        }

        // Run strip 0 inline on the caller thread directly against the borrowed payload slice.
        let job0 = jobs[0];
        let mut first_err = apply_mirror_bytes(
            &job0,
            strip_bodies[0],
            &mut self.strip0.scratch,
            &mut self.strip0.y_mirror,
            &mut self.strip0.uv_mirror,
        )
        .err();
        if first_err.is_none() {
            copy_stale_bands(&job0, cmasks[0], &self.strip0.y_mirror, &self.strip0.uv_mirror, dst_y, dst_uv);
        }

        for s in 1..strip_count {
            let st = if dispatched[s - 1] {
                self.workers[s - 1].wait()
            } else {
                self.workers[s - 1].state_mut()
            };
            if let Err(err) = st.result {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            } else if first_err.is_none() {
                copy_stale_bands(&jobs[s], cmasks[s], &st.y_mirror, &st.uv_mirror, dst_y, dst_uv);
            }
        }
        if let Some(err) = first_err {
            // Mirror may hold partial strip updates after corrupt LZ4; require a keyframe.
            self.reset();
            return Err(err);
        }

        for (slot_idx, slot_mask) in self.slot_dirty.iter_mut().enumerate() {
            if slot_idx == dst_slot {
                *slot_mask = 0;
            } else {
                *slot_mask = (*slot_mask | dirty) & valid_bands;
            }
        }
        self.last_seq = Some(header.seq);
        Ok(AppliedFrame {
            width,
            height,
            dirty_bands: dirty,
            full_range: header.full_range,
            deadzone_tol: header.deadzone_tol,
            key: header.key,
            seq: header.seq,
        })
    }
}

/// Auto-vectorized 8-byte-chunk XOR accumulation (`dst[i] ^= src[i]`). Both slices have equal
/// length, always a multiple of 8 bytes because EAC blocks are 8 or 16 bytes wide.
fn xor_in_place(dst: &mut [u8], src: &[u8]) {
    let (d_chunks, d_tail) = dst.as_chunks_mut::<8>();
    let (s_chunks, s_tail) = src.as_chunks::<8>();
    for (dc, sc) in d_chunks.iter_mut().zip(s_chunks.iter()) {
        *dc = (u64::from_ne_bytes(*dc) ^ u64::from_ne_bytes(*sc)).to_ne_bytes();
    }
    for (d, s) in d_tail.iter_mut().zip(s_tail.iter()) {
        *d ^= *s;
    }
}

/// Decodes one 8-byte `GL_COMPRESSED_R11_EAC` block per the Khronos OpenGL ES 3.0 specification,
/// returning row-major 4x4 unsigned 11-bit samples in `0..=2047`.
pub fn decode_r11_eac_block(block: [u8; 8]) -> [u16; 16] {
    let word = u64::from_be_bytes(block);
    let base = ((word >> 56) & 0xFF) as i32;
    let mult = ((word >> 52) & 0xF) as i32;
    let table = ((word >> 48) & 0xF) as usize;
    let center = base * 8 + 4;
    let scale = if mult == 0 { 1 } else { mult * 8 };
    let mut out = [0_u16; 16];
    for x in 0..4 {
        for y in 0..4 {
            let shift = 45 - (x * 4 + y) * 3;
            let idx = ((word >> shift) & 0x7) as usize;
            let val = center + i32::from(EAC_MOD_TABLES[table][idx]) * scale;
            out[y * 4 + x] = val.clamp(0, 2047) as u16;
        }
    }
    out
}
