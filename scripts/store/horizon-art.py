#!/usr/bin/env python3
"""Generates Meta Horizon Store, SideQuest, and Google Play artwork for cranvr.

Run with:
    uv run --with pillow scripts/store/horizon-art.py

Outputs exact-dimension 24-bit RGB PNGs (and a 32-bit transparent PNG logo) under
store/horizon/assets/ and store/play/assets/, keeping logo and title text inside
Meta's safe zones (clear of top 20% and bottom 30% UI overlays).
"""

from pathlib import Path
from PIL import Image, ImageDraw, ImageFilter, ImageFont

ROOT = Path(__file__).resolve().parents[2]
ICON_PATH = ROOT / "assets" / "icon-1024.png"
HORIZON_OUT = ROOT / "store" / "horizon" / "assets"
PLAY_OUT = ROOT / "store" / "play" / "assets"

BG_TOP = (10, 17, 30)
BG_BOT = (18, 32, 54)
CYAN = (78, 201, 225)
MINT = (100, 229, 210)
TEAL_BORDER = (42, 128, 152)
TEXT_MAIN = (244, 250, 255)
TEXT_SUB = (176, 214, 228)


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


def add_glow(base: Image.Image, center: tuple[int, int], rx: int, ry: int, color: tuple[int, int, int], alpha: int) -> None:
    overlay = Image.new("RGBA", base.size, (0, 0, 0, 0))
    draw = ImageDraw.Draw(overlay)
    cx, cy = center
    draw.ellipse((cx - rx, cy - ry, cx + rx, cy + ry), fill=(*color, alpha))
    blur = max(rx, ry) // 3
    overlay = overlay.filter(ImageFilter.GaussianBlur(blur))
    base.paste(overlay, (0, 0), overlay)


