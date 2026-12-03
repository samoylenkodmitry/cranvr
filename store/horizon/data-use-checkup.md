# Meta Horizon Store Data Use Checkup & Permissions Guide

Use this reference when completing the **Data Use Checkup (DUC)**, **Privacy Policy**, and **IARC Age Rating** forms in the Meta Horizon Developer Dashboard for `dev.cranvr.client`.

- **Privacy Policy URL:** `https://github.com/samoylenkodmitry/cranvr/blob/main/docs/privacy.md`
- **Support URL:** `https://github.com/samoylenkodmitry/cranvr/issues`
- **Website URL:** `https://github.com/samoylenkodmitry/cranvr`

## Data collection summary

- cranvr collects **no** personal data, analytics, crash telemetry, advertising IDs, or Meta user profile data.
- cranvr operates **no** cloud servers. All traffic stays on the user's local Wi-Fi network or USB cable, encrypted point-to-point with ChaCha20-Poly1305 between the headset and the user's Mac.
- **Data shared with third parties:** None.
- **Data collected by developer:** None.

## Declared Android permissions & justifications

| Manifest permission | Required or optional | Purpose on device |
|---|---|---|
| `android.permission.INTERNET` | Required | Connects directly to the user's Mac on the local network or USB cable to stream video, audio and input. |
| `android.permission.ACCESS_NETWORK_STATE`, `android.permission.CHANGE_NETWORK_STATE` | Required | Detects Wi-Fi and USB network interfaces and binds the Mac connection over the USB cable when connected. |
| `org.khronos.openxr.permission.OPENXR`, `OPENXR_SYSTEM` | Required | Runs the immersive OpenXR session on Meta Quest hardware. |
| `android.permission.HAND_TRACKING`, `com.oculus.permission.HAND_TRACKING`, `horizonos.permission.HAND_TRACKING` | Optional (runtime) | Lets the user interact with Mac display panels by hand touch/pinch and forwards hand joints to a VR game on the Mac when the game requests them. |
| `android.permission.BODY_TRACKING`, `com.oculus.permission.BODY_TRACKING` | Optional (runtime) | Forwards upper-body poses to a VR game on the user's Mac only when the user grants permission and a game requests body tracking. |
| `android.permission.FACE_TRACKING`, `com.oculus.permission.FACE_TRACKING`, `horizonos.permission.FACE_TRACKING` | Optional (runtime) | Forwards facial expression weights to a VR game on the user's Mac only when the user grants permission and a game requests face tracking. |
| `android.permission.EYE_TRACKING_FINE`, `com.oculus.permission.EYE_TRACKING`, `horizonos.permission.EYE_TRACKING` | Optional (runtime) | Forwards eye gaze poses on headsets with eye cameras only when the user grants permission and a game requests eye tracking. |
| `com.oculus.permission.RENDER_MODEL` | Optional | Loads the Quest runtime's 3D controller models so pointers and hand menus align accurately with the user's physical controllers. |
| `android.permission.RECORD_AUDIO` | Optional (runtime) | Captures the headset microphone only when the user enables it and a game or recording on the Mac actively reads microphone audio. Never stored on the headset or sent off the local network. |
| `android.permission.FOREGROUND_SERVICE`, `android.permission.FOREGROUND_SERVICE_MEDIA_PROJECTION` | Optional (user consent per session) | Runs Android's consent-gated `MediaProjection` capture service (`CranposeScreenCaptureService`) only when the user selects **Headset (Screen share)** and approves Android's share dialog, streaming the screenshot or video to the user's Mac. |
| `android.permission.READ_MEDIA_IMAGES`, `android.permission.READ_MEDIA_VIDEO`, `android.permission.READ_EXTERNAL_STORAGE` (`maxSdkVersion=32`) | Optional (runtime) | Read-only access used only when the user enables **Sync Quest captures** to copy new native screenshots and recordings to the user's Mac over the encrypted local link. |

## IARC / Content Rating answers

- **Category:** Utility / Productivity (non-game companion streaming app).
- **Violence / Fear / Sexuality / Gambling / Profanity / Drugs:** None.
- **User interaction / Online features:** Local network connection to the user's own computer only; no built-in multiplayer chat, user-generated content marketplace, or in-app purchases.
- **Expected rating:** Everyone / PEGI 3 / USK 0.

## Reviewer testing notes (paste into Meta Review Notes)

> cranvr is a free, open-source companion app that streams Mac displays and VR games from an Apple Silicon Mac (macOS 14.2+) over local Wi-Fi or USB.
>
> Without a Mac running cranvr, the app opens cleanly in the passthrough/scene room with the Connect panel showing local network discovery, manual Mac address entry, and the left-hand menu ball. To test full streaming, install the notarized free Mac companion app (`cranvr-*.dmg`) from https://github.com/samoylenkodmitry/cranvr/releases on an Apple Silicon Mac on the same Wi-Fi network, click your Mac in the Connect panel, and approve the 6-digit pairing code on the Mac.
