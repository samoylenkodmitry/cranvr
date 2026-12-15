//! Pure-Rust streaming ISOBMFF MP4 muxer for Annex-B HEVC/H.264 video and optional 48 kHz
//! 16-bit stereo PCM audio (`ipcm` / ISO/IEC 23003-5).
//!
//! Sample payloads stream directly into the `mdat` box on disk so long recordings hold only
//! per-sample offset and timing metadata in memory.

use std::{
    fs::{self, File},
    io::{BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const VIDEO_TIMESCALE: u32 = 90_000;
const AUDIO_TIMESCALE: u32 = 48_000;
const AUDIO_CHANNELS: u16 = 2;
const AUDIO_BITS_PER_SAMPLE: u16 = 16;
const AUDIO_BYTES_PER_FRAME: u32 = 4;

/// Video codec muxed into the MP4 container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mp4VideoCodec {
    Hevc,
    H264,
}

/// Summary reported after [`Mp4Muxer::finish`] finalizes the file atomically.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mp4Summary {
    pub width: u32,
    pub height: u32,
    pub video_frames: u64,
    pub audio_frames: u64,
    pub duration_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct VideoSample {
    offset: u64,
    size: u32,
    pts_ns: u64,
    sync: bool,
}

#[derive(Clone, Copy, Debug)]
struct AudioChunk {
    offset: u64,
    frames: u32,
}

/// Streams hardware-encoded Annex-B video units and optional 48 kHz s16le stereo PCM chunks into
/// any `Write + Seek` sink (such as an in-memory `Cursor<Vec<u8>>` or buffered file).
pub struct Mp4Writer<W: Write + Seek> {
    writer: Option<W>,
    mdat_start: u64,
    write_pos: u64,
    codec: Mp4VideoCodec,
    width: u32,
    height: u32,
    default_fps: u32,
    vps: Vec<Vec<u8>>,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    video_samples: Vec<VideoSample>,
    audio_chunks: Vec<AudioChunk>,
    total_audio_frames: u64,
}

impl<W: Write + Seek> Mp4Writer<W> {
    /// Writes the initial `ftyp` and 64-bit `mdat` headers into `writer`.
    pub fn new(
        mut writer: W,
        width: u32,
        height: u32,
        default_fps: u32,
        codec: Mp4VideoCodec,
    ) -> Result<Self, String> {
        if width < 2 || height < 2 {
            return Err("MP4 dimensions must be at least 2x2.".into());
        }
        let mut ftyp = Vec::with_capacity(32);
        put_box(&mut ftyp, *b"ftyp", |b| {
            b.extend_from_slice(b"mp42");
            b.extend_from_slice(&0u32.to_be_bytes());
            b.extend_from_slice(b"isom");
            b.extend_from_slice(b"iso2");
            b.extend_from_slice(b"mp41");
            b.extend_from_slice(b"mp42");
        });
        writer
            .write_all(&ftyp)
            .map_err(|e| format!("Could not write ftyp box: {e}"))?;
        let mdat_start = ftyp.len() as u64;
        let mut mdat_hdr = [0u8; 16];
        mdat_hdr[0..4].copy_from_slice(&1u32.to_be_bytes());
        mdat_hdr[4..8].copy_from_slice(b"mdat");
        mdat_hdr[8..16].copy_from_slice(&16u64.to_be_bytes());
        writer
            .write_all(&mdat_hdr)
            .map_err(|e| format!("Could not write mdat header: {e}"))?;
        let write_pos = mdat_start + 16;
        Ok(Self {
            writer: Some(writer),
            mdat_start,
            write_pos,
            codec,
            width,
            height,
            default_fps: default_fps.clamp(1, 240),
            vps: Vec::new(),
            sps: Vec::new(),
            pps: Vec::new(),
            video_samples: Vec::new(),
            audio_chunks: Vec::new(),
            total_audio_frames: 0,
        })
    }

    /// Appends one Annex-B HEVC or H.264 access unit at monotonic timestamp `pts_ns`.
    pub fn push_video_annex_b(&mut self, pts_ns: u64, annex_b: &[u8]) -> Result<(), String> {
        let mut nals = Vec::new();
        split_annex_b(annex_b, &mut nals);
        if nals.is_empty() {
            return Ok(());
        }

        let offset = self.write_pos;
        let mut sample_bytes = 0u32;
        let mut sync = false;

        for nal in nals {
            if nal.is_empty() {
                continue;
            }
            let is_param_or_aud = match self.codec {
                Mp4VideoCodec::Hevc => {
                    let nt = (nal[0] >> 1) & 0x3F;
                    match nt {
                        32 => {
                            push_unique(&mut self.vps, nal);
                            true
                        }
                        33 => {
                            push_unique(&mut self.sps, nal);
                            true
                        }
                        34 => {
                            push_unique(&mut self.pps, nal);
                            true
                        }
                        35 => true,
                        19..=21 => {
                            sync = true;
                            false
                        }
                        _ => false,
                    }
                }
                Mp4VideoCodec::H264 => {
                    let nt = nal[0] & 0x1F;
                    match nt {
                        7 => {
                            push_unique(&mut self.sps, nal);
                            true
                        }
                        8 => {
                            push_unique(&mut self.pps, nal);
                            true
                        }
                        9 => true,
                        5 => {
                            sync = true;
                            false
                        }
                        _ => false,
                    }
                }
            };
            if is_param_or_aud {
                continue;
            }
            let len = u32::try_from(nal.len()).map_err(|_| "NAL unit exceeds 4 GiB.")?;
            let writer = self.writer.as_mut().ok_or("MP4 writer already closed.")?;
            writer
                .write_all(&len.to_be_bytes())
                .and_then(|()| writer.write_all(nal))
                .map_err(|e| format!("Could not write video sample: {e}"))?;
            let added = len
                .checked_add(4)
                .ok_or_else(|| "Video sample size overflow.".to_string())?;
            sample_bytes = sample_bytes
                .checked_add(added)
                .ok_or_else(|| "Video sample size overflow.".to_string())?;
            self.write_pos = self.write_pos.saturating_add(u64::from(added));
        }

        if sample_bytes > 0 {
            self.video_samples.push(VideoSample {
                offset,
                size: sample_bytes,
                pts_ns,
                sync,
            });
        }
        Ok(())
    }

    /// Appends interleaved 48 kHz 16-bit little-endian stereo PCM bytes.
    pub fn push_audio_s16le(&mut self, pcm: &[u8]) -> Result<(), String> {
        let frames = pcm.len() / AUDIO_BYTES_PER_FRAME as usize;
        if frames == 0 {
            return Ok(());
        }
        let byte_len = frames * AUDIO_BYTES_PER_FRAME as usize;
        let offset = self.write_pos;
        let writer = self.writer.as_mut().ok_or("MP4 writer already closed.")?;
        writer
            .write_all(&pcm[..byte_len])
            .map_err(|e| format!("Could not write audio chunk: {e}"))?;
        self.write_pos = self.write_pos.saturating_add(byte_len as u64);
        let frames_u32 = u32::try_from(frames).map_err(|_| "Audio chunk frame count overflow.")?;
        self.audio_chunks.push(AudioChunk {
            offset,
            frames: frames_u32,
        });
        self.total_audio_frames = self.total_audio_frames.saturating_add(frames as u64);
        Ok(())
    }

    /// Finalizes `mdat`, writes `moov`, flushes, and returns `(Mp4Summary, writer)`.
    pub fn finish(mut self) -> Result<(Mp4Summary, W), String> {
        if self.video_samples.is_empty() {
            return Err("No video frames were recorded.".into());
        }
        let mdat_size = self.write_pos - self.mdat_start;
        let (video_durations, video_total_ticks) =
            compute_video_durations(&self.video_samples, self.default_fps);
        let movie_duration_ms = (video_total_ticks as u128 * 1000)
            .checked_div(u128::from(VIDEO_TIMESCALE))
            .unwrap_or(0) as u64;
        let audio_duration_ms = (self.total_audio_frames as u128 * 1000)
            .checked_div(u128::from(AUDIO_TIMESCALE))
            .unwrap_or(0) as u64;
        let total_ms = movie_duration_ms.max(audio_duration_ms);
        let mvhd_duration = (u128::from(total_ms) * u128::from(VIDEO_TIMESCALE) / 1000) as u64;

        let moov = self.build_moov(mvhd_duration, &video_durations, video_total_ticks);
        let mut writer = self.writer.take().ok_or("MP4 writer already closed.")?;
        writer
            .write_all(&moov)
            .map_err(|e| format!("Could not write moov box: {e}"))?;
        writer
            .seek(SeekFrom::Start(self.mdat_start + 8))
            .and_then(|_| writer.write_all(&mdat_size.to_be_bytes()))
            .and_then(|_| writer.flush())
            .map_err(|e| format!("Could not patch mdat size: {e}"))?;

        Ok((
            Mp4Summary {
                width: self.width,
                height: self.height,
                video_frames: self.video_samples.len() as u64,
                audio_frames: self.total_audio_frames,
                duration_ms: total_ms,
            },
            writer,
        ))
    }

    fn build_moov(
        &self,
        mvhd_duration: u64,
        video_durations: &[u32],
        video_total_ticks: u64,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let next_track_id = if self.total_audio_frames > 0 { 3u32 } else { 2u32 };
        put_box(&mut out, *b"moov", |moov| {
            put_full_box(moov, *b"mvhd", 1, 0, |b| {
                b.extend_from_slice(&0u64.to_be_bytes()); // creation_time
                b.extend_from_slice(&0u64.to_be_bytes()); // modification_time
                b.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
                b.extend_from_slice(&mvhd_duration.to_be_bytes());
                b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
                b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
                b.extend_from_slice(&[0u8; 10]); // reserved
                write_identity_matrix(b);
                b.extend_from_slice(&[0u8; 24]); // pre_defined
                b.extend_from_slice(&next_track_id.to_be_bytes());
            });
            self.write_video_track(moov, video_durations, video_total_ticks);
            if self.total_audio_frames > 0 {
                self.write_audio_track(moov);
            }
        });
        out
    }

    fn write_video_track(&self, moov: &mut Vec<u8>, durations: &[u32], total_ticks: u64) {
        put_box(moov, *b"trak", |trak| {
            put_full_box(trak, *b"tkhd", 1, 0x000003, |b| {
                b.extend_from_slice(&0u64.to_be_bytes());
                b.extend_from_slice(&0u64.to_be_bytes());
                b.extend_from_slice(&1u32.to_be_bytes()); // track_id
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&total_ticks.to_be_bytes());
                b.extend_from_slice(&[0u8; 8]);
                b.extend_from_slice(&0u16.to_be_bytes()); // layer
                b.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
                b.extend_from_slice(&0u16.to_be_bytes()); // volume
                b.extend_from_slice(&0u16.to_be_bytes());
                write_identity_matrix(b);
                b.extend_from_slice(&(self.width << 16).to_be_bytes());
                b.extend_from_slice(&(self.height << 16).to_be_bytes());
            });
            put_box(trak, *b"mdia", |mdia| {
                put_full_box(mdia, *b"mdhd", 1, 0, |b| {
                    b.extend_from_slice(&0u64.to_be_bytes());
                    b.extend_from_slice(&0u64.to_be_bytes());
                    b.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
                    b.extend_from_slice(&total_ticks.to_be_bytes());
                    b.extend_from_slice(&0x55C4u16.to_be_bytes()); // und
                    b.extend_from_slice(&0u16.to_be_bytes());
                });
                put_full_box(mdia, *b"hdlr", 0, 0, |b| {
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(b"vide");
                    b.extend_from_slice(&[0u8; 12]);
                    b.extend_from_slice(b"CranVR Video\0");
                });
                put_box(mdia, *b"minf", |minf| {
                    put_full_box(minf, *b"vmhd", 0, 1, |b| {
                        b.extend_from_slice(&[0u8; 8]);
                    });
                    write_dinf(minf);
                    put_box(minf, *b"stbl", |stbl| {
                        self.write_video_stsd(stbl);
                        write_rle_stts(stbl, durations);
                        let sync_indices: Vec<u32> = self
                            .video_samples
                            .iter()
                            .enumerate()
                            .filter_map(|(i, s)| s.sync.then_some(i as u32 + 1))
                            .collect();
                        if !sync_indices.is_empty() {
                            put_full_box(stbl, *b"stss", 0, 0, |b| {
                                b.extend_from_slice(&(sync_indices.len() as u32).to_be_bytes());
                                for idx in &sync_indices {
                                    b.extend_from_slice(&idx.to_be_bytes());
                                }
                            });
                        }
                        // One sample per chunk keeps offsets exact even when interleaved with audio.
                        put_full_box(stbl, *b"stsc", 0, 0, |b| {
                            b.extend_from_slice(&1u32.to_be_bytes());
                            b.extend_from_slice(&1u32.to_be_bytes());
                            b.extend_from_slice(&1u32.to_be_bytes());
                            b.extend_from_slice(&1u32.to_be_bytes());
                        });
                        put_full_box(stbl, *b"stsz", 0, 0, |b| {
                            b.extend_from_slice(&0u32.to_be_bytes());
                            b.extend_from_slice(&(self.video_samples.len() as u32).to_be_bytes());
                            for s in &self.video_samples {
                                b.extend_from_slice(&s.size.to_be_bytes());
                            }
                        });
                        put_full_box(stbl, *b"co64", 0, 0, |b| {
                            b.extend_from_slice(&(self.video_samples.len() as u32).to_be_bytes());
                            for s in &self.video_samples {
                                b.extend_from_slice(&s.offset.to_be_bytes());
                            }
                        });
                    });
                });
            });
        });
    }

    fn write_video_stsd(&self, stbl: &mut Vec<u8>) {
        put_full_box(stbl, *b"stsd", 0, 0, |stsd| {
            stsd.extend_from_slice(&1u32.to_be_bytes());
            let entry_tag = match self.codec {
                Mp4VideoCodec::Hevc => *b"hvc1",
                Mp4VideoCodec::H264 => *b"avc1",
            };
            put_box(stsd, entry_tag, |entry| {
                entry.extend_from_slice(&[0u8; 6]);
                entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
                entry.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
                entry.extend_from_slice(&(self.width as u16).to_be_bytes());
                entry.extend_from_slice(&(self.height as u16).to_be_bytes());
                entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
                entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
                entry.extend_from_slice(&0u32.to_be_bytes());
                entry.extend_from_slice(&1u16.to_be_bytes()); // frame_count
                entry.extend_from_slice(&[0u8; 32]); // compressorname
                entry.extend_from_slice(&0x0018u16.to_be_bytes()); // depth 24
                entry.extend_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined -1
                match self.codec {
                    Mp4VideoCodec::Hevc => {
                        put_box(entry, *b"hvcC", |cfg| self.write_hvcc(cfg));
                    }
                    Mp4VideoCodec::H264 => {
                        put_box(entry, *b"avcC", |cfg| self.write_avcc(cfg));
                    }
                }
            });
        });
    }

    fn write_hvcc(&self, cfg: &mut Vec<u8>) {
        cfg.push(1); // configurationVersion
        let ptl = self
            .sps
            .first()
            .and_then(|sps| parse_hevc_ptl(sps))
            .unwrap_or([
                0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78,
            ]);
        cfg.extend_from_slice(&ptl);
        cfg.extend_from_slice(&0xF000u16.to_be_bytes()); // min_spatial_segmentation_idc
        cfg.push(0xFC); // parallelismType
        cfg.push(0xFD); // chromaFormat = 1 (4:2:0)
        cfg.push(0xF8); // bitDepthLumaMinus8 = 0
        cfg.push(0xF8); // bitDepthChromaMinus8 = 0
        cfg.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate
        cfg.push(0x0F); // lengthSizeMinusOne = 3 (4-byte NAL lengths)

        let arrays: &[(u8, &[Vec<u8>])] = &[(32, &self.vps), (33, &self.sps), (34, &self.pps)];
        let non_empty = arrays.iter().filter(|(_, list)| !list.is_empty()).count() as u8;
        cfg.push(non_empty);
        for &(nal_type, list) in arrays {
            if list.is_empty() {
                continue;
            }
            cfg.push(0x80 | nal_type);
            cfg.extend_from_slice(&(list.len() as u16).to_be_bytes());
            for nal in list {
                cfg.extend_from_slice(&(nal.len() as u16).to_be_bytes());
                cfg.extend_from_slice(nal);
            }
        }
    }

    fn write_avcc(&self, cfg: &mut Vec<u8>) {
        let (profile, compat, level) = self
            .sps
            .first()
            .filter(|s| s.len() >= 4)
            .map_or((0x64, 0x00, 0x2A), |s| (s[1], s[2], s[3]));
        cfg.push(1); // configurationVersion
        cfg.push(profile);
        cfg.push(compat);
        cfg.push(level);
        cfg.push(0xFF); // lengthSizeMinusOne = 3
        cfg.push(0xE0 | (self.sps.len().min(31) as u8));
        for sps in self.sps.iter().take(31) {
            cfg.extend_from_slice(&(sps.len() as u16).to_be_bytes());
            cfg.extend_from_slice(sps);
        }
        cfg.push(self.pps.len().min(255) as u8);
        for pps in self.pps.iter().take(255) {
            cfg.extend_from_slice(&(pps.len() as u16).to_be_bytes());
            cfg.extend_from_slice(pps);
        }
    }

    fn write_audio_track(&self, moov: &mut Vec<u8>) {
        let mvhd_ticks =
            (u128::from(self.total_audio_frames) * u128::from(VIDEO_TIMESCALE) / u128::from(AUDIO_TIMESCALE)) as u64;
        put_box(moov, *b"trak", |trak| {
            put_full_box(trak, *b"tkhd", 1, 0x000003, |b| {
                b.extend_from_slice(&0u64.to_be_bytes());
                b.extend_from_slice(&0u64.to_be_bytes());
                b.extend_from_slice(&2u32.to_be_bytes()); // track_id
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&mvhd_ticks.to_be_bytes());
                b.extend_from_slice(&[0u8; 8]);
                b.extend_from_slice(&0u16.to_be_bytes());
                b.extend_from_slice(&1u16.to_be_bytes()); // alternate_group
                b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
                b.extend_from_slice(&0u16.to_be_bytes());
                write_identity_matrix(b);
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&0u32.to_be_bytes());
            });
            put_box(trak, *b"mdia", |mdia| {
                put_full_box(mdia, *b"mdhd", 1, 0, |b| {
                    b.extend_from_slice(&0u64.to_be_bytes());
                    b.extend_from_slice(&0u64.to_be_bytes());
                    b.extend_from_slice(&AUDIO_TIMESCALE.to_be_bytes());
                    b.extend_from_slice(&self.total_audio_frames.to_be_bytes());
                    b.extend_from_slice(&0x55C4u16.to_be_bytes());
                    b.extend_from_slice(&0u16.to_be_bytes());
                });
                put_full_box(mdia, *b"hdlr", 0, 0, |b| {
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(b"soun");
                    b.extend_from_slice(&[0u8; 12]);
                    b.extend_from_slice(b"CranVR Audio\0");
                });
                put_box(mdia, *b"minf", |minf| {
                    put_full_box(minf, *b"smhd", 0, 0, |b| {
                        b.extend_from_slice(&[0u8; 4]);
                    });
                    write_dinf(minf);
                    put_box(minf, *b"stbl", |stbl| {
                        // ISO/IEC 23003-5 uncompressed integer PCM (`ipcm` + `pcmC`).
                        put_full_box(stbl, *b"stsd", 0, 0, |stsd| {
                            stsd.extend_from_slice(&1u32.to_be_bytes());
                            put_box(stsd, *b"ipcm", |entry| {
                                entry.extend_from_slice(&[0u8; 6]);
                                entry.extend_from_slice(&1u16.to_be_bytes());
                                entry.extend_from_slice(&[0u8; 8]);
                                entry.extend_from_slice(&AUDIO_CHANNELS.to_be_bytes());
                                entry.extend_from_slice(&AUDIO_BITS_PER_SAMPLE.to_be_bytes());
                                entry.extend_from_slice(&0u16.to_be_bytes());
                                entry.extend_from_slice(&0u16.to_be_bytes());
                                entry.extend_from_slice(&(AUDIO_TIMESCALE << 16).to_be_bytes());
                                put_full_box(entry, *b"pcmC", 0, 0, |pcmc| {
                                    pcmc.push(1); // little-endian
                                    pcmc.push(AUDIO_BITS_PER_SAMPLE as u8);
                                });
                            });
                        });
                        put_full_box(stbl, *b"stts", 0, 0, |b| {
                            let sample_count = self.total_audio_frames.min(u64::from(u32::MAX)) as u32;
                            b.extend_from_slice(&1u32.to_be_bytes());
                            b.extend_from_slice(&sample_count.to_be_bytes());
                            b.extend_from_slice(&1u32.to_be_bytes());
                        });
                        let mut stsc_entries: Vec<(u32, u32)> = Vec::new();
                        for (idx, chunk) in self.audio_chunks.iter().enumerate() {
                            if stsc_entries.last().is_none_or(|&(_, f)| f != chunk.frames) {
                                stsc_entries.push((idx as u32 + 1, chunk.frames));
                            }
                        }
                        put_full_box(stbl, *b"stsc", 0, 0, |b| {
                            b.extend_from_slice(&(stsc_entries.len() as u32).to_be_bytes());
                            for &(first_chunk, samples_per_chunk) in &stsc_entries {
                                b.extend_from_slice(&first_chunk.to_be_bytes());
                                b.extend_from_slice(&samples_per_chunk.to_be_bytes());
                                b.extend_from_slice(&1u32.to_be_bytes());
                            }
                        });
                        put_full_box(stbl, *b"stsz", 0, 0, |b| {
                            let sample_count = self.total_audio_frames.min(u64::from(u32::MAX)) as u32;
                            b.extend_from_slice(&AUDIO_BYTES_PER_FRAME.to_be_bytes());
                            b.extend_from_slice(&sample_count.to_be_bytes());
                        });
                        put_full_box(stbl, *b"co64", 0, 0, |b| {
                            b.extend_from_slice(&(self.audio_chunks.len() as u32).to_be_bytes());
                            for chunk in &self.audio_chunks {
                                b.extend_from_slice(&chunk.offset.to_be_bytes());
                            }
                        });
                    });
                });
            });
        });
    }
}

