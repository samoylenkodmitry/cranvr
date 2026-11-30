use super::*;

fn capture() -> (Capture, ring::Consumer<i16>, Arc<Origin>) {
    let (producer, consumer) = ring::channel::<i16>(QUEUE_FRAMES);
    let origin = Arc::new(Origin(AtomicU64::new(0)));
    let received = Arc::new(Origin(AtomicU64::new(0)));
    let capture = Capture {
        queue: producer,
        origin: Arc::clone(&origin),
        received,
        sender: thread::current(),
        written: 0,
        since_wake: 0,
        phase: 0.0,
        last: 0.0,
        dropped: Arc::new(AtomicU64::new(0)),
    };
    (capture, consumer, origin)
}

fn drain(consumer: &mut ring::Consumer<i16>) -> Vec<i16> {
    std::iter::from_fn(|| consumer.pop()).collect()
}

#[test]
fn one_channel_at_48_khz_goes_through_as_it_is() {
    let (mut capture, mut queue, _) = capture();
    let input: Vec<f32> = (0..480).map(|i| i as f32 / 1000.0).collect();
    capture.record(&input, InputFormat { sample_rate: 48_000.0, channels: 1 }, None);
    let out = drain(&mut queue);
    assert_eq!(out.len(), 480);
    assert_eq!(out[100], (0.1f32 * 32767.0) as i16);
}

#[test]
fn stereo_at_44_1_khz_becomes_one_channel_at_48_khz() {
    let (mut capture, mut queue, _) = capture();
    // One second of a 1 kHz tone in the left channel and silence in the right, in blocks of 441 frames
    let mut out = Vec::new();
    for block in 0..100 {
        let input: Vec<f32> = (0..441)
            .flat_map(|i| {
                let t = (block * 441 + i) as f32 / 44_100.0;
                [(t * 1000.0 * std::f32::consts::TAU).sin() * 0.8, 0.0]
            })
            .collect();
        capture.record(&input, InputFormat { sample_rate: 44_100.0, channels: 2 }, None);
        out.extend(drain(&mut queue));
    }
    assert!((out.len() as i64 - 48_000).abs() <= 1, "{} frames", out.len());
    // The mix of the two channels: half the tone, still at 1 kHz (48 frames a period)
    let peak = out.iter().map(|s| s.unsigned_abs()).max().unwrap();
    assert!((f32::from(peak) / 32767.0 - 0.4).abs() < 0.01, "peak {peak}");
    let crossings = out.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
    assert!((999..=1001).contains(&crossings), "{crossings} periods in a second");
}

#[test]
fn preset_selection_defaults_to_voice_communication_and_parses_all_presets() {
    assert_eq!(preset_from_arg(None), InputPreset::VoiceCommunication);
    assert_eq!(preset_from_arg(Some("communication")), InputPreset::VoiceCommunication);
    assert_eq!(preset_from_arg(Some("voice_performance")), InputPreset::VoicePerformance);
    assert_eq!(preset_from_arg(Some("recognition")), InputPreset::VoiceRecognition);
    assert_eq!(preset_from_arg(Some("generic")), InputPreset::Generic);
}

#[test]
fn synthetic_test_tone_and_bursts_have_expected_frequency_and_duty_cycle() {
    assert_eq!(TestSignal::from_arg(Some("tone")), Some(TestSignal::Tone));
    assert_eq!(TestSignal::from_arg(Some("bursts")), Some(TestSignal::Bursts));
    assert_eq!(TestSignal::from_arg(None), None);

    let tone: Vec<i16> = (0..48_000).map(|f| TestSignal::Tone.sample(f)).collect();
    let crossings = tone.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
    assert!((999..=1001).contains(&crossings), "{crossings} Hz");
    let peak = tone.iter().map(|s| s.unsigned_abs()).max().unwrap();
    assert!((f32::from(peak) / 32767.0 - 0.5).abs() < 0.02, "peak {peak}");

    // Bursts: 20 ms active then 480 ms silent in each 500 ms period
    let burst_active = (0..TestSignal::BURST_LEN_FRAMES).map(|f| TestSignal::Bursts.sample(f).unsigned_abs()).max().unwrap();
    let burst_silent = (TestSignal::BURST_LEN_FRAMES..TestSignal::BURST_PERIOD_FRAMES).map(|f| TestSignal::Bursts.sample(f).unsigned_abs()).max().unwrap();
    assert!(burst_active > 15_000 && burst_silent == 0);
}

