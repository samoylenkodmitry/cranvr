#!/usr/bin/env python3
"""Assembles the 45-60 s 1080p H.264/AAC store trailer video for cranvr.

Run with:
    uv run --with pillow scripts/store/build-trailer.py \
        --clips-dir /path/to/quest-clips \
        --out store/horizon/assets/trailer-1080p.mp4

Requires `ffmpeg` and `ffprobe` on PATH.
"""

from __future__ import annotations

import argparse
import math
import struct
import subprocess
import tempfile
import wave
from pathlib import Path
from PIL import Image, ImageDraw, ImageFilter, ImageFont

ROOT = Path(__file__).resolve().parents[2]
ICON_PATH = ROOT / "assets" / "icon-1024.png"

WIDTH = 1920
HEIGHT = 1080
FPS = 60
XFADE = 0.5

BG_TOP = (10, 17, 30)
BG_BOT = (18, 32, 54)
CYAN = (78, 201, 225)
MINT = (100, 229, 210)
AMBER = (242, 196, 108)
TEXT_MAIN = (244, 250, 255)
TEXT_SUB = (184, 220, 235)

SEGMENTS = [
    (
        "01-stream-cyan.mp4",
        8.0,
        "120 Hz Hardware HEVC Streaming",
        "2-slice low-latency pipeline  •  Foveated encoding  •  Up to 200 Mbps",
        CYAN,
    ),
    (
        "02-headset-cyan.mp4",
        8.0,
        "SGSR Upscaling & Application SpaceWarp",
        "On-headset super resolution  •  60 → 120 Hz frame synthesis cuts Mac load in half",
        MINT,
    ),
    (
        "03-desktop-cyan.mp4",
        8.0,
        "Sharp Mac Displays in VR",
        "Up to 4 HiDPI curved or flat displays  •  Direct hand touch & Touch controllers",
        CYAN,
    ),
    (
        "04-home-amber.mp4",
        8.0,
        "3D Hologram Console & Built-in Capture",
        "Cyan and Amber glass themes  •  Native Quest screenshots & video sync",
        AMBER,
    ),
    (
        "05-connection-cyan.mp4",
        8.0,
        "Private, Local, Free & Open Source",
        "Direct Wi-Fi or USB cable  •  ChaCha20-Poly1305 encrypted  •  No cloud or account",
        MINT,
    ),
]

INTRO_DUR = 5.5
OUTRO_DUR = 6.5


