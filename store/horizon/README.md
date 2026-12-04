# Publishing cranvr to Stores (Free)

cranvr is free and open source (Apache-2.0 / MIT). Each platform ships through its best-fit channel:

| Platform | Channel | Package ID | Artifact |
|---|---|---|---|
| **Meta Quest 3 / 3S / Pro** | [Meta Horizon Store](https://www.meta.com/experiences/quest/1152954940439977/) (Free) | `dev.cranvr.client` | `cranvr-client-horizon-VERSION.apk` (with `meta-entitlement`) |
| **Meta Quest (Sideload / SideQuest)** | [GitHub Releases](https://github.com/samoylenkodmitry/cranvr/releases) + [SideQuest](https://sidequestvr.com/app/64888/cranvr) + [itch.io](https://samoylenkodmitry.itch.io/cranvr) (Free) | `dev.cranvr.client` | `cranvr-client-VERSION.apk` (no Meta SDK) |
| **macOS (Apple Silicon)** | [Homebrew Cask](https://github.com/samoylenkodmitry/homebrew-cranvr) + [GitHub Releases](https://github.com/samoylenkodmitry/cranvr/releases) + [itch.io](https://samoylenkodmitry.itch.io/cranvr) notarized DMG (Free) | `dev.cranvr.cranvr` | `cranvr-VERSION.dmg` |
| **Android phone / tablet** | Google Play (Free) | `dev.cranvr.client.phone` | `cranvr-phone-VERSION.aab` |

> **Why not Mac App Store?** The Mac app requires private `CGVirtualDisplay` APIs, Accessibility (`CGEventPost`), Core Audio taps, and downloading the external Wine/DXMT/OpenComposite game support archive—none of which macOS App Sandbox allows. Every Mac release is signed with Developer ID and notarized by Apple automatically via `.github/workflows/release.yml`.

---

## 1. First-time Meta Horizon Developer setup (one-time)

1. Go to [developers.meta.com](https://developers.meta.com/) and create your Meta Horizon Developer organization (verified with 2FA / payout info not required for free apps).
2. Click **Create New App** → name it `cranvr` → choose **Meta Horizon Store (Quest)**.
3. Copy the numeric **App ID** from **Development → API** in the Meta Horizon Developer Dashboard.
4. Save it in GitHub: **Settings → Secrets and variables → Actions → Variables → New repository variable**:
   - Name: `CRANVR_META_APP_ID`
   - Value: `<your numeric Meta App ID>`
5. From the next `v*` tag push onward, `.github/workflows/release.yml` automatically builds and validates both:
   - `cranvr-client-VERSION.apk` (public GitHub Release sideload APK, no Meta SDK)
   - `cranvr-client-horizon-VERSION.apk` (entitlement-checked Meta Horizon Store APK in the `cranvr-store-packages` workflow artifact)

## 2. Build & validate locally

```zsh
# Meta Horizon Store APK (requires Meta App ID and your release keystore):
CRANVR_KEYSTORE=/path/to/cranvr-upload.jks \
CRANVR_KEYSTORE_PASSWORD=... \
CRANVR_KEY_ALIAS=cranvr \
  scripts/build-client.sh --horizon-store <META_APP_ID>

scripts/store/validate-horizon-apk.sh --require-entitlement target/client/cranvr-client-horizon.apk
```

## 3. Upload to Meta Horizon Store

Either upload `cranvr-client-horizon-VERSION.apk` directly in **Meta Horizon Developer Dashboard → Builds → Release Channels** (upload to **ALPHA** first to test on your Quest as a Release Channel subscriber, then promote to **PRODUCTION**), or upload via Meta's CLI:

```zsh
ovr-platform-util upload-quest-build \
  --app-id <META_APP_ID> \
  --app-secret <META_APP_SECRET> \
  --apk target/client/cranvr-client-horizon.apk \
  --channel ALPHA \
  --notes "cranvr release"
```

> **Important:** Because the Horizon Store APK includes `meta-entitlement`, installing it over `adb` fails the entitlement check unless your Meta account is subscribed to the app's ALPHA/RC/Production channel in the dashboard. Always use the plain `cranvr-client.apk` for local development over `adb`.

## 4. Store listing assets & forms

All required store cover art is generated reproducibly by:

```zsh
uv run --with pillow scripts/store/horizon-art.py
```

Generated assets in `store/horizon/assets/`:
- `cover-landscape-2560x1440.png` (2560×1440, 24-bit PNG, safe zones observed)
- `cover-square-1440x1440.png` (1440×1440, 24-bit PNG)
- `cover-portrait-1008x1440.png` (1008×1440, 24-bit PNG)
- `hero-3000x900.png` (3000×900, 24-bit PNG)
- `vr-landscape-1080x360.png` (1080×360, 24-bit PNG)
- `icon-512x512.png` (512×512, 24-bit PNG)
- `logo-transparent-1440x480.png` (1440×480, 32-bit RGBA PNG)
- `spatial-tile-bg-512x512.png` (512×512, 24-bit PNG background for the 3D spatialized tile)
- `spatial-tile-fg-512x512.png` (512×512, 32-bit RGBA PNG foreground with VR cat inside the 392×392 safe area)

Store screenshots (5 images at `2560×1440`, 24-bit PNG) live in `store/horizon/assets/screenshots/`.

Store trailer (`store/horizon/assets/trailer-1080p.mp4`, 1920×1080 60 fps H.264 High + 48 kHz stereo AAC, `faststart`) is assembled from live Quest 3 captures by:

```zsh
uv run --with pillow scripts/store/build-trailer.py \
  --clips-dir /path/to/quest-clips \
  --out store/horizon/assets/trailer-1080p.mp4
```

Copy listing metadata from [`listing-en-US.json`](listing-en-US.json) and complete the Data Use Checkup and IARC age rating using [`data-use-checkup.md`](data-use-checkup.md).

## 5. SideQuest listing (optional, 10 minutes)

1. Create a free listing at [sidequestvr.com](https://sidequestvr.com/setup-howto) using the text from `listing-en-US.json` and the `2560×1440` cover image from `store/horizon/assets/`.
2. Point the download URL to the latest GitHub Release `cranvr-client-VERSION.apk` (or link directly to the Meta Horizon Store page once approved).

## 6. Google Play (`cranvr-phone`, optional)

Using your existing Google Play Developer Console account:

1. Create a free app with package ID `dev.cranvr.client.phone` ("cranvr phone").
2. Upload `cranvr-phone-VERSION.aab` from the `cranvr-store-packages` workflow artifact (or build locally with `CRANVR_KEYSTORE=... scripts/build-client.sh --phone --aab`).
3. Use `store/horizon/assets/icon-512x512.png`, `store/play/assets/feature-graphic-1024x500.png`, and privacy policy URL `https://github.com/samoylenkodmitry/cranvr/blob/main/docs/privacy.md`.
