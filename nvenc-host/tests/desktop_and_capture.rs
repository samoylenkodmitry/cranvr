use cranvr_common::menu::{Button, Buttons, Item, Page, Request, Style};
use cranvr_host_core::{DisplayRect, PixelFormat, Rect, WindowInfo};
use cranvr_nvenc_host::{
    run_desktop_only_loop, DesktopBackend, DesktopEncoder, DesktopEncoderConfig, DesktopFrame,
    HostConfig, MicrophoneSink, NvencClient, NvencCodec, NvencDesktopEncoder, NvencSlot,
    StreamServer, OP_ENCODE_SHM_SLOT, OP_REGISTER_SHM_SLOT,
};
use cranvr_proto::{
    identity::Identity,
    link::{ClientLink, Incoming},
    media::FrameReceiver,
    message::{
        CaptureKind, CaptureOrigin, ClientCaptureCommand, ClientCaptureEvent, ClientCaps,
        ClientDatagram, ClientMsg, Cursor, CutoutRequest, DesktopWish, DisplayInfo, DisplayList,
        HostDatagram, HostMsg, KeyCode, KeyModifiers, Microphone, Mouse, Views, WindowRequest,
        DESKTOP_STREAM, MICROPHONE_FRAMES, WINDOW_STREAM,
    },
    wire::{Codec, Fov, Pose},
};
use std::{
    fs,
    io::{Cursor as IoCursor, Read, Seek, SeekFrom, Write},
    net::SocketAddr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const NVENC_MAGIC: u32 = 0x434E_5645;
const NVENC_VERSION: u16 = 1;

fn unique_temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "cranvr-nvenc-desktop-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn sample_hevc_idr() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]);
    b.extend_from_slice(&[
        0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x78,
    ]);
    b.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72]);
    b.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x11, 0x22, 0x33, 0x44]);
    b
}

fn sample_hevc_pframe() -> Vec<u8> {
    vec![0, 0, 0, 1, 0x02, 0x01, 0x55, 0x66, 0x77, 0x88]
}

fn quest_caps() -> ClientCaps {
    let fov = Fov {
        left: -0.9,
        right: 0.7,
        up: 0.75,
        down: -0.9,
    };
    ClientCaps {
        name: "Test Quest 3".into(),
        eye_size: [1024, 1024],
        views: Views {
            fov: [
                fov,
                Fov {
                    left: -fov.right,
                    right: -fov.left,
                    ..fov
                },
            ],
            eye_pose: [
                Pose {
                    position: [-0.032, 0.0, 0.0],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                },
                Pose {
                    position: [0.032, 0.0, 0.0],
                    orientation: [0.0, 0.0, 0.0, 1.0],
                },
            ],
        },
        refresh_rates: vec![90.0, 120.0],
        codecs: vec![Codec::Hevc],
        decoders: 2,
        foveation: false,
        tcp_only: true,
        cable: true,
        microphone: true,
        screen_capture: true,
        media_sync: true,
        flip_eye_y: false,
        link_kbps: Some(480_000),
    }
}

struct MockEncoder {
    encode_count: Arc<AtomicU64>,
}

impl DesktopEncoder for MockEncoder {
    fn configure(&mut self, _cfg: DesktopEncoderConfig) -> Result<(), String> {
        Ok(())
    }

    fn encode_frame(
        &mut self,
        _frame: &DesktopFrame,
        _crop: Option<[u32; 4]>,
        force_idr: bool,
        bitstream_out: &mut Vec<u8>,
    ) -> Result<(), String> {
        self.encode_count.fetch_add(1, Ordering::Relaxed);
        bitstream_out.clear();
        if force_idr {
            bitstream_out.extend_from_slice(&sample_hevc_idr());
        } else {
            bitstream_out.extend_from_slice(&sample_hevc_pframe());
        }
        Ok(())
    }
}

struct MockDesktopBackend {
    shots_dir: PathBuf,
    movies_dir: PathBuf,
    content_seq: AtomicU64,
    window_seq: AtomicU64,
    capture_display_calls: AtomicU64,
    capture_window_calls: AtomicU64,
    cursor_calls: AtomicU64,
    encode_calls: Arc<AtomicU64>,
    cursor: Mutex<Cursor>,
    windows: Mutex<Vec<WindowInfo>>,
    mouse_events: Mutex<Vec<(u8, Mouse)>>,
    key_texts: Mutex<Vec<String>>,
    key_codes: Mutex<Vec<(KeyCode, KeyModifiers)>>,
    focused_windows: Mutex<Vec<u32>>,
    releases: AtomicU64,
    notifications: Mutex<Vec<String>>,
    actions: Mutex<Vec<String>>,
}

