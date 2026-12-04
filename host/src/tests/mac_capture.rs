use super::{cap_even_dimensions, crop_pixels, write_cropped_png};
use crate::mp4_writer::{Mp4Writer, PixelKind};
use cranvr_vt::PixelBuffer;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("cranvr-mac-capture-{tag}-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn crop_pixels_produces_even_clamped_region() {
    assert_eq!(crop_pixels(1920, 1080, [0.25, 0.25, 0.75, 0.75]), [480, 270, 960, 540]);
    let [x, y, w, h] = crop_pixels(1920, 1080, [0.8, 0.9, 0.1, 0.15]);
    assert_eq!(x % 2, 0);
    assert_eq!(y % 2, 0);
    assert_eq!(w % 2, 0);
    assert_eq!(h % 2, 0);
    assert!(x + w <= 1920 && y + h <= 1080);
}

#[test]
fn cap_even_dimensions_scales_down_preserving_even_sizes() {
    assert_eq!(cap_even_dimensions(1920, 1080, 2560), (1920, 1080));
    let (w, h) = cap_even_dimensions(3840, 2160, 2560);
    assert_eq!(w, 2560);
    assert_eq!(h, 1440);
    assert_eq!(w % 2, 0);
    assert_eq!(h % 2, 0);
}

#[test]
fn write_cropped_png_extracts_exact_region_from_bgra_buffer() {
    let dir = temp_dir("png");
    let mut buf = PixelBuffer::new_bgra(160, 100).expect("bgra pixel buffer");
    buf.with_bgra_mut(|data, stride| {
        for y in 0..100 {
            for x in 0..160 {
                let i = y * stride + x * 4;
                // Left half blue, right half red (BGRA byte order).
                if x < 80 {
                    data[i] = 240;
                    data[i + 1] = 20;
                    data[i + 2] = 10;
                } else {
                    data[i] = 10;
                    data[i + 1] = 20;
                    data[i + 2] = 240;
                }
                data[i + 3] = 255;
            }
        }
    });
    let out = dir.join("crop.png");
    let (w, h) = write_cropped_png(&buf, [0.5, 0.2, 1.0, 0.8], &out).expect("cropped png");
    assert_eq!((w, h), (80, 60));
    let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&out).unwrap()));
    let mut reader = decoder.read_info().unwrap();
    let mut rgb = vec![0u8; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut rgb).unwrap();
    assert_eq!((info.width, info.height), (80, 60));
    // Every pixel in the right half should be red (R=240, G=20, B=10).
    assert_eq!(&rgb[..3], &[240, 20, 10]);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn mp4_writer_encodes_valid_hevc_video_from_bgra_frames() {
    let dir = temp_dir("mp4");
    let out = dir.join("test.mp4");
    let mut writer = Mp4Writer::create(&out, 320, 240, 30, 4_000_000, PixelKind::Bgra).expect("create mp4 writer");
    for idx in 0..12u64 {
        let mut buf = writer.next_buffer().expect("pooled buffer");
        let shade = (idx as u8).saturating_mul(20);
        buf.with_bgra_mut(|data, stride| {
            for y in 0..240 {
                for x in 0..320 {
                    let i = y * stride + x * 4;
                    data[i] = shade;
                    data[i + 1] = 128;
                    data[i + 2] = 255 - shade;
                    data[i + 3] = 255;
                }
            }
        });
        let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !writer.is_ready() && std::time::Instant::now() < ready_deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(writer.append(&buf, (idx * 33_333) as i64).expect("append frame"), "frame {idx} should append once writer is ready");
    }
    let summary = writer.finish().expect("finish mp4");
    assert_eq!((summary.width, summary.height), (320, 240));
    assert_eq!(summary.frames, 12);
    assert!(summary.duration_ms >= 300);
    let size = std::fs::metadata(&out).unwrap().len();
    assert!(size > 1024, "expected non-empty HEVC MP4, got {size} bytes");
    std::fs::remove_dir_all(&dir).ok();
}