/// Atomic `.mp4` file wrapper over [`Mp4Writer<BufWriter<File>>`].
pub struct Mp4Muxer {
    final_path: PathBuf,
    tmp_path: PathBuf,
    inner: Option<Mp4Writer<BufWriter<File>>>,
    finished: bool,
}

impl Mp4Muxer {
    /// Creates a temporary file beside `out` and writes the initial `ftyp` and `mdat` headers.
    pub fn create(
        out: &Path,
        width: u32,
        height: u32,
        default_fps: u32,
        codec: Mp4VideoCodec,
    ) -> Result<Self, String> {
        if let Some(dir) = out.parent() {
            fs::create_dir_all(dir)
                .map_err(|e| format!("Could not create recording directory: {e}"))?;
        }
        let name = out
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("cranvr-recording.mp4");
        let tmp_path = out
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!(".{name}.tmp"));
        let file = File::create(&tmp_path)
            .map_err(|e| format!("Could not create recording file: {e}"))?;
        let writer = BufWriter::with_capacity(256 * 1024, file);
        let inner = Mp4Writer::new(writer, width, height, default_fps, codec)?;
        Ok(Self {
            final_path: out.to_path_buf(),
            tmp_path,
            inner: Some(inner),
            finished: false,
        })
    }

    /// Appends one Annex-B HEVC or H.264 access unit at monotonic timestamp `pts_ns`.
    pub fn push_video_annex_b(&mut self, pts_ns: u64, annex_b: &[u8]) -> Result<(), String> {
        self.inner
            .as_mut()
            .ok_or("MP4 writer already closed.")?
            .push_video_annex_b(pts_ns, annex_b)
    }

    /// Appends interleaved 48 kHz 16-bit little-endian stereo PCM bytes.
    pub fn push_audio_s16le(&mut self, pcm: &[u8]) -> Result<(), String> {
        self.inner
            .as_mut()
            .ok_or("MP4 writer already closed.")?
            .push_audio_s16le(pcm)
    }

    /// Finalizes `mdat`, writes `moov`, flushes to disk and atomically renames into place.
    pub fn finish(mut self) -> Result<Mp4Summary, String> {
        let inner = self.inner.take().ok_or("MP4 writer already closed.")?;
        let (summary, writer) = inner.finish()?;
        drop(writer);
        fs::rename(&self.tmp_path, &self.final_path)
            .map_err(|e| format!("Could not finalize MP4 file: {e}"))?;
        self.finished = true;
        Ok(summary)
    }
}

