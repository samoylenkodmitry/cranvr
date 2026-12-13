//! CLI entry point for `cranvr-nvenc-host`.

use cranvr_nvenc_host::{
    GameEvent, HostConfig, NvencClient, NvencCodec, RuntimeLink, SlotReceiver, StreamServer,
    MAX_SLOTS,
};
use cranvr_proto::{identity::Identity, wire::Pose};
use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn main() {
    let mut cfg = HostConfig::default();
    let mut nvenc_sock = PathBuf::from("/run/cranos-nvenc.sock");
    let mut slot_sock = PathBuf::from("/tmp/cranvr-slots.sock");
    let mut control_file = PathBuf::from("/tmp/cranvr-control.txt");

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--nvenc-socket" => {
                if let Some(p) = args.next() {
                    nvenc_sock = PathBuf::from(p);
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
            "--port" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u16>().ok()) {
                    cfg.bind_addr = SocketAddr::from(([0, 0, 0, 0], v));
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
            "--mbps" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u64>().ok()) {
                    cfg.bitrate_bps = v.saturating_mul(1_000_000);
                }
            }
            "--h264" => cfg.codec = NvencCodec::H264,
            "--tcp" => cfg.tcp_media = true,
            "--help" | "-h" => {
                eprintln!(
                    "usage: cranvr-nvenc-host [--nvenc-socket PATH] [--slot-socket PATH] [--control-file PATH] [--port N] [--fps N] [--eye-width N] [--mbps N] [--h264] [--tcp]"
                );
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }

    let identity = Identity::generate().expect("host identity generation failed");
    let mut server = StreamServer::bind(cfg.clone(), identity).expect("failed to bind host port");
    let addr = server.local_addr().expect("failed to read local address");
    eprintln!("cranvr-nvenc-host listening on {addr}");

    let (runtime, rx) = RuntimeLink::start(
        &control_file,
        (cfg.eye_width, cfg.eye_width),
        cfg.fps.round() as u32,
    )
    .expect("failed to start BasaltVR runtime link");
    let runtime = Arc::new(runtime);
    eprintln!("runtime control file: {}", runtime.control_file().display());

    let slots = SlotReceiver::bind(&slot_sock).expect("failed to bind VRAM slot socket");
    eprintln!("VRAM slot socket: {}", slots.socket_path().display());

    loop {
        let init = match server.accept_one(Some(Arc::clone(&runtime))) {
            Ok(init) => init,
            Err(err) => {
                eprintln!("headset accept failed: {err}");
                continue;
            }
        };
        let mut nvenc = match NvencClient::connect(&nvenc_sock, Duration::from_secs(5)) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("NVENC worker connect failed ({}): {err}", nvenc_sock.display());
                server.close_session();
                continue;
            }
        };
        if let Err(err) = nvenc.init(init) {
            eprintln!("NVENC init failed: {err}");
            server.close_session();
            continue;
        }
        let mut synced = [0u64; MAX_SLOTS];
        if let Err(err) = slots.sync_to_nvenc(&mut nvenc, &mut synced) {
            eprintln!("NVENC slot sync failed: {err}");
            server.close_session();
            continue;
        }
        while let Ok(event) = rx.recv() {
            match event {
                GameEvent::Frame(frame) => {
                    if let Err(err) = slots.sync_to_nvenc(&mut nvenc, &mut synced) {
                        eprintln!("NVENC slot sync failed: {err}");
                        break;
                    }
                    let slot = frame.views.first().map_or(0, |v| (v.image_index / 2) % 4);
                    if !slots.has_slot(slot) {
                        runtime.frame_consumed(frame.number);
                        continue;
                    }
                    let poses = [
                        frame.views.first().map_or(Pose::IDENTITY, |v| v.pose),
                        frame.views.get(1).or(frame.views.first()).map_or(Pose::IDENTITY, |v| v.pose),
                    ];
                    if let Err(err) =
                        server.encode_and_send_slot(&mut nvenc, slot, poses, frame.tracking_ns)
                    {
                        eprintln!("frame send failed: {err}");
                        break;
                    }
                    runtime.frame_consumed(frame.number);
                }
                GameEvent::SwapchainDestroyed { .. } => {
                    slots.clear();
                    let _ = slots.sync_to_nvenc(&mut nvenc, &mut synced);
                }
                GameEvent::Haptic(haptic) => {
                    let _ = server.send_haptic(haptic);
                }
                GameEvent::Disconnected => break,
                _ => {}
            }
        }
        // Drop the socket without OP_SHUTDOWN so the NVENC worker keeps accepting reconnects.
        drop(nvenc);
        server.close_session();
    }
}