impl MockDesktopBackend {
    fn new(root: &Path) -> Self {
        let windows = vec![
            WindowInfo {
                id: 42,
                pid: 42,
                layer: 0,
                alpha: 1.0,
                bounds: Rect {
                    x: 100.0,
                    y: 80.0,
                    w: 640.0,
                    h: 420.0,
                },
                title: "AI Chat".into(),
            },
            WindowInfo {
                id: 99,
                pid: 99,
                layer: 0,
                alpha: 1.0,
                bounds: Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 1920.0,
                    h: 1080.0,
                },
                title: "Full Desktop".into(),
            },
        ];
        Self {
            shots_dir: root.join("shots"),
            movies_dir: root.join("movies"),
            content_seq: AtomicU64::new(1),
            window_seq: AtomicU64::new(1),
            capture_display_calls: AtomicU64::new(0),
            capture_window_calls: AtomicU64::new(0),
            cursor_calls: AtomicU64::new(0),
            encode_calls: Arc::new(AtomicU64::new(0)),
            cursor: Mutex::new(Cursor {
                seq: 0,
                u: 0.25,
                v: 0.25,
                on: true,
            }),
            windows: Mutex::new(windows),
            mouse_events: Mutex::new(Vec::new()),
            key_texts: Mutex::new(Vec::new()),
            key_codes: Mutex::new(Vec::new()),
            focused_windows: Mutex::new(Vec::new()),
            releases: AtomicU64::new(0),
            notifications: Mutex::new(Vec::new()),
            actions: Mutex::new(Vec::new()),
        }
    }

    fn make_frame(seq: u64, width: u32, height: u32, rgb: [u8; 3]) -> DesktopFrame {
        let stride = (width * 4) as usize;
        let mut pixels = vec![0u8; stride * height as usize];
        for px in pixels.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        DesktopFrame {
            content_seq: seq,
            width,
            height,
            stride,
            format: PixelFormat::Rgbx8,
            cursor_in_video: true,
            pixels,
        }
    }
}

impl DesktopBackend for MockDesktopBackend {
    fn displays(&self) -> DisplayList {
        DisplayList {
            displays: vec![DisplayInfo {
                stream: DESKTOP_STREAM,
                name: "CranOS Desktop".into(),
                points: [1920, 1080],
                removable: false,
            }],
            can_add: false,
            notice: None,
        }
    }

    fn display_rects(&self) -> Vec<DisplayRect> {
        vec![DisplayRect {
            stream: DESKTOP_STREAM,
            display_id: 1,
            bounds: Rect {
                x: 0.0,
                y: 0.0,
                w: 1920.0,
                h: 1080.0,
            },
            pixels: [320, 180],
        }]
    }

    fn capture_display(&self, stream: u8, after_content_seq: u64) -> Option<DesktopFrame> {
        if stream != DESKTOP_STREAM {
            return None;
        }
        self.capture_display_calls.fetch_add(1, Ordering::Relaxed);
        let seq = self.content_seq.load(Ordering::Acquire);
        if seq <= after_content_seq {
            return None;
        }
        Some(Self::make_frame(seq, 320, 180, [210, 80, 40]))
    }

    fn capture_window(&self, window_id: u32, after_content_seq: u64) -> Option<DesktopFrame> {
        if window_id != 42 {
            return None;
        }
        self.capture_window_calls.fetch_add(1, Ordering::Relaxed);
        let seq = self.window_seq.load(Ordering::Acquire);
        if seq <= after_content_seq {
            return None;
        }
        Some(Self::make_frame(seq, 80, 64, [30, 180, 90]))
    }

    fn windows(&self) -> Vec<WindowInfo> {
        self.windows.lock().unwrap().clone()
    }

    fn focus_window(&self, window_id: u32) -> bool {
        self.focused_windows.lock().unwrap().push(window_id);
        true
    }

    fn cursor(&self, stream: u8) -> Option<Cursor> {
        if stream != DESKTOP_STREAM {
            return None;
        }
        self.cursor_calls.fetch_add(1, Ordering::Relaxed);
        Some(*self.cursor.lock().unwrap())
    }

    fn inject_mouse(&self, stream: u8, mouse: Mouse) {
        self.mouse_events.lock().unwrap().push((stream, mouse));
    }

    fn release_inputs(&self) {
        self.releases.fetch_add(1, Ordering::Relaxed);
    }

    fn inject_key_text(&self, text: &str) {
        self.key_texts.lock().unwrap().push(text.to_string());
    }

    fn inject_key(&self, code: KeyCode, modifiers: KeyModifiers) {
        self.key_codes.lock().unwrap().push((code, modifiers));
    }

    fn catalog_pages(&self) -> Vec<Page> {
        vec![Page {
            id: "cranos".into(),
            title: "CranOS".into(),
            short: "CranOS".into(),
            listed: true,
            items: vec![Item::Buttons(Buttons {
                title: "Apps".into(),
                detail: String::new(),
                hint: String::new(),
                buttons: vec![
                    Button::run("Open AI Chat", "cranos.open")
                        .of("ai_chat")
                        .styled(Style::Primary),
                ],
            })],
        }]
    }

    fn run_action(&self, id: &str, subject: Option<&str>) -> Result<Option<String>, String> {
        self.actions
            .lock()
            .unwrap()
            .push(format!("{id}:{}", subject.unwrap_or("")));
        Ok(Some(format!("Launched {}", subject.unwrap_or(id))))
    }

    fn notify(&self, message: &str) {
        self.notifications.lock().unwrap().push(message.to_string());
    }

    fn media_dirs(&self) -> (PathBuf, PathBuf) {
        (self.shots_dir.clone(), self.movies_dir.clone())
    }

    fn create_encoder(&self) -> Option<Box<dyn DesktopEncoder>> {
        Some(Box::new(MockEncoder {
            encode_count: Arc::clone(&self.encode_calls),
        }))
    }
}

struct MockMicSink {
    wanted: AtomicBool,
    received: Mutex<Vec<Vec<u8>>>,
}

impl MicrophoneSink for MockMicSink {
    fn is_wanted(&self) -> bool {
        self.wanted.load(Ordering::Acquire)
    }

    fn push_pcm(&self, _captured_ns: u64, _sequence: u32, pcm: &[u8]) {
        self.received.lock().unwrap().push(pcm.to_vec());
    }
}

