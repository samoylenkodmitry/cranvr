use super::*;

/// A grid with `lit` samples at `level` and the rest at 0.
fn grid(lit: usize, level: u8) -> Grid {
    let mut grid = Grid::default();
    grid.0[..lit].fill(level);
    grid
}

fn lit() -> Grid {
    grid(SAMPLES, 200)
}

fn black() -> Grid {
    grid(0, 0)
}

/// Runs the checks and returns the number of the one that reported, counting from 1.
fn reported_at(detector: &mut Detector, checks: &[(Grid, Grid)]) -> Option<usize> {
    checks.iter().position(|(left, right)| detector.check(left, right).is_some()).map(|i| i + 1)
}

fn repeated(left: fn() -> Grid, right: fn() -> Grid, times: usize) -> Vec<(Grid, Grid)> {
    (0..times).map(|_| (left(), right())).collect()
}

#[test]
fn a_black_right_eye_beside_a_lit_left_eye_reports_once_after_four_checks() {
    let mut detector = Detector::default();
    let checks = repeated(lit, black, 10);
    assert_eq!(reported_at(&mut detector, &checks), Some(4));
    // The later checks stay silent
    assert_eq!(detector.check(&lit(), &black()), None);
}

#[test]
fn two_lit_eyes_never_report() {
    let mut detector = Detector::default();
    assert_eq!(reported_at(&mut detector, &repeated(lit, lit, 20)), None);
}

#[test]
fn two_dark_eyes_such_as_a_loading_screen_do_not_report_before_the_limit() {
    let mut detector = Detector::default();
    // The 42 seconds of a game that loaded and then drew both eyes, and then some
    assert_eq!(reported_at(&mut detector, &repeated(black, black, 60)), None);
    assert_eq!(reported_at(&mut detector, &repeated(black, black, DARK_CHECKS as usize - 60 - 1)), None);
    assert_eq!(detector.check(&black(), &black()), Some(Symptom::BothEyes));
    // The later checks stay silent
    assert_eq!(detector.check(&black(), &black()), None);
}

#[test]
fn a_black_right_eye_beside_a_lit_left_eye_is_the_right_eye_symptom() {
    let mut detector = Detector::default();
    for _ in 1..CHECKS_IN_A_ROW {
        assert_eq!(detector.check(&lit(), &black()), None);
    }
    assert_eq!(detector.check(&lit(), &black()), Some(Symptom::RightEye));
    assert_eq!(Symptom::RightEye.eye(), "right");
    assert_eq!(Symptom::BothEyes.eye(), "both");
}

#[test]
fn a_lit_sample_or_a_lit_eye_in_the_dark_resets_the_count() {
    let mut detector = Detector::default();
    // A loading screen with one lit sample, such as a spinner, is not black
    let mut checks = repeated(black, black, DARK_CHECKS as usize - 1);
    checks.push((grid(1, 255), black()));
    checks.extend(repeated(black, black, DARK_CHECKS as usize - 1));
    assert_eq!(reported_at(&mut detector, &checks), None);
    // A lit left eye in the dark resets it, and a full stretch after it reports
    let mut checks = repeated(black, black, DARK_CHECKS as usize - 1);
    checks.push((lit(), grid(1, 255)));
    checks.extend(repeated(black, black, DARK_CHECKS as usize));
    assert_eq!(reported_at(&mut Detector::default(), &checks), Some(checks.len()));
}

#[test]
fn a_dark_stretch_after_a_picture_in_both_eyes_never_reports() {
    // Half-Life: Alyx: its menu in both eyes, then a level load of black frames for more than
    // 90 seconds. A report then ended the load.
    let mut detector = Detector::default();
    let mut checks = repeated(black, black, 15);
    checks.push((lit(), lit()));
    checks.extend(repeated(black, black, DARK_CHECKS as usize * 3));
    checks.extend(repeated(lit, black, CHECKS_IN_A_ROW as usize * 3));
    assert_eq!(reported_at(&mut detector, &checks), None);
}

#[test]
fn a_dim_left_eye_and_a_few_bright_pixels_are_not_content() {
    let mut detector = Detector::default();
    // Below the lit level, as a nearly black scene reads
    let dim = (0..20).map(|_| (grid(SAMPLES, LIT_LEVEL), black())).collect::<Vec<_>>();
    assert_eq!(reported_at(&mut detector, &dim), None);
    // Fewer lit samples than content needs, as a cursor on a black screen
    let cursor = (0..20).map(|_| (grid(CONTENT_SAMPLES - 1, 255), black())).collect::<Vec<_>>();
    assert_eq!(reported_at(&mut detector, &cursor), None);
    // Exactly enough lit samples count
    let enough = (0..CHECKS_IN_A_ROW as usize).map(|_| (grid(CONTENT_SAMPLES, 255), black())).collect::<Vec<_>>();
    assert_eq!(reported_at(&mut detector, &enough), Some(4));
}