def load_font(size: int, bold: bool = True) -> ImageFont.FreeTypeFont:
    candidates = (
        [
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
            "/System/Library/Fonts/SFNSRounded.ttf",
            "/System/Library/Fonts/HelveticaNeue.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        ]
        if bold
        else [
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/HelveticaNeue.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ]
    )
    for path in candidates:
        if Path(path).exists():
            return ImageFont.truetype(path, size)
    return ImageFont.load_default()


def vertical_gradient(size: tuple[int, int]) -> Image.Image:
    w, h = size
    strip = Image.new("RGB", (1, h))
    px = strip.load()
    for y in range(h):
        t = y / max(h - 1, 1)
        px[0, y] = tuple(round(a + (b - a) * t) for a, b in zip(BG_TOP, BG_BOT))
    return strip.resize((w, h), Image.BILINEAR)


def add_glow(
    base: Image.Image,
    center: tuple[int, int],
    rx: int,
    ry: int,
    color: tuple[int, int, int],
    alpha: int,
) -> None:
    overlay = Image.new("RGBA", base.size, (0, 0, 0, 0))
    draw = ImageDraw.Draw(overlay)
    cx, cy = center
    draw.ellipse((cx - rx, cy - ry, cx + rx, cy + ry), fill=(*color, alpha))
    overlay = overlay.filter(ImageFilter.GaussianBlur(max(rx, ry) // 3))
    base.paste(overlay, (0, 0), overlay)


def draw_backdrop(canvas: Image.Image) -> None:
    w, h = canvas.size
    add_glow(canvas, (int(w * 0.30), int(h * 0.45)), int(w * 0.30), int(h * 0.45), CYAN, 64)
    add_glow(canvas, (int(w * 0.72), int(h * 0.52)), int(w * 0.30), int(h * 0.40), MINT, 40)

    layer = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    draw = ImageDraw.Draw(layer)
    for x in range(0, w, 72):
        draw.line([(x, 0), (x, h)], fill=(78, 201, 225, 13), width=1)
    for y in range(0, h, 72):
        draw.line([(0, y), (w, y)], fill=(78, 201, 225, 13), width=1)
    boxes = [
        (56, 76, 460, 340),
        (w - 460, h - 300, w - 56, h - 68),
    ]
    for box in boxes:
        draw.rounded_rectangle(
            box,
            radius=24,
            fill=(24, 52, 74, 34),
            outline=(78, 201, 225, 62),
            width=3,
        )
    canvas.paste(layer, (0, 0), layer)


def load_cat(icon_path: Path, size: int) -> Image.Image:
    with Image.open(icon_path) as src:
        return src.convert("RGBA").resize((size, size), Image.NEAREST)


def draw_centered_text(
    draw: ImageDraw.ImageDraw,
    text: str,
    font: ImageFont.FreeTypeFont,
    cx: int,
    y: int,
    fill: tuple[int, int, int],
) -> int:
    bbox = draw.textbbox((0, 0), text, font=font)
    tw = bbox[2] - bbox[0]
    th = bbox[3] - bbox[1]
    draw.text((cx - tw // 2 - bbox[0], y - bbox[1]), text, font=font, fill=fill)
    return th


def make_intro_card(icon_path: Path, out: Path) -> None:
    canvas = vertical_gradient((WIDTH, HEIGHT))
    draw_backdrop(canvas)

    cat_size = 336
    cx = WIDTH // 2
    cat_cy = 340
    add_glow(canvas, (cx, cat_cy), int(cat_size * 0.68), int(cat_size * 0.68), CYAN, 86)
    cat = load_cat(icon_path, cat_size)
    canvas.paste(cat, (cx - cat_size // 2, cat_cy - cat_size // 2), cat)

    draw = ImageDraw.Draw(canvas)
    title_font = load_font(124, bold=True)
    sub_font = load_font(44, bold=False)
    tag_font = load_font(30, bold=False)

    y = 548
    y += draw_centered_text(draw, "cranvr", title_font, cx, y, TEXT_MAIN) + 28
    y += draw_centered_text(draw, "Stream VR Games & Mac Displays to Meta Quest", sub_font, cx, y, TEXT_SUB) + 34
    draw_centered_text(
        draw,
        "Apple Silicon Mac  •  Meta Quest 3 / 3S / Pro  •  120 Hz Local Link",
        tag_font,
        cx,
        y,
        MINT,
    )

    canvas.convert("RGB").save(out, format="PNG")


def make_outro_card(icon_path: Path, out: Path) -> None:
    canvas = vertical_gradient((WIDTH, HEIGHT))
    draw_backdrop(canvas)

    cat_size = 240
    cx = WIDTH // 2
    cat_cy = 250
    add_glow(canvas, (cx, cat_cy), int(cat_size * 0.72), int(cat_size * 0.72), MINT, 80)
    cat = load_cat(icon_path, cat_size)
    canvas.paste(cat, (cx - cat_size // 2, cat_cy - cat_size // 2), cat)

    draw = ImageDraw.Draw(canvas)
    title_font = load_font(104, bold=True)
    sub_font = load_font(42, bold=True)
    store_font = load_font(34, bold=False)
    url_font = load_font(32, bold=False)

    y = 418
    y += draw_centered_text(draw, "cranvr", title_font, cx, y, TEXT_MAIN) + 28
    y += draw_centered_text(draw, "Free & Open Source  (Apache-2.0 / MIT)", sub_font, cx, y, MINT) + 46
    y += draw_centered_text(
        draw,
        "Meta Horizon Store  •  SideQuest  •  itch.io  •  Homebrew",
        store_font,
        cx,
        y,
        TEXT_MAIN,
    ) + 44

    url = "github.com/samoylenkodmitry/cranvr"
    ub = draw.textbbox((0, 0), url, font=url_font)
    uw, uh = ub[2] - ub[0], ub[3] - ub[1]
    pad_x, pad_y = 42, 20
    box = (cx - uw // 2 - pad_x, y - pad_y, cx + uw // 2 + pad_x, y + uh + pad_y)
    pill = Image.new("RGBA", (WIDTH, HEIGHT), (0, 0, 0, 0))
    pdraw = ImageDraw.Draw(pill)
    pdraw.rounded_rectangle(box, radius=32, fill=(14, 30, 50, 210), outline=(*CYAN, 190), width=3)
    canvas.paste(pill, (0, 0), pill)
    draw = ImageDraw.Draw(canvas)
    draw.text((cx - uw // 2 - ub[0], y - ub[1]), url, font=url_font, fill=TEXT_SUB)

    canvas.convert("RGB").save(out, format="PNG")


def make_lower_third(out: Path, title: str, subtitle: str, accent: tuple[int, int, int]) -> None:
    overlay = Image.new("RGBA", (WIDTH, HEIGHT), (0, 0, 0, 0))
    draw = ImageDraw.Draw(overlay)

    for i in range(210):
        alpha = int(155 * ((i / 209.0) ** 1.6))
        y = HEIGHT - 210 + i
        draw.line([(0, y), (WIDTH, y)], fill=(6, 12, 22, alpha))

    card_x0, card_y0, card_x1, card_y1 = 76, HEIGHT - 166, WIDTH - 76, HEIGHT - 42
    draw.rounded_rectangle(
        (card_x0, card_y0, card_x1, card_y1),
        radius=20,
        fill=(10, 19, 34, 198),
        outline=(*accent, 185),
        width=3,
    )
    draw.rounded_rectangle(
        (card_x0 + 20, card_y0 + 22, card_x0 + 30, card_y1 - 22),
        radius=5,
        fill=(*accent, 255),
    )

    title_font = load_font(38, bold=True)
    sub_font = load_font(25, bold=False)
    badge_font = load_font(24, bold=True)

    draw.text((card_x0 + 52, card_y0 + 20), title, font=title_font, fill=(*TEXT_MAIN, 255))
    draw.text((card_x0 + 52, card_y0 + 72), subtitle, font=sub_font, fill=(*TEXT_SUB, 240))

    brand = "cranvr"
    bb = draw.textbbox((0, 0), brand, font=badge_font)
    bw, bh = bb[2] - bb[0], bb[3] - bb[1]
    bx1 = WIDTH - 56
    bx0 = bx1 - bw - 48
    by0 = 40
    by1 = by0 + bh + 24
    draw.rounded_rectangle(
        (bx0, by0, bx1, by1),
        radius=18,
        fill=(10, 19, 34, 165),
        outline=(*CYAN, 150),
        width=2,
    )
    draw.text((bx0 + 24 - bb[0], by0 + 12 - bb[1]), brand, font=badge_font, fill=(*TEXT_MAIN, 235))

    overlay.save(out, format="PNG")


def synthesize_soundtrack(out_wav: Path, duration: float) -> None:
    """Generates a warm, royalty-free ambient electronic bed in stereo 48 kHz PCM."""
    sr = 48000
    n_frames = int(duration * sr)

    chords = [
        [130.81, 196.00, 233.08, 293.66, 311.13],
        [103.83, 155.56, 207.65, 246.94, 311.13],
        [87.31, 174.61, 207.65, 261.63, 311.13],
        [98.00, 146.83, 196.00, 261.63, 293.66],
    ]
    arp_notes = [523.25, 622.25, 587.33, 466.16, 523.25, 783.99, 622.25, 587.33]

    buf = bytearray(n_frames * 4)
    two_pi = 2.0 * math.pi
    chord_len = 4.0

    for i in range(n_frames):
        t = i / sr
        chord_pos = t / chord_len
        idx = int(chord_pos) % len(chords)
        nxt = (idx + 1) % len(chords)
        frac = chord_pos - math.floor(chord_pos)
        blend = max(0.0, (frac - 0.82) / 0.18)
        blend = blend * blend * (3.0 - 2.0 * blend)

        pad_l = 0.0
        pad_r = 0.0
        for voice, (f0, f1) in enumerate(zip(chords[idx], chords[nxt])):
            w = 0.24 if voice == 0 else 0.14
            detune = 1.0 + (0.0022 if voice % 2 == 0 else -0.0022)
            s0_l = math.sin(two_pi * f0 * t) + 0.18 * math.sin(two_pi * f0 * 2.0 * t)
            s0_r = math.sin(two_pi * f0 * detune * t + 0.4) + 0.18 * math.sin(two_pi * f0 * 2.0 * detune * t)
            s1_l = math.sin(two_pi * f1 * t) + 0.18 * math.sin(two_pi * f1 * 2.0 * t)
            s1_r = math.sin(two_pi * f1 * detune * t + 0.4) + 0.18 * math.sin(two_pi * f1 * 2.0 * detune * t)
            pad_l += w * ((1.0 - blend) * s0_l + blend * s1_l)
            pad_r += w * ((1.0 - blend) * s0_r + blend * s1_r)

        step = t * 2.0
        step_i = int(step)
        step_f = step - step_i
        env = math.exp(-step_f * 5.2) * (1.0 - math.exp(-step_f * 80.0))
        af = arp_notes[step_i % len(arp_notes)]
        bell = 0.085 * env * math.sin(two_pi * af * t)
        pan = 0.5 + 0.32 * math.sin(step_i * 1.1)

        beat_f = (t * 2.0) % 1.0
        pulse = 0.86 + 0.14 * math.cos(two_pi * beat_f)

        fade_in = min(1.0, t / 1.5)
        fade_out = min(1.0, max(0.0, (duration - t) / 2.5))
        master = 0.42 * fade_in * fade_out

        left = max(-0.95, min(0.95, master * (pad_l * pulse + bell * (1.0 - pan))))
        right = max(-0.95, min(0.95, master * (pad_r * pulse + bell * pan)))
        struct.pack_into("<hh", buf, i * 4, int(left * 32767), int(right * 32767))

    with wave.open(str(out_wav), "wb") as wf:
        wf.setnchannels(2)
        wf.setsampwidth(2)
        wf.setframerate(sr)
        wf.writeframes(buf)


def run(cmd: list[str]) -> None:
    subprocess.run(cmd, check=True)


def probe_duration(path: Path) -> float:
    out = subprocess.check_output(
        [
            "ffprobe",
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            str(path),
        ],
        text=True,
    ).strip()
    return float(out)


def build_trailer(
    clips_dir: Path,
    out_mp4: Path,
    icon_path: Path,
    clip_skip_s: float,
    crf: int,
) -> None:
    out_mp4.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="cranvr-trailer-build-") as td:
        work = Path(td)
        intro_png = work / "intro.png"
        outro_png = work / "outro.png"
        make_intro_card(icon_path, intro_png)
        make_outro_card(icon_path, outro_png)

        part_files: list[tuple[Path, float]] = []

        intro_mp4 = work / "part_00_intro.mp4"
        intro_frames = round(INTRO_DUR * FPS)
        run([
            "ffmpeg", "-y", "-v", "error",
            "-i", str(intro_png),
            "-vf", (
                f"scale=2048:1152,zoompan=z='1+0.04*on/{intro_frames}':"
                f"x='iw/2-(iw/zoom/2)':y='ih/2-(ih/zoom/2)':d={intro_frames}:s={WIDTH}x{HEIGHT}:fps={FPS},"
                f"fade=t=in:st=0:d=0.6,setpts=PTS-STARTPTS,format=yuv420p"
            ),
            "-c:v", "libx264", "-preset", "medium", "-crf", "16",
            "-r", str(FPS), "-pix_fmt", "yuv420p", "-t", f"{INTRO_DUR:.3f}", str(intro_mp4),
        ])
        part_files.append((intro_mp4, probe_duration(intro_mp4)))

        for idx, (filename, dur, title, subtitle, accent) in enumerate(SEGMENTS, start=1):
            src = clips_dir / filename
            if not src.exists():
                raise FileNotFoundError(f"Missing live capture clip: {src}")
            ov_png = work / f"overlay_{idx:02d}.png"
            make_lower_third(ov_png, title, subtitle, accent)
            part_mp4 = work / f"part_{idx:02d}.mp4"
            vf = (
                f"[0:v]scale={WIDTH}:{HEIGHT}:force_original_aspect_ratio=increase,"
                f"crop={WIDTH}:{HEIGHT},fps={FPS},setpts=PTS-STARTPTS[base];"
                f"[1:v]format=rgba,fade=t=in:st=0.4:d=0.4:alpha=1,"
                f"fade=t=out:st={dur - 0.7:.2f}:d=0.4:alpha=1[ov];"
                f"[base][ov]overlay=0:0:shortest=1,format=yuv420p[v]"
            )
            run([
                "ffmpeg", "-y", "-v", "error",
                "-ss", f"{clip_skip_s:.2f}", "-t", f"{dur:.2f}", "-i", str(src),
                "-framerate", str(FPS), "-loop", "1", "-t", f"{dur:.2f}", "-i", str(ov_png),
                "-filter_complex", vf,
                "-map", "[v]", "-an",
                "-c:v", "libx264", "-preset", "medium", "-crf", "16",
                "-r", str(FPS), "-pix_fmt", "yuv420p", "-t", f"{dur:.3f}", str(part_mp4),
            ])
            part_files.append((part_mp4, probe_duration(part_mp4)))

        outro_mp4 = work / "part_99_outro.mp4"
        outro_frames = round(OUTRO_DUR * FPS)
        run([
            "ffmpeg", "-y", "-v", "error",
            "-i", str(outro_png),
            "-vf", (
                f"scale=2048:1152,zoompan=z='1.04-0.04*on/{outro_frames}':"
                f"x='iw/2-(iw/zoom/2)':y='ih/2-(ih/zoom/2)':d={outro_frames}:s={WIDTH}x{HEIGHT}:fps={FPS},"
                f"fade=t=out:st={OUTRO_DUR - 1.0:.2f}:d=1.0,setpts=PTS-STARTPTS,format=yuv420p"
            ),
            "-c:v", "libx264", "-preset", "medium", "-crf", "16",
            "-r", str(FPS), "-pix_fmt", "yuv420p", "-t", f"{OUTRO_DUR:.3f}", str(outro_mp4),
        ])
        part_files.append((outro_mp4, probe_duration(outro_mp4)))

        total_dur = sum(d for _, d in part_files) - XFADE * (len(part_files) - 1)
        audio_wav = work / "soundtrack.wav"
        synthesize_soundtrack(audio_wav, total_dur)

        inputs: list[str] = []
        for path, _ in part_files:
            inputs.extend(["-i", str(path)])
        inputs.extend(["-i", str(audio_wav)])
        audio_idx = len(part_files)

        fc_parts: list[str] = []
        offset = part_files[0][1] - XFADE
        prev = "[0:v]"
        for i in range(1, len(part_files)):
            nxt = f"[{i}:v]"
            out_label = "[vout]" if i == len(part_files) - 1 else f"[vx{i}]"
            fc_parts.append(
                f"{prev}{nxt}xfade=transition=fade:duration={XFADE:.3f}:offset={offset:.3f}{out_label}"
            )
            prev = out_label
            offset += part_files[i][1] - XFADE

        run([
            "ffmpeg", "-y", "-v", "error",
            *inputs,
            "-filter_complex", ";".join(fc_parts),
            "-map", "[vout]", "-map", f"{audio_idx}:a",
            "-c:v", "libx264", "-profile:v", "high", "-level:v", "4.2",
            "-preset", "slow", "-crf", str(crf), "-maxrate", "12M", "-bufsize", "24M",
            "-pix_fmt", "yuv420p", "-r", str(FPS),
            "-c:a", "aac", "-b:a", "192k", "-ar", "48000", "-ac", "2",
            "-movflags", "+faststart",
            "-t", f"{total_dur:.3f}",
            str(out_mp4),
        ])

        final_dur = probe_duration(out_mp4)
        size_mb = out_mp4.stat().st_size / (1024 * 1024)
        print(f"Built trailer: {out_mp4} ({size_mb:.2f} MB, {final_dur:.2f}s)")


def main() -> None:
    parser = argparse.ArgumentParser(description="Build cranvr 1080p store trailer MP4.")
    parser.add_argument("--clips-dir", type=Path, required=True, help="Directory with live Quest 3 capture MP4s")
    parser.add_argument(
        "--out",
        type=Path,
        default=ROOT / "store" / "horizon" / "assets" / "trailer-1080p.mp4",
        help="Output MP4 path",
    )
    parser.add_argument("--icon", type=Path, default=ICON_PATH, help="Path to icon-1024.png")
    parser.add_argument("--skip", type=float, default=1.0, help="Seconds to trim from the start of each raw clip")
    parser.add_argument("--crf", type=int, default=20, help="x264 CRF quality (lower = higher bitrate)")
    args = parser.parse_args()
    build_trailer(args.clips_dir, args.out, args.icon, args.skip, args.crf)


if __name__ == "__main__":
    main()