enum ClientEvent {
    Control(HostMsg),
    Datagram(HostDatagram),
    Frame { stream: u8, key: bool, bytes: usize },
}

fn spawn_client_reader(link: Arc<ClientLink>) -> mpsc::Receiver<ClientEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut frame_rx = FrameReceiver::new();
        let _ = link.duplex.read_tcp(|incoming| match incoming {
            Incoming::Control(msg) => {
                let _ = tx.send(ClientEvent::Control(msg));
            }
            Incoming::Datagram(dg) => {
                let _ = tx.send(ClientEvent::Datagram(dg));
            }
            Incoming::Media(pkt) => {
                if let Ok(Some(unit)) = frame_rx.push(pkt, 0) {
                    let _ = tx.send(ClientEvent::Frame {
                        stream: unit.meta.stream,
                        key: unit.meta.key,
                        bytes: unit.payload().len(),
                    });
                }
            }
        });
    });
    rx
}

fn wait_for<T>(
    rx: &mpsc::Receiver<ClientEvent>,
    timeout: Duration,
    mut pred: impl FnMut(ClientEvent) -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for expected host event");
        let ev = rx.recv_timeout(rem).expect("channel closed while waiting");
        if let Some(found) = pred(ev) {
            return found;
        }
    }
}

#[test]
fn virtual_desktop_lifted_windows_cutouts_input_recording_and_client_capture_e2e() {
    let root = unique_temp_dir("full-e2e");
    let backend = Arc::new(MockDesktopBackend::new(&root));
    let mic_sink = Arc::new(MockMicSink {
        wanted: AtomicBool::new(true),
        received: Mutex::new(Vec::new()),
    });

    let cfg = HostConfig {
        bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        host_name: "CranOS Desktop".into(),
        discovery_port: None,
        fps: 90.0,
        eye_width: 1024,
        bitrate_bps: 40_000_000,
        codec: NvencCodec::Hevc,
        tcp_media: true,
        audio: true,
    };
    let host_id = Identity::generate().expect("host id");
    let host_pub = host_id.public_key();
    let mut server = StreamServer::bind(cfg, host_id).expect("bind server");
    server.set_desktop_backend(Arc::clone(&backend) as Arc<dyn DesktopBackend>);
    server.set_microphone_sink(Arc::clone(&mic_sink) as Arc<dyn MicrophoneSink>);
    let audio_slot = server.audio_slot();
    let addr = server.local_addr().expect("local addr");

    let srv_handle = thread::spawn(move || {
        server.accept_one(None).expect("accept headset");
        run_desktop_only_loop(&mut server);
    });

    let client_id = Identity::generate().expect("client id");
    let link = Arc::new(
        ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .expect("connect client"),
    );
    let rx = spawn_client_reader(Arc::clone(&link));

    // 1. Initial connect advertises CranOS Desktop, menu, recording, screenshot and mic state.
    let mut got_displays = false;
    let mut got_menu = false;
    let mut got_mic = false;
    let init_deadline = Instant::now() + Duration::from_secs(3);
    while !(got_displays && got_menu && got_mic) {
        let rem = init_deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "missing initial handshake messages");
        match rx.recv_timeout(rem).expect("initial recv") {
            ClientEvent::Control(HostMsg::Displays(list)) => {
                assert_eq!(list.displays.len(), 1);
                assert_eq!(list.displays[0].name, "CranOS Desktop");
                assert_eq!(list.displays[0].stream, DESKTOP_STREAM);
                got_displays = true;
            }
            ClientEvent::Control(HostMsg::Menu(json)) => {
                assert!(json.contains("\"id\":\"cranos\""));
                assert!(json.contains("\"id\":\"record\""));
                let v: serde_json::Value = serde_json::from_str(&json).expect("valid menu JSON");
                assert!(
                    cranvr_common::controls::Controls::from_json(&v["controls"].to_string())
                        .is_some(),
                    "HostMsg::Menu must include valid controls for headset Menu::parse: {json}"
                );
                got_menu = true;
            }
            ClientEvent::Control(HostMsg::Microphone(true)) => {
                got_mic = true;
            }
            _ => {}
        }
    }

    // 2. Hidden display MUST cost zero captures, zero encodes, zero cursor polls.
    thread::sleep(Duration::from_millis(80));
    assert_eq!(backend.capture_display_calls.load(Ordering::Relaxed), 0);
    assert_eq!(backend.encode_calls.load(Ordering::Relaxed), 0);
    assert_eq!(backend.cursor_calls.load(Ordering::Relaxed), 0);

    // 3. Wish desktop display -> DisplayStream + DecoderConfig + HEVC keyframe arrive.
    link.duplex
        .send_control(&ClientMsg::DisplayWish {
            stream: DESKTOP_STREAM,
            wish: DesktopWish {
                enabled: true,
                max_width: 1920,
                max_fps: 60,
            },
        })
        .expect("send display wish");
    let (stream_id, key) = wait_for(&rx, Duration::from_secs(3), |ev| match ev {
        ClientEvent::Frame { stream, key, bytes } if stream == DESKTOP_STREAM && bytes > 0 => {
            Some((stream, key))
        }
        _ => None,
    });
    assert_eq!(stream_id, DESKTOP_STREAM);
    assert!(key);

    // 4. Cursor-only movement emits DisplayCursor WITHOUT re-encoding unchanged pixels.
    let encodes_before_cursor = backend.encode_calls.load(Ordering::Relaxed);
    *backend.cursor.lock().unwrap() = Cursor {
        seq: 0,
        u: 0.75,
        v: 0.50,
        on: true,
    };
    let cur = wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Datagram(HostDatagram::DisplayCursor { stream, cursor })
            if stream == DESKTOP_STREAM && (cursor.u - 0.75).abs() < 1e-3 =>
        {
            Some(cursor)
        }
        _ => None,
    });
    assert!(cur.on);
    assert_eq!(
        backend.encode_calls.load(Ordering::Relaxed),
        encodes_before_cursor,
        "cursor-only move must not re-encode static desktop pixels"
    );

    // 5. Mouse, Unicode KeyText, physical Key + modifiers, and button release on exit.
    link.duplex
        .send_datagram(&ClientDatagram::DisplayMouse {
            stream: DESKTOP_STREAM,
            mouse: Mouse {
                seq: 1,
                sent: 1000,
                hit: Some([0.4, 0.3]),
                buttons: 1,
                scroll: [0.0, 0.5],
            },
        })
        .expect("mouse press");
    link.duplex
        .send_datagram(&ClientDatagram::DisplayMouse {
            stream: DESKTOP_STREAM,
            mouse: Mouse {
                seq: 2,
                sent: 2000,
                hit: None,
                buttons: 0,
                scroll: [0.0, 0.0],
            },
        })
        .expect("mouse exit");
    link.duplex
        .send_control(&ClientMsg::KeyText("CranOS привет!".into()))
        .expect("key text");
    link.duplex
        .send_control(&ClientMsg::Key {
            code: KeyCode::L,
            modifiers: KeyModifiers {
                control: true,
                ..Default::default()
            },
        })
        .expect("key combo");
    // Microphone PCM datagram reaches sink.
    link.duplex
        .send_datagram(&ClientDatagram::Microphone(Microphone {
            sequence: 1,
            captured: 555,
            pcm: vec![0x2A; MICROPHONE_FRAMES * 2],
        }))
        .expect("mic pcm");

    // 6. Lifted CranOS window: Probe small window -> Lift -> Focus -> isolated capture_window -> Drop.
    link.duplex
        .send_control(&ClientMsg::Window(WindowRequest::Probe {
            stream: DESKTOP_STREAM,
            at: [0.2, 0.2],
        }))
        .expect("probe window");
    let target = wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::WindowTarget(Some(t))) => Some(t),
        _ => None,
    });
    assert_eq!(target.window_id, 42);
    assert_eq!(target.title, "AI Chat");

    link.duplex
        .send_control(&ClientMsg::Window(WindowRequest::Lift {
            stream: DESKTOP_STREAM,
            at: [0.2, 0.2],
        }))
        .expect("lift window");
    let lifted = wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::Windows(list)) if !list.is_empty() => Some(list),
        _ => None,
    });
    assert_eq!(lifted[0].window_id, 42);
    assert_eq!(lifted[0].crop_stream, WINDOW_STREAM);

    link.duplex
        .send_control(&ClientMsg::Window(WindowRequest::Focus { window_id: 42 }))
        .expect("focus window");
    link.duplex
        .send_control(&ClientMsg::DisplayWish {
            stream: WINDOW_STREAM,
            wish: DesktopWish {
                enabled: true,
                max_width: 640,
                max_fps: 30,
            },
        })
        .expect("wish lifted window stream");
    let win_frame = wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Frame { stream, key, bytes } if stream == WINDOW_STREAM && bytes > 0 => {
            Some(key)
        }
        _ => None,
    });
    assert!(win_frame);
    assert!(
        backend.capture_window_calls.load(Ordering::Relaxed) >= 1,
        "lifted window stream should use isolated capture_window"
    );

    link.duplex
        .send_control(&ClientMsg::Window(WindowRequest::Drop { window_id: 42 }))
        .expect("drop window");
    let empty_windows = wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::Windows(list)) if list.is_empty() => Some(list),
        _ => None,
    });
    assert!(empty_windows.is_empty());

    // 7. Freehand polygon screen cutout returns valid transparent RGBA8 PNG and saves to disk.
    link.duplex
        .send_control(&ClientMsg::ScreenCutout(CutoutRequest {
            id: 77,
            stream: DESKTOP_STREAM,
            polygon_uv: vec![[0.2, 0.2], [0.8, 0.2], [0.5, 0.8]],
        }))
        .expect("cutout");
    let cutout = wait_for(&rx, Duration::from_secs(3), |ev| match ev {
        ClientEvent::Control(HostMsg::ScreenCutout(img)) if img.id == 77 => Some(img),
        _ => None,
    });
    assert!(cutout.error.is_none());
    assert!(!cutout.png.is_empty());
    let saved_cutout = cutout.saved_path.expect("saved cutout path");
    assert!(PathBuf::from(&saved_cutout).is_file());
    let decoder = png::Decoder::new(IoCursor::new(&cutout.png));
    let reader = decoder.read_info().expect("valid cutout png");
    assert_eq!(reader.info().color_type, png::ColorType::Rgba);

    // 7b. Default Auto capture source captures directly on the host without prompting MediaProjection.
    let auto_shot_req = Request::run("screenshot.take").to_json().to_string();
    link.duplex
        .send_control(&ClientMsg::Console(auto_shot_req))
        .expect("auto screenshot.take");
    let auto_shot_note = wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::ClientCapture(ClientCaptureCommand::TakeScreenshot {
            ..
        })) => panic!("Auto capture source must not send ClientCaptureCommand::TakeScreenshot"),
        ClientEvent::Control(HostMsg::Screenshot(s)) if s.note.is_some() => s.note,
        _ => None,
    });
    assert!(auto_shot_note.starts_with("Saved: cranvr-"), "got {auto_shot_note}");

    // 7c. Explicit HeadsetScreenShare remains opt-in and requests a screenshot from the headset.
    let set_share = Request::set("capture_source", "headset_screen_share")
        .to_json()
        .to_string();
    link.duplex
        .send_control(&ClientMsg::Console(set_share))
        .expect("select headset_screen_share");
    link.duplex
        .send_control(&ClientMsg::Console(
            Request::run("screenshot.take").to_json().to_string(),
        ))
        .expect("screen-share screenshot.take");
    wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::ClientCapture(ClientCaptureCommand::TakeScreenshot {
            ..
        })) => Some(()),
        _ => None,
    });
    link.duplex
        .send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::State {
            recording: false,
            capturing: false,
            finalizing: false,
        }))
        .unwrap();

    // 8. Host Direct PNG screenshot + zero-reencode MP4 recording with audio via console requests.
    let set_host_direct = Request::set("capture_source", "host_direct")
        .to_json()
        .to_string();
    link.duplex
        .send_control(&ClientMsg::Console(set_host_direct))
        .expect("select host_direct");
    let shot_req = Request::run("screenshot.take").to_json().to_string();
    link.duplex
        .send_control(&ClientMsg::Console(shot_req))
        .expect("screenshot.take");
    let shot_note = wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::Screenshot(s)) if s.note.is_some() => s.note,
        _ => None,
    });
    assert!(shot_note.starts_with("Saved: cranvr-"), "got {shot_note}");

    let rec_toggle = Request::run("recording.toggle").to_json().to_string();
    link.duplex
        .send_control(&ClientMsg::Console(rec_toggle.clone()))
        .expect("start recording");
    wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::Recording(r)) if r.running => Some(()),
        _ => None,
    });
    // Advance desktop content twice and push stereo PCM audio while recording taps stream 1.
    backend.content_seq.fetch_add(1, Ordering::Release);
    audio_slot.send_pcm(&vec![0x11u8; 480 * 4]);
    thread::sleep(Duration::from_millis(60));
    backend.content_seq.fetch_add(1, Ordering::Release);
    thread::sleep(Duration::from_millis(60));
    link.duplex
        .send_control(&ClientMsg::Console(rec_toggle))
        .expect("stop recording");
    let rec_note = wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::Recording(r)) if !r.running && r.note.is_some() => r.note,
        _ => None,
    });
    assert!(rec_note.starts_with("Saved: cranvr-"), "got {rec_note}");
    assert!(rec_note.ends_with(".mp4"), "got {rec_note}");
    let mp4_path = backend.movies_dir.join(rec_note.trim_start_matches("Saved: "));
    let mp4_bytes = fs::read(&mp4_path).expect("read recorded mp4");
    assert_eq!(&mp4_bytes[4..8], b"ftyp");
    assert!(mp4_bytes.windows(4).any(|w| w == b"hvcC"));
    assert!(mp4_bytes.windows(4).any(|w| w == b"ipcm"));

    // 8b. Display crop recording (`recording.crop` -> `cranvr-crop-*.mp4`).
    let crop_req = Request::run("recording.crop")
        .of("1,0.1,0.1,0.6,0.6")
        .to_json()
        .to_string();
    link.duplex
        .send_control(&ClientMsg::Console(crop_req))
        .expect("start crop recording");
    wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::Recording(r)) if r.running => Some(()),
        _ => None,
    });
    backend.content_seq.fetch_add(1, Ordering::Release);
    thread::sleep(Duration::from_millis(80));
    let crop_stop = Request::run("recording.toggle").to_json().to_string();
    link.duplex
        .send_control(&ClientMsg::Console(crop_stop))
        .expect("stop crop recording");
    let crop_note = wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::Recording(r)) if !r.running && r.note.is_some() => r.note,
        _ => None,
    });
    assert!(
        crop_note.starts_with("Saved: cranvr-crop-"),
        "got {crop_note}"
    );
    let crop_mp4 = backend
        .movies_dir
        .join(crop_note.trim_start_matches("Saved: "));
    assert!(crop_mp4.is_file());

    // 9. Headset Screen Share + Sync Quest Captures over ClientCapture protocol 24.
    let set_sync = Request::set("sync_headset_captures", "on").to_json().to_string();
    link.duplex
        .send_control(&ClientMsg::Console(set_sync))
        .expect("enable sync");
    wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::ClientCapture(ClientCaptureCommand::SetAutoSync(true))) => {
            Some(())
        }
        _ => None,
    });
    let set_share = Request::set("capture_source", "headset_screen_share")
        .to_json()
        .to_string();
    link.duplex
        .send_control(&ClientMsg::Console(set_share))
        .expect("select screen share");
    let shot_req2 = Request::run("screenshot.take").to_json().to_string();
    link.duplex
        .send_control(&ClientMsg::Console(shot_req2))
        .expect("take screen share shot");
    wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::ClientCapture(ClientCaptureCommand::TakeScreenshot {
            ..
        })) => Some(()),
        _ => None,
    });
    let fake_png = b"\x89PNG\r\n\x1a\nscreen-share-shot";
    link.duplex
        .send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::FileStart {
            transfer_id: 1,
            kind: CaptureKind::Screenshot,
            origin: CaptureOrigin::ScreenShare,
            name: "quest.png".into(),
            total_bytes: fake_png.len() as u64,
            started_at_client_ns: 0,
        }))
        .unwrap();
    link.duplex
        .send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::FileChunk {
            transfer_id: 1,
            data: fake_png.to_vec(),
        }))
        .unwrap();
    link.duplex
        .send_control(&ClientMsg::ClientCapture(ClientCaptureEvent::FileEnd {
            transfer_id: 1,
        }))
        .unwrap();
    let share_note = wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::Screenshot(s))
            if s.note.as_deref().is_some_and(|n| n.starts_with("Saved: cranvr-headset-")) =>
        {
            s.note
        }
        _ => None,
    });
    assert!(share_note.starts_with("Saved: cranvr-headset-"));

    // 10. Custom CranOS catalog action from Quest hand menu.
    let open_app = Request::run("cranos.open").of("ai_chat").to_json().to_string();
    link.duplex
        .send_control(&ClientMsg::Console(open_app))
        .expect("run catalog action");
    wait_for(&rx, Duration::from_secs(2), |ev| match ev {
        ClientEvent::Control(HostMsg::Menu(j)) if j.contains("Launched ai_chat") => Some(()),
        _ => None,
    });

    // Clean disconnect releases inputs and exits desktop-only loop.
    link.duplex.send_control(&ClientMsg::Bye).expect("bye");
    link.duplex.close();
    srv_handle.join().expect("server exits cleanly");

    assert!(!backend.mouse_events.lock().unwrap().is_empty());
    assert_eq!(backend.key_texts.lock().unwrap().as_slice(), ["CranOS привет!"]);
    assert_eq!(
        backend.key_codes.lock().unwrap().as_slice(),
        [(
            KeyCode::L,
            KeyModifiers {
                control: true,
                ..Default::default()
            }
        )]
    );
    assert_eq!(backend.focused_windows.lock().unwrap().as_slice(), [42]);
    assert!(backend.releases.load(Ordering::Relaxed) >= 2);
    assert_eq!(mic_sink.received.lock().unwrap().len(), 1);
    assert_eq!(backend.actions.lock().unwrap().as_slice(), ["cranos.open:ai_chat"]);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn nvenc_client_registers_and_encodes_reusable_shm_slot() {
    let (client_sock, mut worker_sock) = UnixStream::pair().expect("socket pair");
    let worker = thread::spawn(move || {
        let mut seen = Vec::new();
        let mut hdr = [0u8; 24];
        while worker_sock.read_exact(&mut hdr).is_ok() {
            let opcode = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
            let payload_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
            let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                worker_sock.read_exact(&mut payload).unwrap();
            }
            seen.push(opcode);
            let mut reply = Vec::new();
            if opcode == OP_ENCODE_SHM_SLOT {
                let bs = sample_hevc_idr();
                reply.extend_from_slice(&0u64.to_le_bytes());
                reply.extend_from_slice(&(bs.len() as u32).to_le_bytes());
                reply.extend_from_slice(&950u32.to_le_bytes());
                reply.extend_from_slice(&3u32.to_le_bytes());
                reply.extend_from_slice(&0u32.to_le_bytes());
                reply.extend_from_slice(&bs);
            }
            let mut rhdr = [0u8; 24];
            rhdr[0..4].copy_from_slice(&NVENC_MAGIC.to_le_bytes());
            rhdr[4..6].copy_from_slice(&NVENC_VERSION.to_le_bytes());
            rhdr[6..8].copy_from_slice(&opcode.to_le_bytes());
            rhdr[12..16].copy_from_slice(&(reply.len() as u32).to_le_bytes());
            rhdr[16..24].copy_from_slice(&seq.to_le_bytes());
            worker_sock.write_all(&rhdr).unwrap();
            if !reply.is_empty() {
                worker_sock.write_all(&reply).unwrap();
            }
        }
        seen
    });

    let dir = unique_temp_dir("shm-slot");
    let shm_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.join("frame.shm"))
        .expect("open shm");
    shm_file.set_len(128 * 72 * 4).expect("size shm");

    let mut client =
        NvencClient::from_stream(client_sock, Duration::from_secs(2)).expect("client");
    client
        .register_shm_slot(
            NvencSlot {
                slot_id: 0,
                pitch: 128 * 4,
                mem_size: 128 * 72 * 4,
                offset: 0,
            },
            shm_file.as_raw_fd(),
        )
        .expect("register shm slot");
    let mut out = Vec::new();
    let enc = client
        .encode_shm_slot(0, 0, true, &mut out)
        .expect("encode shm slot");
    assert_eq!(enc.encode_us, 950);
    assert_eq!(out, sample_hevc_idr());
    drop(client);

    let seen = worker.join().expect("worker join");
    assert_eq!(seen, vec![OP_REGISTER_SHM_SLOT, OP_ENCODE_SHM_SLOT]);
    let _ = fs::remove_dir_all(&dir);
}

