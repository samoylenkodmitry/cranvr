# Privacy policy

cranvr streams VR games and Mac displays from your Mac to your headset over your local network or a USB cable.

cranvr collects no personal data. It sends no analytics and no telemetry. It uses no cloud servers and no third-party tracking.

## Data between your Mac and your headset

The headset app sends head poses and controller input to your Mac. The Mac app sends video and audio back to your headset. Both apps encrypt that local session with keys held on your Mac and your headset. No data leaves your local network or USB cable.

## Optional permissions on the headset

- **Microphone:** The headset sends your voice to your Mac only when you select the headset microphone in settings and a game records audio.
- **Hand tracking and body tracking:** The headset sends joint poses to your Mac only when you grant permission and a running game requests them.
- **Face tracking and eye tracking:** The headset sends blend shapes or gaze poses to your Mac only when you grant permission and a running game requests them.
- **Local network and USB access:** The headset discovers your Mac and streams over Wi-Fi or a USB cable.
- **Screen capture:** The headset captures its display only when you choose Headset (Screen share) and approve the system share dialog. The PNG or MP4 file streams to your Mac over the encrypted local link.
- **Photos and videos:** The headset reads new screenshots and recordings from its capture folders only when you turn on Sync Quest captures and grant read permission. New files copy to your Mac over the encrypted local link.

## Optional permissions on the Mac

- **Screen Recording:** The Mac captures your displays while a display panel is open in the headset or when you take a Mac screenshot or recording.
- **System Audio Recording:** The Mac captures desktop audio and game audio to stream them to your headset.
- **Accessibility:** The Mac turns controller clicks and keyboard input into mouse events and key presses on your Mac.
- **Microphone:** A Windows game reads the selected Mac input device only when you choose that device in settings.

## Data stored on your devices

- The headset stores your paired host keys and panel settings in app preferences on the headset.
- The Mac app stores your settings and pairing keys in `~/Library/Application Support/cranvr`.
- Screen cutouts save PNG files in `~/Pictures/cranvr`.
- Headset recordings save video files in `~/Movies/cranvr`.

You can remove paired headsets in the Mac app settings. You can delete all local data by removing those folders and uninstalling the apps.

## Third-party downloads

The Mac app downloads game support archives from GitHub and Steam setup files from Valve only when you start game setup. Those downloads follow the privacy policies of GitHub and Valve.

## Contact

Users can report privacy questions at https://github.com/samoylenkodmitry/cranvr/issues.
