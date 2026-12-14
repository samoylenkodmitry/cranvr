//! Hardware benchmark of this Mac's Metal composer, 11-bit EAC encoder, and VideoToolbox HEVC
//! encoder across candidate foveation levels and resolutions (`--benchmark-settings`).

use crate::{
    eac::{EacEncoder, EacSource},
    eye_encoder_config,
    render::{ComposeParams, Renderer},
};
use cranvr_common::foveation::{Foveation, FoveationLevel};
use cranvr_vt::{BitDepth, Encoder, PixelBuffer};
use serde::{Deserialize, Serialize};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

const QUEST_3_EYE: [u32; 2] = [1680, 1760];
const QUEST_3_FOV_L: [f32; 4] = [-1.3764, 0.8391, 0.9657, -1.4281];
const QUEST_3_FOV_R: [f32; 4] = [-0.8391, 1.3764, 0.9657, -1.4281];
const WARMUP_FRAMES: usize = 6;
const SAMPLE_FRAMES: usize = 20;

/// Measured compose, encode, and sustained throughput metrics for one candidate stream profile.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProfileScore {
    pub id: String,
    pub codec: String,
    pub foveation: String,
    pub eye_width: u32,
    pub eye_height: u32,
    pub encoded_width: u32,
    pub encoded_height: u32,
    pub ten_bit: bool,
    pub slices: u8,
    pub render_ms: f64,
    pub gpu_ms: f64,
    pub encode_ms: f64,
    pub encode_p95_ms: f64,
    pub max_fps: f64,
    pub avg_kb: f64,
}

/// Complete Mac processor and encoder benchmark output emitted as `@cranvr {"type":"benchmark",...}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub gpu: String,
    pub profiles: Vec<ProfileScore>,
}

/// High-detail procedural eye image whose panning crop stresses both HEVC motion estimation and
/// EAC block coding realistically without needing a running game.
fn synthetic_eye(width: usize, height: usize, seed: u32) -> Result<PixelBuffer, String> {
    let mut buf = PixelBuffer::new_bgra(width, height).ok_or("no benchmark eye buffer")?;
    buf.with_bgra_mut(|data, stride| {
        for y in 0..height {
            let row = &mut data[y * stride..y * stride + width * 4];
            let fy = y as u32;
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let fx = x as u32;
                let h = (fx.wrapping_mul(374_761_393) ^ fy.wrapping_mul(668_265_263) ^ seed)
                    .wrapping_mul(1_274_126_177);
                let grain = ((h >> 24) & 0x1F) as u8;
                let grid = if fx % 64 < 2 || fy % 64 < 2 { 180u8 } else { 0u8 };
                let r = (((fx * 200) / width.max(1) as u32) as u8).saturating_add(grain).max(grid);
                let g = (((fy * 190) / height.max(1) as u32) as u8).saturating_add(grain / 2).max(grid / 2);
                let b = ((((fx + fy) * 160) / (width + height).max(1) as u32) as u8).saturating_add(24);
                *px = [b, g, r, 255];
            }
        }
    });
    Ok(buf)
}

fn compose_params(eye_w: u32, eye_h: u32, fov: Option<&Foveation>, full_range: bool, frame: usize) -> ComposeParams {
    // Pan source crop smoothly across frames to generate realistic inter-frame motion.
    let shift = ((frame % 24) as f32) * 0.004;
    let rect = [shift, shift * 0.5, 0.9, 0.9];
    let mut params = ComposeParams {
        fov: [QUEST_3_FOV_L, QUEST_3_FOV_R],
        src_fov: [QUEST_3_FOV_L, QUEST_3_FOV_R],
        src_rect: [rect, rect],
        eye_w,
        eye_h,
        full_range: u32::from(full_range),
        ..Default::default()
    };
    params.set_foveation(fov);
    params
}

fn percentile(values: &mut [f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    let idx = ((values.len() - 1) as f64 * p).round() as usize;
    values[idx.min(values.len() - 1)]
}

struct Eyes<'a> {
    left: &'a PixelBuffer,
    right: &'a PixelBuffer,
    size: [u32; 2],
}

struct HevcCase {
    id: &'static str,
    level: FoveationLevel,
    ten_bit: bool,
    slices: u8,
}

