

https://github.com/user-attachments/assets/a1d6ec8d-2d81-4e6d-b0a1-abdd53806107

# cranvr

https://github.com/user-attachments/assets/8c58fbfc-4ba8-43ad-a4a8-9bc6d51156b0

cranvr plays Windows VR games from Steam on a Meta Quest 3. The games run on an Apple Silicon Mac. The headset shows them as a stream over Wi-Fi or a USB cable. The headset can also show the Mac's displays as panels.

- **Mac app:** `brew install --cask samoylenkodmitry/cranvr/cranvr`, [GitHub Releases](https://github.com/samoylenkodmitry/cranvr/releases), [itch.io](https://samoylenkodmitry.itch.io/cranvr)
- **Quest app:** [SideQuest](https://sidequestvr.com/app/64888/cranvr), [Meta Horizon Store](https://www.meta.com/experiences/quest/1152954940439977/) (pending review), [itch.io](https://samoylenkodmitry.itch.io/cranvr), [GitHub Releases](https://github.com/samoylenkodmitry/cranvr/releases)

<p>
  <img src="docs/images/hand-menu.png" width="49%" alt="The hand menu in the headset">
  <img src="docs/images/stream-settings.png" width="40%" alt="The stream settings in the headset">
</p>

## What you need

- A Mac with Apple Silicon and macOS 14.2 or newer.
- A Meta Quest 3.
- Wi-Fi on 5 GHz or 6 GHz for the Mac and the headset, or a USB cable between them.
- A Steam account with the games.

## Install

### Mac app

Choose one option:

- **Homebrew (recommended):**
  ```sh
  brew install --cask samoylenkodmitry/cranvr/cranvr
  ```
  Run `brew upgrade --cask cranvr` for updates.
- **GitHub Releases:** Download the newest `cranvr-*.dmg` from [GitHub Releases](https://github.com/samoylenkodmitry/cranvr/releases). Open the disk image and drag cranvr to Applications.
- **itch.io:** Download `cranvr-*.dmg` from [itch.io](https://samoylenkodmitry.itch.io/cranvr). Open the disk image and drag cranvr to Applications.

Open cranvr on the Mac. macOS asks for Screen Recording, System Audio Recording and Accessibility. Allow all three. The game sound needs System Audio Recording. Accessibility lets a controller work as the Mac's mouse.

### Quest headset app

Choose one option:

- **Meta Horizon Store:** Install from the [Meta Horizon Store](https://www.meta.com/experiences/quest/1152954940439977/) (pending review). This option needs no Developer Mode.
- **SideQuest:** Install from [SideQuest](https://sidequestvr.com/app/64888/cranvr). SideQuest tracks the newest GitHub release automatically.
- **itch.io:** Download `cranvr-client-*.apk` from [itch.io](https://samoylenkodmitry.itch.io/cranvr) and install it with `adb install -r` or SideQuest.
- **GitHub Releases (`adb`):** Download `cranvr-client-*.apk` from [GitHub Releases](https://github.com/samoylenkodmitry/cranvr/releases) and run:
  ```sh
  adb install -r cranvr-client-*.apk
  ```

Sideloading through SideQuest or `adb` needs Developer Mode on the headset. Match the Mac app and the headset app to the same release version.

## Connect the headset

1. Open cranvr on the headset. A sideloaded build appears in the app library under Unknown Sources.
2. The headset lists the Macs that run cranvr. Press your Mac.
3. The first time, the headset and the Mac show a code of six digits. Press Allow on the Mac when the two codes match.

With a USB cable, the headset lists "This Mac by USB cable" first. A headset that already paired with that Mac connects automatically over the cable at launch. The first time, macOS asks "Allow accessory to connect?". Click Allow.

## Play a game

1. In the Mac window, open the Play tab. Press "Set up games". It installs Rosetta 2, the game support (Wine and the VR runtime) and Steam for Windows. macOS asks for your password for Rosetta 2.
2. Sign in to Steam in the Steam window. Install a game there.
3. Press Play next to the game in the Play tab. The hand menu in the headset starts games too.

Beat Saber and Serious Sam VR: The Last Hope run. Other Steam VR games may run. cranvr never bypasses anti-cheat: a game whose anti-cheat refuses Wine does not run.

## In the headset

- Hold the left controller's menu button or B to open the hand menu. A press on the ball above the left controller opens it too. The menu shows or hides the panels, starts games and opens the settings.
- The Mac's displays show as panels. Point at a panel to move the Mac's mouse. Pull the trigger to click. Push the thumbstick to scroll.
- Point at the handle under a panel and hold the trigger to move the panel.
- Press the cutout pyramid under a display panel beside the move sphere to draw any shape on the screen. You can also press Grip on a display panel and press Cut out, or press Cut out in the hand menu. The cut piece floats as a transparent panel in VR. You can move and resize the piece anywhere in the room. The Mac saves a transparent PNG in `~/Pictures/cranvr`.
- With your hands and no controller, touch a button, the ball, the gem or a display's panel with your index fingertip to press it. A touch on a display clicks the Mac's mouse at that point. From farther away, point with your hand and pinch.

## Record and screenshot

Press the recording gem above your left hand to start a recording. The gem glows red while it records. Press it again to stop. Press the screenshot gem beside the recording gem to take a photo. The hand menu and the Mac window have Record and Screenshot buttons too. Videos go to `~/Movies/cranvr` on the Mac with the game sound. Photos go to `~/Pictures/cranvr` on the Mac.

Choose the capture source on the Record page in Settings or in the VR console:
- **Automatic** (default): uses the headset recorder over USB debugging when available. It falls back to Headset (Screen share) when USB debugging is off or over Wi-Fi.
- **Headset (USB debugging)**: captures the full headset view (passthrough and overlays included) through `adb` over a USB cable.
- **Headset (Screen share)**: captures the headset display over Wi-Fi or non-ADB USB through Android's screen-sharing consent dialog.
- **Mac (Game / Display)**: encodes the game eye or Mac desktop directly on the Mac with hardware VideoToolbox HEVC and zero headset load.

Turn on **Sync Quest captures** on the Record page to copy native headset captures (`Meta + Trigger`) to `~/Pictures/cranvr` and `~/Movies/cranvr` automatically over the cranvr link. To record a cropped region of a Mac display, open the cutout toolbar under a display panel, choose **Record crop** and drag a rectangle. Press the recording gem or the Record button to stop.

## Build from source

[docs/README.md](docs/README.md) lists the developer documentation: the build, the parts, the protocol, the games and the tests. [AGENTS.md](AGENTS.md) holds the rules for work on the code. [docs/privacy.md](docs/privacy.md) holds the privacy policy.

## License

Choose [Apache-2.0](LICENSE) or [MIT](LICENSE-MIT). Third-party code keeps its own license:

- cranvr's patches of Wine in `third_party/wine/` fall under Wine's LGPL 2.1 (`third_party/licenses/LGPL-2.1.txt`).
- The OpenVR headers in `steamvr/openvr/` keep Valve's license (`steamvr/openvr/LICENSE`).
- The foveation math follows ALVR v20.14.1 (MIT, `third_party/licenses/ALVR-MIT.txt`). BasaltVR is MIT.
- The game support download carries [OpenComposite](https://gitlab.com/znixian/OpenOVR) (GPL 3) as a separate program. The GPL covers it and cranvr's patches of it in `third_party/opencomposite/`. Each release of [cranvr-game-support](https://github.com/samoylenkodmitry/cranvr-game-support) carries its source and its license.
- The cranvr app icon (`assets/icon-1024.png`) was drawn by HomeStarRunnerTron.
