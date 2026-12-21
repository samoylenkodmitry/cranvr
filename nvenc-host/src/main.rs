//! CLI entry point for `cranvr-nvenc-host`.

use cranvr_nvenc_host::{
    accept_one_draining_runtime, load_or_create_identity, run_desktop_only_loop, run_session_loop,
    AudioReceiver, CranosNvencClient, HostConfig, NvencClient, NvencCodec, NvencSession,
    RuntimeLink, SessionOutcome, SlotReceiver, StreamServer,
};
use cranvr_proto::identity::Identity;
use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

enum NvencBackend {
    UnixSocket(PathBuf),
    CranosDevice { device: PathBuf, drm_node: PathBuf },
}

fn main() {
    if env::args().nth(1).as_deref() == Some("launch") {
        std::process::exit(cranvr_nvenc_host::launcher::run_launch());
    }
    let mut cfg = HostConfig::default();
    let mut discovery_port_override: Option<u16> = None;
    let mut eye_height: Option<u32> = None;
    let mut nvenc_sock = PathBuf::from("/run/cranos-nvenc.sock");
    let mut vr_bus: Option<PathBuf> = None;
    let mut cranos_nvenc_device: Option<PathBuf> = None;
    let mut drm_node = PathBuf::from("/dev/dri/renderD128");
    let mut slot_sock = PathBuf::from("/tmp/cranvr-slots.sock");
    let mut control_file = PathBuf::from("/tmp/cranvr-control.txt");
    let mut audio_sock: Option<PathBuf> = None;
    let mut identity_file: Option<PathBuf> = None;
    let mut desktop_only = false;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--nvenc-socket" => {
                if let Some(p) = args.next() {
                    nvenc_sock = PathBuf::from(p);
                }
            }
            "--cranos-vr-bus" => {
                vr_bus = Some(args.next().map(PathBuf::from).unwrap_or_else(|| {
                    eprintln!("--cranos-vr-bus requires a device path");
                    std::process::exit(2)
                }));
            }
            "--cranos-nvenc-device" => {
                if let Some(p) = args.next() {
                    cranos_nvenc_device = Some(PathBuf::from(p));
                }
            }
            "--drm-node" => {
                if let Some(p) = args.next() {
                    drm_node = PathBuf::from(p);
                }
            }
            "--slot-socket" => {
                if let Some(p) = args.next() {
                    slot_sock = PathBuf::from(p);
                }
            }
            "--control-file" => {
                if let Some(p) = args.next() {
                    control_file = PathBuf::from(p);
                }
            }
            "--audio-socket" => {
                if let Some(p) = args.next() {
                    audio_sock = Some(PathBuf::from(p));
                    cfg.audio = true;
                }
            }
            "--port" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u16>().ok()) {
                    cfg.bind_addr = SocketAddr::from(([0, 0, 0, 0], v));
                }
            }
            "--name" => {
                if let Some(name) = args.next() {
                    cfg.host_name = name;
                }
            }
            "--identity-file" => {
                if let Some(p) = args.next() {
                    identity_file = Some(PathBuf::from(p));
                }
            }
            "--discovery-port" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u16>().ok()) {
                    discovery_port_override = Some(v);
                }
            }
            "--fps" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<f32>().ok()) {
                    cfg.fps = v;
                }
            }
            "--eye-width" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u32>().ok()) {
                    cfg.eye_width = v;
                }
            }
            "--eye-height" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u32>().ok()) {
                    eye_height = Some(v);
                }
            }
            "--mbps" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u64>().ok()) {
                    cfg.bitrate_bps = v.saturating_mul(1_000_000);
                }
            }
            "--h264" => cfg.codec = NvencCodec::H264,
            "--tcp" => cfg.tcp_media = true,
            "--desktop-only" => desktop_only = true,
            "--help" | "-h" => {
                eprintln!(
                    "usage: cranvr-nvenc-host [--nvenc-socket PATH | --cranos-nvenc-device PATH [--cranos-vr-bus PATH] [--drm-node PATH]] [--slot-socket PATH] [--control-file PATH] [--audio-socket PATH] [--port N] [--name NAME] [--identity-file PATH] [--discovery-port N] [--fps N] [--eye-width N] [--eye-height N] [--mbps N] [--h264] [--tcp] [--desktop-only]"
                );
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    // Match Quest 3's 1680x1760 eye aspect ratio before any headset connects so a runtime started
    // early allocates stereo textures matching the negotiated NVENC dimensions.
    let initial_eye_height = eye_height
        .unwrap_or_else(|| ((cfg.eye_width.saturating_mul(1760).saturating_add(840)) / 1680) & !1)
        .max(2);
    if let Some(bus) = vr_bus {
        let Some(device) = cranos_nvenc_device.as_deref().filter(|p| *p != bus && !desktop_only) else {
            eprintln!("--cranos-vr-bus requires a separate --cranos-nvenc-device and game mode");
            std::process::exit(2);
        };
        let client = cranvr_nvenc_host::vr_bus_client::VrBusClient {
            bus: &bus,
            nvenc: device,
            drm: &drm_node,
            control: &control_file,
            slots: &slot_sock,
            audio: audio_sock.as_deref(),
        };
        if let Err(err) = client.run((cfg.eye_width, initial_eye_height), cfg.fps.round() as u32) {
            eprintln!("CranOS VR bus failed: {err}");
            std::process::exit(1);
        }
        return;
    }

    let backend = match cranos_nvenc_device {
        Some(device) => NvencBackend::CranosDevice { device, drm_node },
        None => NvencBackend::UnixSocket(nvenc_sock),
    };

    cfg.discovery_port = match discovery_port_override {
        Some(0) => None,
        Some(p) => Some(p),
        None => Some(cfg.bind_addr.port()),
    };

    let identity = match identity_file.as_deref() {
        Some(path) => load_or_create_identity(path).unwrap_or_else(|err| {
            eprintln!("failed to load or create host identity {}: {err}", path.display());
            std::process::exit(1);
        }),
        None => Identity::generate().expect("host identity generation failed"),
    };
    let mut server = StreamServer::bind(cfg.clone(), identity).expect("failed to bind host port");
    let addr = server.local_addr().expect("failed to read local address");
    eprintln!("cranvr-nvenc-host listening on {addr}");
    if let Some(v6_addr) = server.local_ipv6_addr() {
        eprintln!("cranvr-nvenc-host listening on {v6_addr} (IPv6 / USB cable)");
    }
    let (disc_v4, disc_v6) = server.discovery_addrs();
    if disc_v4.is_some() || disc_v6.is_some() {
        eprintln!(
            "cranvr-nvenc-host discovery as {:?} on v4={disc_v4:?} v6={disc_v6:?}",
            cfg.host_name
        );
    }

    let _audio = audio_sock.as_deref().map(|path| {
        let rx = AudioReceiver::bind(path, server.audio_slot())
            .expect("failed to bind audio PCM socket");
        eprintln!("audio PCM socket: {}", rx.socket_path().display());
        rx
    });

    if desktop_only {
        loop {
            if let Err(err) = server.accept_one(None) {
                eprintln!("headset accept failed: {err}");
                continue;
            }
            run_desktop_only_loop(&mut server);
        }
    }

    let (runtime, mut rx) = RuntimeLink::start(
        &control_file,
        (cfg.eye_width, initial_eye_height),
        cfg.fps.round() as u32,
    )
    .expect("failed to start BasaltVR runtime link");
    let runtime = Arc::new(runtime);
    eprintln!("runtime control file: {}", runtime.control_file().display());

    let slots = SlotReceiver::bind(&slot_sock).expect("failed to bind VRAM slot socket");
    eprintln!("VRAM slot socket: {}", slots.socket_path().display());

    let mut active_eye_size = (cfg.eye_width, initial_eye_height);
    loop {
        let init = match accept_one_draining_runtime(&mut server, &runtime, &mut rx, &slots) {
            Ok(init) => init,
            Err(err) => {
                eprintln!("headset accept failed: {err}");
                continue;
            }
        };
        let negotiated_eye = (init.width / 2, init.height);
        if runtime.is_connected() && negotiated_eye != active_eye_size {
            eprintln!(
                "warning: connected runtime configured for {}x{} eye but headset negotiated {}x{}; restart runtime or pass --eye-height {}",
                active_eye_size.0, active_eye_size.1, negotiated_eye.0, negotiated_eye.1, negotiated_eye.1
            );
        }
        if let Err(err) = runtime.set_view_size(negotiated_eye, init.fps_num) {
            eprintln!(
                "failed to update runtime control file ({}): {err}",
                runtime.control_file().display()
            );
            server.close_session();
            continue;
        }
        active_eye_size = negotiated_eye;
        match &backend {
            NvencBackend::UnixSocket(sock_path) => {
                let mut nvenc = match NvencClient::connect(sock_path, Duration::from_secs(5)) {
                    Ok(c) => c,
                    Err(err) => {
                        eprintln!(
                            "NVENC worker connect failed ({}): {err}",
                            sock_path.display()
                        );
                        server.close_session();
                        continue;
                    }
                };
                if let Err(err) = nvenc.init(init) {
                    eprintln!("NVENC init failed: {err}");
                    server.close_session();
                    continue;
                }
                run_session_loop(
                    &mut server,
                    &runtime,
                    &rx,
                    &slots,
                    &mut nvenc,
                    |client, synced| slots.sync_to_nvenc(client, synced),
                    |_| false,
                );
                // Drop the socket without OP_SHUTDOWN so the UNIX NVENC worker keeps accepting reconnects.
                drop(nvenc);
            }
            NvencBackend::CranosDevice { device, drm_node } => {
                let mut nvenc = match CranosNvencClient::open_device(device, Duration::from_secs(5))
                {
                    Ok(c) => c,
                    Err(err) => {
                        eprintln!(
                            "CranOS NVENC device open failed ({}): {err}",
                            device.display()
                        );
                        server.close_session();
                        continue;
                    }
                };
                if let Err(err) = nvenc.init(init) {
                    eprintln!("CranOS NVENC init failed: {err}");
                    let _ = nvenc.shutdown();
                    server.close_session();
                    continue;
                }
                let drm_path: &Path = drm_node.as_path();
                let outcome = run_session_loop(
                    &mut server,
                    &runtime,
                    &rx,
                    &slots,
                    &mut nvenc,
                    |client, synced| slots.sync_to_cranos_nvenc(client, drm_path, synced),
                    |client| client.shutdown().is_ok(),
                );
                // The loop already requests shutdown when it cannot confirm frame completion.
                if !matches!(outcome, SessionOutcome::AmbiguousEncodeError { .. }) {
                    let _ = nvenc.shutdown();
                }
            }
        }
        server.close_session();
    }
}