fn bench_eac(renderer: &mut Renderer, eyes: &Eyes<'_>, id: &str, level: FoveationLevel) -> Result<ProfileScore, String> {
    let eye = eyes.size;
    let fov = level.config().map(|cfg| Foveation::new(eye, &cfg.centered(QUEST_3_FOV_L)));
    let (enc_eye_w, enc_eye_h) = fov.map_or((eye[0], eye[1]), |f| (f.optimized[0], f.optimized[1]));
    let mut enc = EacEncoder::new(renderer, enc_eye_w * 2, enc_eye_h, true, true, 120.0)?;
    let mut render_ms = Vec::with_capacity(SAMPLE_FRAMES);
    let mut gpu_ms = Vec::with_capacity(SAMPLE_FRAMES);
    let mut pack_ms = Vec::with_capacity(SAMPLE_FRAMES);
    let mut bytes = 0usize;
    let mut wall_start = Instant::now();
    for i in 0..(WARMUP_FRAMES + SAMPLE_FRAMES) {
        if i == WARMUP_FRAMES {
            wall_start = Instant::now();
        }
        let params = compose_params(enc_eye_w, enc_eye_h, fov.as_ref(), true, i);
        let out = enc
            .encode(renderer, EacSource::Game { left: eyes.left, right: eyes.right, params }, i == 0)
            .map_err(|e| format!("{id}: {e}"))?;
        if i >= WARMUP_FRAMES {
            render_ms.push(out.wall_s * 1000.0);
            gpu_ms.push(out.gpu_s * 1000.0);
            pack_ms.push(out.pack_time.as_secs_f64() * 1000.0);
            bytes += out.bytes.len();
        }
    }
    let wall_s = wall_start.elapsed().as_secs_f64().max(1e-6);
    Ok(ProfileScore {
        id: id.into(),
        codec: "eac".into(),
        foveation: level.name().into(),
        eye_width: eye[0],
        eye_height: eye[1],
        encoded_width: enc_eye_w * 2,
        encoded_height: enc_eye_h,
        ten_bit: true,
        slices: 1,
        render_ms: percentile(&mut render_ms, 0.5),
        gpu_ms: percentile(&mut gpu_ms, 0.5),
        encode_ms: percentile(&mut pack_ms, 0.5),
        encode_p95_ms: percentile(&mut pack_ms, 0.95),
        max_fps: SAMPLE_FRAMES as f64 / wall_s,
        avg_kb: (bytes as f64) / (SAMPLE_FRAMES as f64 * 1000.0),
    })
}

fn bench_hevc(renderer: &mut Renderer, eyes: &Eyes<'_>, case: HevcCase) -> Result<ProfileScore, String> {
    let HevcCase { id, level, ten_bit, slices } = case;
    let eye = eyes.size;
    let fov = level.config().map(|cfg| Foveation::new(eye, &cfg.centered(QUEST_3_FOV_L)));
    let (enc_eye_w, enc_eye_h) = fov.map_or((eye[0], eye[1]), |f| (f.optimized[0], f.optimized[1]));
    let slice_count = usize::from(slices.clamp(1, 2));
    let slice_size = if slice_count == 2 { [enc_eye_w, enc_eye_h] } else { [enc_eye_w * 2, enc_eye_h] };
    let mut cfg = eye_encoder_config(slice_size, 120.0, false, 150_000_000 / slice_count as u64, false);
    cfg.bit_depth = if ten_bit { BitDepth::Ten } else { BitDepth::Eight };
    let (tx, rx) = mpsc::channel();
    let mut encoders = Vec::with_capacity(slice_count);
    for _ in 0..slice_count {
        let tx = tx.clone();
        encoders.push(Encoder::with_output(&cfg, move |frame| {
            tx.send((frame.timestamp_ns, frame.encode_time, frame.data.len())).ok();
        })?);
    }
    let mut render_ms = Vec::with_capacity(SAMPLE_FRAMES);
    let mut gpu_ms = Vec::with_capacity(SAMPLE_FRAMES);
    let mut encode_ms = Vec::with_capacity(SAMPLE_FRAMES);
    let mut bytes = 0usize;
    let total = WARMUP_FRAMES + SAMPLE_FRAMES;
    // Allow 1 frame in flight on VideoToolbox while Metal composes the next frame, matching the
    // live host pipeline.
    let mut in_flight = 0usize;
    let drain_one = |encode_ms: &mut Vec<f64>, bytes: &mut usize| -> Result<(), String> {
        let mut max_enc = 0.0f64;
        let mut frame_bytes = 0usize;
        let mut ts_out = 0u64;
        for _ in 0..slice_count {
            let (ts, et, len) = rx
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| format!("{id}: encoder timed out"))?;
            ts_out = ts;
            max_enc = max_enc.max(et.as_secs_f64() * 1000.0);
            frame_bytes += len;
        }
        if ts_out as usize >= WARMUP_FRAMES {
            encode_ms.push(max_enc);
            *bytes += frame_bytes;
        }
        Ok(())
    };
    let mut wall_start = Instant::now();
    for i in 0..total {
        if i == WARMUP_FRAMES {
            wall_start = Instant::now();
        }
        let t_render = Instant::now();
        let mut buffers = Vec::with_capacity(slice_count);
        let mut pending = Vec::with_capacity(slice_count);
        for (slice_idx, enc) in encoders.iter().enumerate() {
            let buf = enc.pixel_buffer().ok_or_else(|| format!("{id}: no pixel buffer"))?;
            let mut p = compose_params(enc_eye_w, enc_eye_h, fov.as_ref(), false, i);
            p.eye_offset = slice_idx as u32;
            let disp = renderer.begin_compose(&buf, eyes.left, eyes.right, &p).map_err(|e| format!("{id}: {e}"))?;
            buffers.push(buf);
            pending.push(disp);
        }
        let mut r_gpu = 0.0;
        let pts = Duration::from_secs_f64(i as f64 / 120.0);
        for (slice_idx, (disp, buf)) in pending.into_iter().zip(buffers).enumerate() {
            renderer.finish(disp).map_err(|e| format!("{id}: {e}"))?;
            r_gpu += renderer.last_gpu_s * 1000.0;
            encoders[slice_idx].encode(&buf, pts, i as u64, i == 0)?;
        }
        let r_wall = t_render.elapsed().as_secs_f64() * 1000.0;
        if i >= WARMUP_FRAMES {
            render_ms.push(r_wall);
            gpu_ms.push(r_gpu);
        }
        in_flight += 1;
        if in_flight >= 2 {
            drain_one(&mut encode_ms, &mut bytes)?;
            in_flight -= 1;
        }
    }
    while in_flight > 0 {
        drain_one(&mut encode_ms, &mut bytes)?;
        in_flight -= 1;
    }
    let wall_s = wall_start.elapsed().as_secs_f64().max(1e-6);
    Ok(ProfileScore {
        id: id.into(),
        codec: "hevc".into(),
        foveation: level.name().into(),
        eye_width: eye[0],
        eye_height: eye[1],
        encoded_width: enc_eye_w * 2,
        encoded_height: enc_eye_h,
        ten_bit,
        slices,
        render_ms: percentile(&mut render_ms, 0.5),
        gpu_ms: percentile(&mut gpu_ms, 0.5),
        encode_ms: percentile(&mut encode_ms, 0.5),
        encode_p95_ms: percentile(&mut encode_ms, 0.95),
        max_fps: SAMPLE_FRAMES as f64 / wall_s,
        avg_kb: (bytes as f64) / (SAMPLE_FRAMES as f64 * 1000.0),
    })
}