#[test]
fn speaker_click_renderer_publishes_clicks_and_round_trip_subtracts_output_latency() {
    let last_write_ns = Arc::new(AtomicU64::new(0));
    let published_seq = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let mut renderer = ClickRenderer::new(Arc::clone(&last_write_ns), Arc::clone(&published_seq), Arc::clone(&stop));
    renderer.set_device_format(48_000.0, 2);

    let mut buf = vec![0.0f32; 480 * 2];
    // 600 ms settle (60 callbacks of 10 ms): silent, no click published
    for _ in 0..60 {
        assert_eq!(renderer.render(&mut buf), RenderStatus::Continue);
        assert!(buf.iter().all(|&s| s == 0.0));
    }
    assert_eq!(published_seq.load(Ordering::Acquire), 0);

    // Next 10 ms callback emits click #1: 5 ms quiet 2 kHz burst (~0.15 peak), followed by silence
    assert_eq!(renderer.render(&mut buf), RenderStatus::Continue);
    assert_eq!(published_seq.load(Ordering::Acquire), 1);
    let write_ns = last_write_ns.load(Ordering::Acquire);
    assert!(write_ns > 0);
    let peak = buf[..240 * 2].iter().map(|s| s.abs()).fold(0.0f32, f32::max);
    assert!((0.10..=0.20).contains(&peak), "expected quiet speaker click (~0.15), got {peak}");
    assert!(buf[240 * 2..].iter().all(|&s| s == 0.0), "click should end after 5 ms");

    // Round-trip detector calibrates on ambient floor, then subtracts AAudio output latency
    let mut rt = AcousticRoundTrip::new();
    for i in 0..AcousticRoundTrip::CALIBRATE_FRAMES {
        assert!(rt.observe(100, i * 20_833).is_none());
    }
    assert!(rt.note_click(1, 1_000_000_000, Some(Duration::from_millis(40))));
    // Quiet sample does not trigger
    assert!(rt.observe(200, 1_050_000_000).is_none());
    // Loud click arriving 68 ms after write with 40 ms output latency -> 28 ms net capture latency
    let measured = rt.observe(12_000, 1_068_000_000).expect("click detected");
    assert_eq!(measured.seq, 1);
    assert!((measured.round_trip_ms - 68.0).abs() < 0.01);
    assert!((measured.output_latency_ms.unwrap() - 40.0).abs() < 0.01);
    assert!((measured.net_capture_ms.unwrap() - 28.0).abs() < 0.01);

    stop.store(true, Ordering::Relaxed);
    assert_eq!(renderer.render(&mut buf), RenderStatus::Idle);
}

#[test]
fn matched_filter_detects_quiet_2khz_click_at_low_speaker_volume() {
    let mut rt = AcousticRoundTrip::new();
    // 400 ms ambient baseline with quiet low-frequency rumble (peak ~0.0005, no 2 kHz tone)
    for i in 0..AcousticRoundTrip::CALIBRATE_FRAMES {
        let rumble = ((i as f32 * 120.0 / 48_000.0) * std::f32::consts::TAU).sin() * 0.0005;
        assert!(rt.observe((rumble * 32767.0) as i16, i * 20_833).is_none());
    }
    let write_ns = 1_000_000_000u64;
    assert!(rt.note_click(1, write_ns, Some(Duration::from_millis(41))));

    // Feed 56 ms of ambient rumble, then a quiet 5 ms 2 kHz click (0.0006 amplitude = -64 dBFS),
    // then 20 ms of ambient rumble -> expected onset at +56 ms, net capture 15 ms.
    let mut detected = None;
    for i in 0..4800u64 {
        let t_ns = write_ns + (i * 1_000_000_000) / 48_000;
        let click_frame = i.checked_sub(2688); // 56.0 ms at 48 kHz
        let tone = match click_frame {
            Some(k) if k < 240 => ((k as f32 * 2000.0 / 48_000.0) * std::f32::consts::TAU).sin() * 0.0006,
            _ => 0.0,
        };
        let sample = (tone * 32767.0) as i16;
        if let Some(m) = rt.observe(sample, t_ns) {
            detected = Some(m);
            break;
        }
    }
    let m = detected.expect("quiet 2 kHz click detected");
    assert_eq!(m.seq, 1);
    assert!((m.round_trip_ms - 56.0).abs() <= 1.0, "got round_trip {:.2} ms", m.round_trip_ms);
    assert!((m.net_capture_ms.unwrap() - 15.0).abs() <= 1.0, "got net {:.2} ms", m.net_capture_ms.unwrap());
}