fn recv_hdr_and_optional_fd(sock: &mut UnixStream) -> Option<([u8; 24], Option<OwnedFd>)> {
    let mut hdr = [0u8; 24];
    let mut iov = libc::iovec {
        iov_base: hdr.as_mut_ptr().cast(),
        iov_len: hdr.len(),
    };
    let mut cmsg_buf = [0u8; 64];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_buf.len() as _;
    let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, 0) };
    if n <= 0 {
        return None;
    }
    let mut got_fd = None;
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let mut raw_fd: libc::c_int = -1;
                std::ptr::copy_nonoverlapping(
                    libc::CMSG_DATA(cmsg),
                    (&mut raw_fd as *mut libc::c_int).cast::<u8>(),
                    std::mem::size_of::<libc::c_int>(),
                );
                if raw_fd >= 0 {
                    got_fd = Some(OwnedFd::from_raw_fd(raw_fd));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    let read = n as usize;
    if read < hdr.len() {
        sock.read_exact(&mut hdr[read..]).ok()?;
    }
    Some((hdr, got_fd))
}

#[test]
fn nvenc_desktop_encoder_crops_and_streams_through_shm_slot() {
    let sock_path = PathBuf::from(format!("/tmp/cvr-enc-{}.sock", std::process::id()));
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind mock worker");

    let worker = thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("accept client");
        let mut ops = Vec::new();
        let mut init_format = None;
        let mut shm_file: Option<fs::File> = None;
        let mut captured_pixels = Vec::new();
        while let Some((hdr, fd)) = recv_hdr_and_optional_fd(&mut sock) {
            let opcode = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
            let payload_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
            let seq = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                sock.read_exact(&mut payload).unwrap();
            }
            ops.push(opcode);
            let mut reply = Vec::new();
            match opcode {
                1 => {
                    init_format = Some(u32::from_le_bytes(payload[28..32].try_into().unwrap()));
                }
                OP_REGISTER_SHM_SLOT => {
                    let owned = fd.expect("SCM_RIGHTS SHM fd");
                    shm_file = Some(fs::File::from(owned));
                }
                OP_ENCODE_SHM_SLOT => {
                    let f = shm_file.as_mut().expect("registered SHM file");
                    f.seek(SeekFrom::Start(0)).unwrap();
                    captured_pixels.clear();
                    f.read_to_end(&mut captured_pixels).unwrap();
                    let bs = sample_hevc_idr();
                    reply.extend_from_slice(&0u64.to_le_bytes());
                    reply.extend_from_slice(&(bs.len() as u32).to_le_bytes());
                    reply.extend_from_slice(&420u32.to_le_bytes());
                    reply.extend_from_slice(&3u32.to_le_bytes());
                    reply.extend_from_slice(&0u32.to_le_bytes());
                    reply.extend_from_slice(&bs);
                }
                _ => {}
            }
            let mut rhdr = [0u8; 24];
            rhdr[0..4].copy_from_slice(&NVENC_MAGIC.to_le_bytes());
            rhdr[4..6].copy_from_slice(&NVENC_VERSION.to_le_bytes());
            rhdr[6..8].copy_from_slice(&opcode.to_le_bytes());
            rhdr[12..16].copy_from_slice(&(reply.len() as u32).to_le_bytes());
            rhdr[16..24].copy_from_slice(&seq.to_le_bytes());
            sock.write_all(&rhdr).unwrap();
            if !reply.is_empty() {
                sock.write_all(&reply).unwrap();
            }
        }
        (ops, init_format, captured_pixels)
    });

    let mut encoder = NvencDesktopEncoder::new(&sock_path, Duration::from_secs(2));
    let mut cfg = DesktopEncoderConfig {
        width: 4,
        height: 2,
        fps: 60,
        bitrate_bps: 8_000_000,
        codec: NvencCodec::Hevc,
        format: PixelFormat::Rgbx8,
    };
    encoder.configure(cfg).expect("configure");
    // Bitrate/fps change reconfigures in place without re-initializing.
    cfg.bitrate_bps = 12_000_000;
    encoder.configure(cfg).expect("reconfigure");

    // 8x4 Rgbx8 source with distinct crop bytes at (2, 1, 4x2).
    let mut src = vec![0u8; 8 * 4 * 4];
    for y in 0..4usize {
        for x in 0..8usize {
            let off = (y * 8 + x) * 4;
            src[off] = (x as u8) * 10;
            src[off + 1] = (y as u8) * 20;
            src[off + 2] = 0xAA;
            src[off + 3] = 0xFF;
        }
    }
    let frame = DesktopFrame {
        content_seq: 1,
        width: 8,
        height: 4,
        stride: 8 * 4,
        format: PixelFormat::Rgbx8,
        cursor_in_video: false,
        pixels: src,
    };
    let mut bs = Vec::new();
    encoder
        .encode_frame(&frame, Some([2, 1, 4, 2]), true, &mut bs)
        .expect("encode cropped frame");
    assert_eq!(bs, sample_hevc_idr());
    drop(encoder);

    let (ops, init_format, captured_pixels) = worker.join().expect("worker join");
    assert_eq!(init_format, Some(1), "Rgbx8 maps to NvencFormat::Rgba8 (1)");
    assert_eq!(
        ops,
        vec![1, OP_REGISTER_SHM_SLOT, 3, OP_ENCODE_SHM_SLOT, 7, 8]
    );
    assert_eq!(captured_pixels.len(), 4 * 2 * 4);
    // First pixel of crop (x=2, y=1): [20, 20, 0xAA, 0xFF].
    assert_eq!(&captured_pixels[0..4], &[20, 20, 0xAA, 0xFF]);
    // Last pixel of crop (x=5, y=2): [50, 40, 0xAA, 0xFF].
    assert_eq!(&captured_pixels[28..32], &[50, 40, 0xAA, 0xFF]);
    let _ = fs::remove_file(&sock_path);
}