def draw_spatial_backdrop(canvas: Image.Image) -> None:
    w, h = canvas.size
    add_glow(canvas, (int(w * 0.32), int(h * 0.44)), int(w * 0.28), int(h * 0.42), CYAN, 58)
    add_glow(canvas, (int(w * 0.72), int(h * 0.50)), int(w * 0.30), int(h * 0.36), MINT, 34)

    # Subtle floating holographic display frames behind the main lockup
    layer = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    draw = ImageDraw.Draw(layer)
    grid_step = max(48, min(w, h) // 14)
    for x in range(0, w, grid_step):
        draw.line([(x, 0), (x, h)], fill=(78, 201, 225, 11), width=1)
    for y in range(0, h, grid_step):
        draw.line([(0, y), (w, y)], fill=(78, 201, 225, 11), width=1)

    # Two subtle floating 16:10 Mac display silhouettes near opposite corners
    pad_w = max(2, min(w, h) // 260)
    r = max(12, min(w, h) // 44)
    pw = int(min(w, h) * 0.34)
    ph = int(pw * 10 / 16)
    panels = [
        (int(w * 0.04), int(h * 0.12), int(w * 0.04) + pw, int(h * 0.12) + ph),
        (int(w * 0.96) - pw, int(h * 0.88) - ph, int(w * 0.96), int(h * 0.88)),
    ]
    for box in panels:
        draw.rounded_rectangle(box, radius=r, fill=(24, 52, 74, 34), outline=(78, 201, 225, 56), width=pad_w)
    canvas.paste(layer, (0, 0), layer)


def load_cat(size: int) -> Image.Image:
    with Image.open(ICON_PATH) as src:
        rgba = src.convert("RGBA")
        return rgba.resize((size, size), Image.NEAREST)


def paste_cat_with_glow(canvas: Image.Image, cat_size: int, center: tuple[int, int]) -> None:
    add_glow(canvas, center, int(cat_size * 0.62), int(cat_size * 0.62), CYAN, 75)
    cat = load_cat(cat_size)
    x = center[0] - cat_size // 2
    y = center[1] - cat_size // 2
    canvas.paste(cat, (x, y), cat)


def draw_centered_text(draw: ImageDraw.ImageDraw, text: str, font: ImageFont.FreeTypeFont, cx: int, y: int, fill: tuple[int, int, int]) -> int:
    bbox = draw.textbbox((0, 0), text, font=font)
    tw = bbox[2] - bbox[0]
    th = bbox[3] - bbox[1]
    draw.text((cx - tw // 2 - bbox[0], y - bbox[1]), text, font=font, fill=fill)
    return th


def make_wide(size: tuple[int, int], out: Path, compact: bool = False) -> None:
    """Landscape / Hero / VR Landscape / Play Feature layouts within Meta safe zones."""
    w, h = size
    canvas = vertical_gradient(size)
    draw_spatial_backdrop(canvas)

    # Keep all critical content inside vertical band [22%, 68%] for Meta safe zone compliance
    safe_top = int(h * (0.16 if compact else 0.22))
    safe_bot = int(h * (0.84 if compact else 0.69))
    safe_h = safe_bot - safe_top
    mid_y = (safe_top + safe_bot) // 2

    cat_size = min(int(safe_h * 0.96), int(w * 0.24))
    title_size = max(44, int(cat_size * 0.44))
    sub_size = max(20, int(title_size * 0.34))
    title_font = load_font(title_size, bold=True)
    sub_font = load_font(sub_size, bold=False)

    draw = ImageDraw.Draw(canvas)
    tb = draw.textbbox((0, 0), "cranvr", font=title_font)
    sb = draw.textbbox((0, 0), "Mac VR & Displays", font=sub_font)
    text_w = max(tb[2] - tb[0], sb[2] - sb[0])
    gap = int(cat_size * 0.16)
    group_w = cat_size + gap + text_w
    left_x = (w - group_w) // 2

    cat_cx = left_x + cat_size // 2
    paste_cat_with_glow(canvas, cat_size, (cat_cx, mid_y))

    text_x = left_x + cat_size + gap
    title_h = tb[3] - tb[1]
    sub_h = sb[3] - sb[1]
    line_gap = max(10, int(title_h * 0.24))
    block_h = title_h + line_gap + sub_h
    ty = mid_y - block_h // 2

    draw = ImageDraw.Draw(canvas)
    draw.text((text_x - tb[0], ty - tb[1]), "cranvr", font=title_font, fill=TEXT_MAIN)
    draw.text((text_x - sb[0], ty + title_h + line_gap - sb[1]), "Mac VR & Displays", font=sub_font, fill=TEXT_SUB)

    canvas.convert("RGB").save(out, format="PNG", optimize=True)


def make_vertical_or_square(size: tuple[int, int], out: Path) -> None:
    """Square (1440x1440) and Portrait (1008x1440) covers inside Meta safe zones."""
    w, h = size
    canvas = vertical_gradient(size)
    draw_spatial_backdrop(canvas)

    # Critical lockup stays inside vertical [20%, 70%] safe area
    safe_top = int(h * 0.20)
    safe_bot = int(h * 0.70)
    safe_h = safe_bot - safe_top

    cat_size = min(int(w * 0.44), int(safe_h * 0.62))
    title_size = max(72, int(min(w, h) * 0.11))
    sub_size = max(28, int(title_size * 0.34))
    title_font = load_font(title_size, bold=True)
    sub_font = load_font(sub_size, bold=False)

    draw = ImageDraw.Draw(canvas)
    tb = draw.textbbox((0, 0), "cranvr", font=title_font)
    sb = draw.textbbox((0, 0), "Mac VR & Displays", font=sub_font)
    title_h = tb[3] - tb[1]
    sub_h = sb[3] - sb[1]
    gap1 = int(safe_h * 0.05)
    gap2 = int(title_h * 0.25)
    total_h = cat_size + gap1 + title_h + gap2 + sub_h
    top_y = safe_top + (safe_h - total_h) // 2

    cx = w // 2
    paste_cat_with_glow(canvas, cat_size, (cx, top_y + cat_size // 2))
    draw = ImageDraw.Draw(canvas)
    ty = top_y + cat_size + gap1
    draw_centered_text(draw, "cranvr", title_font, cx, ty, TEXT_MAIN)
    draw_centered_text(draw, "Mac VR & Displays", sub_font, cx, ty + title_h + gap2, TEXT_SUB)

    canvas.convert("RGB").save(out, format="PNG", optimize=True)


def make_icon_512(out: Path) -> None:
    canvas = Image.new("RGB", (512, 512), (17, 27, 43))
    add_glow(canvas, (256, 256), 210, 210, CYAN, 55)
    cat = load_cat(396)
    canvas.paste(cat, (58, 58), cat)
    canvas.save(out, format="PNG", optimize=True)


def make_spatial_tile_bg(out: Path) -> None:
    canvas = vertical_gradient((512, 512))
    add_glow(canvas, (256, 256), 220, 220, CYAN, 72)
    add_glow(canvas, (256, 320), 180, 140, MINT, 32)
    canvas.convert("RGB").save(out, format="PNG", optimize=True)


def make_spatial_tile_fg(out: Path) -> None:
    # Meta Spatialized tile foreground: 512x512 transparent PNG with 392x392 safe area (60px margin).
    canvas = Image.new("RGBA", (512, 512), (0, 0, 0, 0))
    cat_size = 376
    cat = load_cat(cat_size)
    offset = (512 - cat_size) // 2
    canvas.paste(cat, (offset, offset), cat)
    canvas.save(out, format="PNG", optimize=True)


def make_transparent_logo(out: Path) -> None:
    w, h = 1440, 480
    canvas = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    cat_size = 360
    title_font = load_font(196, bold=True)
    draw = ImageDraw.Draw(canvas)
    tb = draw.textbbox((0, 0), "cranvr", font=title_font)
    tw = tb[2] - tb[0]
    th = tb[3] - tb[1]
    gap = 56
    group_w = cat_size + gap + tw
    left_x = (w - group_w) // 2
    cat = load_cat(cat_size)
    canvas.paste(cat, (left_x, (h - cat_size) // 2), cat)
    draw.text(
        (left_x + cat_size + gap - tb[0], (h - th) // 2 - tb[1]),
        "cranvr",
        font=title_font,
        fill=(*TEXT_MAIN, 255),
        stroke_width=10,
        stroke_fill=(11, 20, 34, 255),
    )
    canvas.save(out, format="PNG", optimize=True)


def verify(path: Path, expected_size: tuple[int, int], expected_mode: str) -> None:
    with Image.open(path) as img:
        assert img.size == expected_size, f"{path.name}: got {img.size}, expected {expected_size}"
        assert img.mode == expected_mode, f"{path.name}: got {img.mode}, expected {expected_mode}"
    print(f"OK {path.relative_to(ROOT)} ({expected_size[0]}x{expected_size[1]} {expected_mode})")


def main() -> None:
    HORIZON_OUT.mkdir(parents=True, exist_ok=True)
    PLAY_OUT.mkdir(parents=True, exist_ok=True)

    specs = [
        (HORIZON_OUT / "cover-landscape-2560x1440.png", (2560, 1440), "RGB", lambda p, s: make_wide(s, p, compact=False)),
        (HORIZON_OUT / "cover-square-1440x1440.png", (1440, 1440), "RGB", lambda p, s: make_vertical_or_square(s, p)),
        (HORIZON_OUT / "cover-portrait-1008x1440.png", (1008, 1440), "RGB", lambda p, s: make_vertical_or_square(s, p)),
        (HORIZON_OUT / "hero-3000x900.png", (3000, 900), "RGB", lambda p, s: make_wide(s, p, compact=True)),
        (HORIZON_OUT / "vr-landscape-1080x360.png", (1080, 360), "RGB", lambda p, s: make_wide(s, p, compact=True)),
        (HORIZON_OUT / "icon-512x512.png", (512, 512), "RGB", lambda p, _: make_icon_512(p)),
        (HORIZON_OUT / "spatial-tile-bg-512x512.png", (512, 512), "RGB", lambda p, _: make_spatial_tile_bg(p)),
        (HORIZON_OUT / "spatial-tile-fg-512x512.png", (512, 512), "RGBA", lambda p, _: make_spatial_tile_fg(p)),
        (HORIZON_OUT / "logo-transparent-1440x480.png", (1440, 480), "RGBA", lambda p, _: make_transparent_logo(p)),
        (PLAY_OUT / "feature-graphic-1024x500.png", (1024, 500), "RGB", lambda p, s: make_wide(s, p, compact=True)),
    ]
    for path, size, mode, builder in specs:
        builder(path, size)
        verify(path, size, mode)


if __name__ == "__main__":
    main()