/// Runs the processor and encoder benchmark on this Mac and returns measured timings for each mode.
pub fn run(eye: [u32; 2]) -> Result<Report, String> {
    let mut renderer = Renderer::new()?;
    let gpu = renderer.device_name().to_string();
    let left = synthetic_eye(eye[0] as usize, eye[1] as usize, 0x1357_9BDF)?;
    let right = synthetic_eye(eye[0] as usize, eye[1] as usize, 0x2468_ACE0)?;
    let eyes = Eyes { left: &left, right: &right, size: eye };
    let hevc_cases = [
        HevcCase { id: "hevc_high_8", level: FoveationLevel::High, ten_bit: false, slices: 2 },
        HevcCase { id: "hevc_high_10", level: FoveationLevel::High, ten_bit: true, slices: 2 },
        HevcCase { id: "hevc_medium_10", level: FoveationLevel::Medium, ten_bit: true, slices: 2 },
        HevcCase { id: "hevc_low_8", level: FoveationLevel::Low, ten_bit: false, slices: 2 },
        HevcCase { id: "hevc_off_8", level: FoveationLevel::Off, ten_bit: false, slices: 2 },
        HevcCase { id: "hevc_off_10", level: FoveationLevel::Off, ten_bit: true, slices: 2 },
    ];
    let mut profiles = vec![
        bench_eac(&mut renderer, &eyes, "eac_high", FoveationLevel::High)?,
        bench_eac(&mut renderer, &eyes, "eac_medium", FoveationLevel::Medium)?,
    ];
    for case in hevc_cases {
        profiles.push(bench_hevc(&mut renderer, &eyes, case)?);
    }
    let panel = crate::game_eye::scaled(eye, cranvr_common::game_sizes::MAX_GAME_SCALE);
    let panel_eye = [panel.0 & !7, panel.1 & !1];
    if panel_eye[0] > eye[0] && panel_eye[1] > eye[1] {
        let panel_left = synthetic_eye(panel_eye[0] as usize, panel_eye[1] as usize, 0x1357_9BDF)?;
        let panel_right = synthetic_eye(panel_eye[0] as usize, panel_eye[1] as usize, 0x2468_ACE0)?;
        let panel_eyes = Eyes { left: &panel_left, right: &panel_right, size: panel_eye };
        profiles.push(bench_hevc(
            &mut renderer,
            &panel_eyes,
            HevcCase { id: "hevc_panel_medium_10", level: FoveationLevel::Medium, ten_bit: true, slices: 2 },
        )?);
    }
    Ok(Report { gpu, profiles })
}

/// Entry point for `cranvr-host --benchmark-settings [WxH]`.
pub fn cli_main(args: &[String]) -> ! {
    crate::status::enable();
    let eye = args
        .first()
        .and_then(|s| crate::parse_size(s))
        .map_or(QUEST_3_EYE, |(w, h)| [w & !7, h & !1]);
    match run(eye) {
        Ok(report) => {
            crate::status::emit(serde_json::json!({"type": "benchmark", "ok": true, "report": report}));
            std::process::exit(0);
        }
        Err(message) => {
            crate::status::emit(serde_json::json!({"type": "benchmark", "ok": false, "message": message}));
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
#[path = "tests/benchmark.rs"]
mod tests;
