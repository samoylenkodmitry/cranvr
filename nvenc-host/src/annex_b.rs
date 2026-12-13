//! Parses Annex-B HEVC and H.264 bitstreams into decoder parameter sets and keyframe flags.

use cranvr_proto::wire::Codec;

/// Video codec carried in an Annex-B bitstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecKind {
    Hevc,
    H264,
}

impl CodecKind {
    /// Converts to the wire protocol codec enum.
    pub fn into_wire(self) -> Codec {
        match self {
            Self::Hevc => Codec::Hevc,
            Self::H264 => Codec::H264,
        }
    }
}

/// Extracted parameter sets (VPS/SPS/PPS for HEVC or SPS/PPS for H.264) in Annex-B framing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParameterSets {
    bytes: Vec<u8>,
}

impl ParameterSets {
    /// Returns the raw Annex-B parameter-set bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Reports whether any parameter sets were extracted.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// Classification of one encoded Annex-B access unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitResult {
    /// True when the access unit contains an IDR or CRA keyframe slice.
    pub keyframe: bool,
    /// True when `params` was updated with new parameter sets from this unit.
    pub params_changed: bool,
    /// Number of NAL units parsed in this access unit.
    pub nal_count: usize,
}

/// Inspects an Annex-B access unit without allocating on steady P-frames.
///
/// Updates `params` only when parameter-set NAL units appear and differ from the cached bytes.
pub fn inspect_access_unit(
    codec: CodecKind,
    bitstream: &[u8],
    params: &mut ParameterSets,
    scratch: &mut Vec<u8>,
) -> SplitResult {
    scratch.clear();
    let mut keyframe = false;
    let mut nal_count = 0usize;

    let mut pos = 0usize;
    while let Some((start, sc_len)) = find_start_code(bitstream, pos) {
        let body_start = start + sc_len;
        let next = find_start_code(bitstream, body_start).map_or(bitstream.len(), |(s, _)| s);
        if body_start < next {
            nal_count += 1;
            let first = bitstream[body_start];
            match codec {
                CodecKind::Hevc => {
                    let nal_type = (first >> 1) & 0x3F;
                    if matches!(nal_type, 32..=34) {
                        scratch.extend_from_slice(&[0, 0, 0, 1]);
                        scratch.extend_from_slice(&bitstream[body_start..next]);
                    } else if matches!(nal_type, 19..=21) {
                        keyframe = true;
                    }
                }
                CodecKind::H264 => {
                    let nal_type = first & 0x1F;
                    if matches!(nal_type, 7 | 8) {
                        scratch.extend_from_slice(&[0, 0, 0, 1]);
                        scratch.extend_from_slice(&bitstream[body_start..next]);
                    } else if nal_type == 5 {
                        keyframe = true;
                    }
                }
            }
        }
        pos = next;
    }

    let params_changed = if !scratch.is_empty() && scratch.as_slice() != params.bytes.as_slice() {
        params.bytes.clear();
        params.bytes.extend_from_slice(scratch);
        true
    } else {
        false
    };

    SplitResult { keyframe, params_changed, nal_count }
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