#[test]
fn a_right_eye_with_one_lit_sample_is_not_black() {
    let mut detector = Detector::default();
    let checks = (0..20).map(|_| (lit(), grid(1, 255))).collect::<Vec<_>>();
    assert_eq!(reported_at(&mut detector, &checks), None);
}

#[test]
fn a_flicker_between_states_resets_the_count() {
    let mut detector = Detector::default();
    // Three bad checks, then one with both eyes lit, again and again: never four in a row
    let mut checks = Vec::new();
    for _ in 0..10 {
        checks.extend(repeated(lit, black, 3));
        checks.push((lit(), lit()));
    }
    assert_eq!(reported_at(&mut detector, &checks), None);
    // A loading screen between the checks resets the count as well
    let mut checks = repeated(lit, black, 3);
    checks.push((black(), black()));
    checks.extend(repeated(lit, black, 3));
    assert_eq!(reported_at(&mut Detector::default(), &checks), None);
    // The right count after the interruption reports
    checks.push((lit(), black()));
    assert_eq!(reported_at(&mut Detector::default(), &checks), Some(checks.len()));
}

#[test]
fn an_unreadable_check_resets_the_count() {
    let mut detector = Detector::default();
    for _ in 0..3 {
        assert_eq!(detector.check(&lit(), &black()), None);
    }
    detector.unreadable();
    assert_eq!(detector.check(&lit(), &black()), None);
    assert_eq!(detector.check(&lit(), &black()), None);
    assert_eq!(detector.check(&lit(), &black()), None);
    assert_eq!(detector.check(&lit(), &black()), Some(Symptom::RightEye));
    // The same holds for the dark count
    let mut detector = Detector::default();
    for _ in 0..DARK_CHECKS - 1 {
        assert_eq!(detector.check(&black(), &black()), None);
    }
    detector.unreadable();
    assert_eq!(detector.check(&black(), &black()), None);
}

/// 4-byte pixels of an image: `paint(x, y)` gives a pixel's [b, g, r, a].
fn image(width: usize, height: usize, stride: usize, paint: impl Fn(usize, usize) -> [u8; 4]) -> Vec<u8> {
    let mut data = vec![0; stride * height];
    for y in 0..height {
        for x in 0..width {
            data[y * stride + x * 4..y * stride + x * 4 + 4].copy_from_slice(&paint(x, y));
        }
    }
    data
}

#[test]
fn the_grid_reads_the_brightest_channel_inside_the_rect() {
    // 64 x 32 pixels with 8 bytes of padding per row. The left half is red, the right half is
    // empty. The alpha is 255 everywhere: only the color decides.
    let data = image(64, 32, 64 * 4 + 8, |x, _| if x < 32 { [0, 0, 100, 255] } else { [0, 0, 0, 255] });
    let mut grid = Grid::default();
    assert!(grid.fill(&data, 64 * 4 + 8, (64, 32), [0, 0, 64, 32]));
    assert_eq!(grid.lit(), SAMPLES / 2);
    // A rect on the empty half reads black
    assert!(grid.fill(&data, 64 * 4 + 8, (64, 32), [32, 0, 32, 32]));
    assert!(grid.is_black());
    // A rect on the red half reads lit everywhere
    assert!(grid.fill(&data, 64 * 4 + 8, (64, 32), [0, 0, 32, 32]));
    assert_eq!(grid.lit(), SAMPLES);
    // An empty rect and a rect outside the image stand for the whole image
    assert!(grid.fill(&data, 64 * 4 + 8, (64, 32), [0, 0, 0, 0]));
    assert_eq!(grid.lit(), SAMPLES / 2);
    assert!(grid.fill(&data, 64 * 4 + 8, (64, 32), [500, 500, 10, 10]));
    assert_eq!(grid.lit(), SAMPLES / 2);
}

#[test]
fn a_png_has_valid_chunks_and_the_pixels_of_the_rect() {
    // 8 x 4 pixels, the left half blue (BGRA 255, 0, 0): the PNG holds RGB (0, 0, 255) there
    let data = image(8, 4, 8 * 4, |x, _| if x < 4 { [255, 0, 0, 255] } else { [0, 255, 0, 255] });
    let png = Grid::png(&data, 8 * 4, (8, 4), [0, 0, 8, 4]).expect("an image");
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    // Walk the chunks and check each CRC
    let mut at = 8;
    let mut kinds = Vec::new();
    while at < png.len() {
        let length = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = png[at + 4..at + 8].try_into().unwrap();
        let body = &png[at + 8..at + 8 + length];
        let crc = u32::from_be_bytes(png[at + 8 + length..at + 12 + length].try_into().unwrap());
        assert_eq!(crc, crc32(&[&kind, body]), "chunk {}", String::from_utf8_lossy(&kind));
        if &kind == b"IHDR" {
            assert_eq!(u32::from_be_bytes(body[..4].try_into().unwrap()), 8);
            assert_eq!(u32::from_be_bytes(body[4..8].try_into().unwrap()), 4);
        }
        if &kind == b"IDAT" {
            // zlib header, then one stored block that holds the 4 rows of (1 + 8 * 3) bytes
            assert_eq!(&body[..2], &[0x78, 0x01]);
            assert_eq!(body[2], 1);
            assert_eq!(u16::from_le_bytes(body[3..5].try_into().unwrap()), 100);
            assert_eq!(&body[7..11], &[0, 0, 0, 255], "filter byte, then the first pixel as RGB");
        }
        kinds.push(kind);
        at += 12 + length;
    }
    assert_eq!(kinds, [*b"IHDR", *b"IDAT", *b"IEND"]);
    // A known CRC-32: "123456789" gives 0xCBF43926
    assert_eq!(crc32(&[b"123456789"]), 0xCBF4_3926);
    // A rect shrinks the picture: the right half only
    let half = Grid::png(&data, 8 * 4, (8, 4), [4, 0, 4, 4]).expect("an image");
    let width = u32::from_be_bytes(half[16..20].try_into().unwrap());
    assert_eq!(width, 4);
}

