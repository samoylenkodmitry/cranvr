# Open work

## Not tested yet

- **OpenVR games in a worn headset.** `openvr_smoke.exe`, Serious Sam VR (Steam app 465240) and Google Earth VR (Steam app 348250) render in both eyes through OpenComposite on test hosts and a Quest 3 on a desk. First-start shader compilation in Serious Sam VR builds about 1900 shaders in roughly 2.5 minutes into `Temp/ShaderCache`. Full worn-headset sessions with Touch controllers, OpenVR seated spaces and `IVRInput` action manifests in real games remain untested.
- **Drawn keyboard and real hand pinch on Quest 3.** The hands visibility rule (`hands.rs`) passed scripted hand tests on the Android XR emulator (`scripts/build-client.sh --scripted-hand --xr-store android-xr`). Direct hand pinch on the ball, menu panels and floating keyboard has not been measured on a worn Quest 3.
- **STAGE reference space camera parity.** Runtime patch 0007 exposes STAGE alongside LOCAL and VIEW. BasaltVR currently maps STAGE to the same origin as LOCAL. Floor-mode camera height across Unity and Unreal games needs visual comparison in a worn headset.
- **Body, face and eye tracking from a worn headset.** Protocol forwarding, runtime extensions and permission justifications pass probe tests. Live eye/face frames from a worn Quest Pro or Android XR headset have not been captured.
- **Extra virtual displays created from the headset menu.** `scripts/e2e.sh --displays 3` adds two virtual displays automatically. Creating and removing them from the in-headset menu in a worn headset remains untested.
- **Sound with the Mac muted.** Audio capture delivers 200 PCM packets per second with zero gaps in worn Beat Saber sessions. Behavior when the Mac output device itself is muted needs a worn-headset check.
- **Multiple clients across a host restart.** Rapidly switching headsets across a host restart during an active stream has not been tested on hardware.
- **Modded Beat Saber extensions under DXMT.** Vanilla and SongCore-modded Beat Saber runs 120 Hz worn sessions cleanly (34.6 minutes, zero disconnects, zero audio gaps). Heavy `Chroma` and `NoodleExtensions` maps need shader and frame-time measurements.

## Next steps

GitHub issue #317 tracks the active post-`v0.2.3` engineering backlog. `docs/plan.md` summarizes the shipped pipeline and upcoming protocol and streaming work. `docs/cranpose-xr.md` covers Cranpose apps for VR stores.