impl Drop for Mp4Muxer {
    fn drop(&mut self) {
        if !self.finished {
            drop(self.inner.take());
            let _ = fs::remove_file(&self.tmp_path);
        }
    }
}

fn push_unique(list: &mut Vec<Vec<u8>>, nal: &[u8]) {
    if !list.iter().any(|existing| existing.as_slice() == nal) {
        list.push(nal.to_vec());
    }
}

fn split_annex_b<'a>(data: &'a [u8], out: &mut Vec<&'a [u8]>) {
    out.clear();
    let mut pos = 0usize;
    while let Some((start, sc_len)) = find_start_code(data, pos) {
        let body = start + sc_len;
        let next = find_start_code(data, body).map_or(data.len(), |(s, _)| s);
        if body < next {
            out.push(&data[body..next]);
        }
        pos = next;
    }
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                return Some((i, 3));
            }
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, 4));
            }
        }
        i += 1;
    }
    None
}

fn parse_hevc_ptl(sps_nal: &[u8]) -> Option<[u8; 12]> {
    if sps_nal.len() < 15 {
        return None;
    }
    // Strip emulation-prevention 0x03 bytes from the first 16 RBSP bytes after the 2-byte NAL hdr.
    let mut rbsp = Vec::with_capacity(16);
    let body = &sps_nal[2..];
    let mut i = 0usize;
    while i < body.len() && rbsp.len() < 16 {
        if i + 2 < body.len() && body[i] == 0 && body[i + 1] == 0 && body[i + 2] == 3 {
            rbsp.push(0);
            rbsp.push(0);
            i += 3;
        } else {
            rbsp.push(body[i]);
            i += 1;
        }
    }
    // Byte 0 of SPS RBSP holds vps_id (4), max_sub_layers_minus1 (3), temporal_id_nesting (1).
    // Bytes 1..13 hold general_profile_space through general_level_idc directly.
    if rbsp.len() < 13 {
        return None;
    }
    let mut out = [0u8; 12];
    out.copy_from_slice(&rbsp[1..13]);
    Some(out)
}