#[test]
fn a_grid_does_not_read_past_the_data() {
    let data = vec![0u8; 100];
    let mut grid = Grid::default();
    assert!(!grid.fill(&data, 64 * 4, (64, 32), [0, 0, 64, 32]));
    // A stride smaller than a row of pixels is no image
    assert!(!grid.fill(&vec![0u8; 64 * 32 * 4], 100, (64, 32), [0, 0, 64, 32]));
    // A small image still gives a full grid: samples may repeat a pixel
    let tiny = image(4, 4, 16, |_, _| [255, 255, 255, 255]);
    assert!(grid.fill(&tiny, 16, (4, 4), [0, 0, 4, 4]));
    assert_eq!(grid.lit(), SAMPLES);
}

#[test]
fn a_menu_that_lights_half_a_percent_of_a_dark_eye_has_content() {
    // The spectrum bars of a menu in a dark room: a band of thin bars at the bottom, 0.4 percent of the pixels
    let (width, height) = (1444, 1546);
    let bars = image(width, height, width * 4, |x, y| {
        if y >= height - 80 && (400..900).contains(&x) && x % 3 == 0 { [255, 255, 255, 255] } else { [0, 0, 0, 255] }
    });
    let mut grid = Grid::default();
    assert!(grid.fill(&bars, width * 4, (width, height), [0, 0, width as i32, height as i32]));
    assert!(grid.has_content(), "{} samples lit", grid.lit());
    // The same eye beside a black one reports after four checks, as a lit eye does
    let mut detector = Detector::default();
    let checks = (0..CHECKS_IN_A_ROW as usize).map(|_| (Grid(grid.0), black())).collect::<Vec<_>>();
    assert_eq!(reported_at(&mut detector, &checks), Some(4));
}

#[test]
fn a_watch_reads_real_buffers_once_a_second_and_reports_the_symptom_once() {
    let mut left = PixelBuffer::new_bgra(256, 128).expect("left");
    let right = PixelBuffer::new_bgra(256, 128).expect("right");
    left.with_bgra_mut(|data, stride| {
        for row in 0..128 {
            for x in 0..256 {
                data[row * stride + x * 4..row * stride + x * 4 + 4].copy_from_slice(&[40, 80, 120, 255]);
            }
        }
    });
    // The new buffer of the right eye holds zeros: an empty slice
    let rects = [[0, 0, 256, 128]; 2];
    let start = Instant::now();
    let mut watch = Watch::default();
    assert!(watch.due_at(start));
    let mut reports = 0;
    for check in 1..=8 {
        if watch.check_at([&left, &right], rects, start + INTERVAL * (check as u32 - 1)) == Some(Symptom::RightEye) {
            reports += 1;
            assert_eq!(check, CHECKS_IN_A_ROW as usize);
        }
    }
    assert_eq!(reports, 1);
    // After the report no frame is due
    assert!(!watch.due_at(start + INTERVAL * 100));
}

#[test]
fn a_watch_with_two_lit_eyes_stays_quiet_and_waits_between_checks() {
    let mut both = PixelBuffer::new_bgra(64, 64).expect("buffer");
    both.with_bgra_mut(|data, _| data.fill(255));
    let start = Instant::now();
    let mut watch = Watch::default();
    assert!(watch.due_at(start));
    assert_eq!(watch.check_at([&both, &both], [[0, 0, 64, 64]; 2], start), None);
    // Both eyes showed content: the run needs no more checks
    assert!(!watch.due_at(start + INTERVAL * 100));
}

#[test]
fn a_watch_waits_between_checks_while_the_eyes_are_dark() {
    let dark = PixelBuffer::new_bgra(64, 64).expect("buffer");
    let start = Instant::now();
    let mut watch = Watch::default();
    assert!(watch.due_at(start));
    assert_eq!(watch.check_at([&dark, &dark], [[0, 0, 64, 64]; 2], start), None);
    // The clock gates the next check
    assert!(!watch.due_at(start + INTERVAL - Duration::from_millis(1)));
    assert!(watch.due_at(start + INTERVAL));
}