#[test]
fn desktop_stream_reconfigures_and_emits_idr_after_encode_error() {
    struct RecoveringEncoder {
        configured: bool,
        failed_once: bool,
        configure_calls: Arc<AtomicU64>,
        idr_after_fail: Arc<AtomicBool>,
    }

    impl DesktopEncoder for RecoveringEncoder {
        fn configure(&mut self, _cfg: DesktopEncoderConfig) -> Result<(), String> {
            self.configured = true;
            self.configure_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn encode_frame(
            &mut self,
            _frame: &DesktopFrame,
            _crop: Option<[u32; 4]>,
            force_idr: bool,
            bitstream_out: &mut Vec<u8>,
        ) -> Result<(), String> {
            if !self.configured {
                return Err("NVENC desktop encoder was not configured".into());
            }
            if !self.failed_once {
                self.failed_once = true;
                self.configured = false;
                return Err("transient NVENC socket drop".into());
            }
            bitstream_out.clear();
            if force_idr {
                self.idr_after_fail.store(true, Ordering::Release);
                bitstream_out.extend_from_slice(&sample_hevc_idr());
            } else {
                bitstream_out.extend_from_slice(&sample_hevc_pframe());
            }
            Ok(())
        }
    }

    struct RecoveringBackend {
        shots_dir: PathBuf,
        movies_dir: PathBuf,
        configure_calls: Arc<AtomicU64>,
        idr_after_fail: Arc<AtomicBool>,
    }

    impl DesktopBackend for RecoveringBackend {
        fn displays(&self) -> DisplayList {
            DisplayList {
                displays: vec![DisplayInfo {
                    stream: DESKTOP_STREAM,
                    name: "Main".into(),
                    points: [64, 32],
                    removable: false,
                }],
                can_add: false,
                notice: None,
            }
        }

        fn display_rects(&self) -> Vec<DisplayRect> {
            vec![DisplayRect {
                stream: DESKTOP_STREAM,
                display_id: 1,
                bounds: Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 64.0,
                    h: 32.0,
                },
                pixels: [64, 32],
            }]
        }

        fn capture_display(&self, _stream: u8, _after_seq: u64) -> Option<DesktopFrame> {
            Some(DesktopFrame {
                content_seq: 1,
                width: 64,
                height: 32,
                stride: 64 * 4,
                format: PixelFormat::Bgrx8,
                cursor_in_video: false,
                pixels: vec![0u8; 64 * 32 * 4],
            })
        }

        fn cursor(&self, _stream: u8) -> Option<Cursor> {
            None
        }

        fn windows(&self) -> Vec<WindowInfo> {
            Vec::new()
        }

        fn focus_window(&self, _window_id: u32) -> bool {
            false
        }

        fn inject_mouse(&self, _stream: u8, _mouse: Mouse) {}
        fn inject_key_text(&self, _text: &str) {}
        fn inject_key(&self, _code: KeyCode, _modifiers: KeyModifiers) {}
        fn release_inputs(&self) {}

        fn create_encoder(&self) -> Option<Box<dyn DesktopEncoder>> {
            Some(Box::new(RecoveringEncoder {
                configured: false,
                failed_once: false,
                configure_calls: Arc::clone(&self.configure_calls),
                idr_after_fail: Arc::clone(&self.idr_after_fail),
            }))
        }

        fn media_dirs(&self) -> (PathBuf, PathBuf) {
            (self.shots_dir.clone(), self.movies_dir.clone())
        }

        fn notify(&self, _text: &str) {}
    }

    let root = unique_temp_dir("recover");
    let configure_calls = Arc::new(AtomicU64::new(0));
    let idr_after_fail = Arc::new(AtomicBool::new(false));
    let backend = Arc::new(RecoveringBackend {
        shots_dir: root.join("shots"),
        movies_dir: root.join("movies"),
        configure_calls: Arc::clone(&configure_calls),
        idr_after_fail: Arc::clone(&idr_after_fail),
    });

    let cfg = HostConfig {
        bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        host_name: "Recover Test".into(),
        discovery_port: None,
        fps: 90.0,
        eye_width: 1024,
        bitrate_bps: 40_000_000,
        codec: NvencCodec::Hevc,
        tcp_media: true,
        audio: false,
    };
    let host_id = Identity::generate().expect("host id");
    let host_pub = host_id.public_key();
    let mut server = StreamServer::bind(cfg, host_id).expect("bind");
    server.set_desktop_backend(Arc::clone(&backend) as Arc<dyn DesktopBackend>);
    let addr = server.local_addr().expect("local addr");

    let srv_handle = thread::spawn(move || {
        server.accept_one(None).expect("accept headset");
        run_desktop_only_loop(&mut server);
    });

    let client_id = Identity::generate().expect("client id");
    let link = Arc::new(
        ClientLink::connect(
            addr,
            &quest_caps(),
            &client_id,
            Some(host_pub),
            Duration::from_secs(3),
        )
        .expect("connect"),
    );
    let rx = spawn_client_reader(Arc::clone(&link));

    link.duplex
        .send_control(&ClientMsg::DisplayWish {
            stream: DESKTOP_STREAM,
            wish: DesktopWish {
                enabled: true,
                max_fps: 30,
                max_width: 64,
            },
        })
        .expect("wish desktop");

    let (stream_id, key) = wait_for(&rx, Duration::from_secs(3), |ev| match ev {
        ClientEvent::Frame { stream, key, bytes } if stream == DESKTOP_STREAM && bytes > 0 => {
            Some((stream, key))
        }
        _ => None,
    });
    assert_eq!(stream_id, DESKTOP_STREAM);
    assert!(key);
    assert!(
        configure_calls.load(Ordering::Acquire) >= 2,
        "must reconfigure after encode error"
    );
    assert!(
        idr_after_fail.load(Ordering::Acquire),
        "must emit fresh IDR after reconfigure"
    );

    link.duplex.close();
    drop(link);
    let _ = srv_handle.join();
    let _ = fs::remove_dir_all(&root);
}