fn compute_video_durations(samples: &[VideoSample], default_fps: u32) -> (Vec<u32>, u64) {
    let default_delta = (VIDEO_TIMESCALE / default_fps.max(1)).max(1);
    let mut deltas = Vec::with_capacity(samples.len());
    let mut total = 0u64;
    for i in 0..samples.len() {
        let delta = if i + 1 < samples.len() {
            let dt_ns = samples[i + 1].pts_ns.saturating_sub(samples[i].pts_ns);
            let ticks = ((u128::from(dt_ns) * u128::from(VIDEO_TIMESCALE) + 500_000_000)
                / 1_000_000_000) as u64;
            if ticks == 0 {
                default_delta
            } else {
                ticks.min(u64::from(VIDEO_TIMESCALE * 5)) as u32
            }
        } else {
            deltas.last().copied().unwrap_or(default_delta)
        };
        deltas.push(delta);
        total = total.saturating_add(u64::from(delta));
    }
    (deltas, total)
}

fn write_rle_stts(stbl: &mut Vec<u8>, durations: &[u32]) {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in durations {
        if let Some(last) = runs.last_mut().filter(|(_, val)| *val == d) {
            last.0 += 1;
        } else {
            runs.push((1, d));
        }
    }
    put_full_box(stbl, *b"stts", 0, 0, |b| {
        b.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for &(count, delta) in &runs {
            b.extend_from_slice(&count.to_be_bytes());
            b.extend_from_slice(&delta.to_be_bytes());
        }
    });
}

fn write_dinf(minf: &mut Vec<u8>) {
    put_box(minf, *b"dinf", |dinf| {
        put_full_box(dinf, *b"dref", 0, 0, |dref| {
            dref.extend_from_slice(&1u32.to_be_bytes());
            put_full_box(dref, *b"url ", 0, 1, |_| {});
        });
    });
}

fn write_identity_matrix(out: &mut Vec<u8>) {
    let matrix: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
    for word in matrix {
        out.extend_from_slice(&word.to_be_bytes());
    }
}

fn put_box(out: &mut Vec<u8>, tag: [u8; 4], fill: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&tag);
    fill(out);
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn put_full_box(
    out: &mut Vec<u8>,
    tag: [u8; 4],
    version: u8,
    flags: u32,
    fill: impl FnOnce(&mut Vec<u8>),
) {
    put_box(out, tag, |b| {
        let vf = (u32::from(version) << 24) | (flags & 0x00FF_FFFF);
        b.extend_from_slice(&vf.to_be_bytes());
        fill(b);
    });
}

