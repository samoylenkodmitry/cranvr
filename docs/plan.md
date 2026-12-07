# cranvr plan

cranvr's host and the Cranpose client speak one protocol (`proto/`). Both ends live in this repository, so the protocol and the streaming pipeline evolve together. The client is a Cranpose XR app (see `docs/cranpose-xr.md`). One APK codebase targets Meta Quest, Android XR, Pico, Steam Frame and Android phones or tablets.

## What ships today

- **Transport and security:** Authenticated ChaCha20-Poly1305 encryption, TCP control, UDP media with per-frame Reed-Solomon parity, USB NCM link-local networking without Developer Mode (`client/src/usb_network.rs`) with `adb reverse` fallback, same-headset failover after 1 s of link silence, LAN discovery, pairing codes and clock sync.
- **Host pipeline:** Metal composition, Windows OpenXR/OpenVR/Vulkan/OpenGL VR games under Wine via BasaltVR and OpenComposite (plus the SteamVR driver), up to four virtual HiDPI Mac displays, window cutouts, low-latency PCM audio and headset microphone forwarding.
- **120 Hz streaming and latency:** Centered foveated HEVC encoding, 2-slice parallel encode/send/decode, VideoToolbox long-term reference (`LTR`) packet-loss recovery, Snapdragon Game Super Resolution (SGSR) upscaling on Quest, zero-copy `AHardwareBuffer` decode projection, late predicted poses right before GPU submit (runtime patch 0028), `xrWaitFrame` pose phase-lock (runtime patch 0029), zero-hold `GamePacer` admission gating and `DisplayLock` target scheduling.
- **App controls and distribution:** Native Mac app with per-game render size controls, single-game reset, auto-scale toggle, game-support archive updates, in-app update checker and automated release publishing to GitHub Releases, Homebrew, itch.io, SideQuest and Meta Horizon Store.

## Active priorities

Tracked in GitHub issue #317:

1. **Low-FPS frame-size capping.** Scale VideoToolbox bitrate with active game frame rate so temporary GPU dips (for example 57 to 70 fps at a 200 Mbps target) do not inflate single frames from ~165 KB to 253 to 282 KB and cause slow Quest decodes or bitrate cuts.
2. **Per-game refresh rate.** Let each game choose `Auto`, `72`, `80`, `90` or `120 Hz` alongside its render size so GPU-heavy titles hold a steady cadence.
3. **Steady-state display queue latency.** Measure unplanned `send_to_decode` target percentiles on Quest 3 with paired A/B runs to test reducing `decode_queue_ms` (~10.5 ms at 120 Hz) without increasing late frames.
4. **Quest pose gap investigation.** Isolate the `28 to 36 ms` tracking packet gaps (`p99 = 27 to 31 ms`) observed during steady 120 Hz play.
5. **Onboarding ergonomics.** Auto-connect to a known paired Mac at launch (with an opt-out setting and pause after manual disconnect) and show clear startup and shader-compilation progress before a game delivers its first frame.
6. **Broader store and headset reach.** Complete the Meta Horizon Store `LIVE` switch after review (#298), expand worn-headset compatibility testing and validate additional XR headsets.
7. **Frame generation (deferred).** A prior `XR_FB_space_warp` implementation (#307) was removed in #312 after pacing latency regressions. Revisit only if motion-vector generation produces a measured win on GPU-bound titles without degrading steady 120 Hz motion.
