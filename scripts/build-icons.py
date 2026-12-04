#!/usr/bin/env python3
"""Generate crisp macOS and Android launcher icons from assets/icon-1024.png using stdlib only."""

from __future__ import annotations

import math
import os
import struct
import sys
import zlib
from pathlib import Path

BG_TOP = (18, 30, 50)
BG_BOT = (11, 18, 32)
RIM_COLOR = (74, 208, 235)


def read_png_rgba(path: Path) -> tuple[int, int, bytearray]:
    data = path.read_bytes()
    assert data[:8] == b"\x89PNG\r\n\x1a\n", "not a PNG"
    pos = 8
    idat = bytearray()
    w = h = bit_depth = color_type = 0
    while pos < len(data):
        ln, kind = struct.unpack(">I4s", data[pos : pos + 8])
        chunk = data[pos + 8 : pos + 8 + ln]
        pos += 12 + ln
        if kind == b"IHDR":
            w, h, bit_depth, color_type, _, _, _ = struct.unpack(">IIBBBBB", chunk)
        elif kind == b"IDAT":
            idat.extend(chunk)
    assert bit_depth == 8 and color_type == 6, f"expected 8-bit RGBA, got depth={bit_depth} type={color_type}"
    raw = zlib.decompress(bytes(idat))
    bpp = 4
    stride = w * bpp
    out = bytearray(w * h * bpp)
    idx = 0
    for y in range(h):
        filt = raw[idx]
        idx += 1
        row_start = y * stride
        prev_start = (y - 1) * stride
        for x in range(stride):
            v = raw[idx]
            idx += 1
            a = out[row_start + x - bpp] if x >= bpp else 0
            b = out[prev_start + x] if y > 0 else 0
            c = out[prev_start + x - bpp] if (x >= bpp and y > 0) else 0
            if filt == 0:
                val = v
            elif filt == 1:
                val = (v + a) & 0xFF
            elif filt == 2:
                val = (v + b) & 0xFF
            elif filt == 3:
                val = (v + ((a + b) >> 1)) & 0xFF
            elif filt == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                val = (v + pr) & 0xFF
            else:
                raise ValueError(f"unsupported PNG filter {filt}")
            out[row_start + x] = val
    return w, h, out


def write_png_rgba(path: Path, w: int, h: int, rgba: bytes | bytearray) -> None:
    def chunk(kind: bytes, payload: bytes) -> bytes:
        crc = zlib.crc32(kind + payload) & 0xFFFFFFFF
        return struct.pack(">I", len(payload)) + kind + payload + struct.pack(">I", crc)

    raw = bytearray((w * 4 + 1) * h)
    stride = w * 4
    for y in range(h):
        raw[y * (stride + 1)] = 0
        raw[y * (stride + 1) + 1 : (y + 1) * (stride + 1)] = rgba[y * stride : (y + 1) * stride]
    ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw), level=9)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b""))


def sample_box(src: bytearray, sw: int, sh: int, x0: float, y0: float, x1: float, y1: float) -> tuple[int, int, int, int]:
    ix0 = max(0, int(math.floor(x0)))
    iy0 = max(0, int(math.floor(y0)))
    ix1 = min(sw, int(math.ceil(x1)))
    iy1 = min(sh, int(math.ceil(y1)))
    if ix1 <= ix0 or iy1 <= iy0:
        return (0, 0, 0, 0)
    r = g = b = a = wsum = 0.0
    for y in range(iy0, iy1):
        wy = min(y + 1.0, y1) - max(float(y), y0)
        row = y * sw * 4
        for x in range(ix0, ix1):
            wx = min(x + 1.0, x1) - max(float(x), x0)
            wt = wx * wy
            p = row + x * 4
            pa = src[p + 3] / 255.0
            r += src[p] * pa * wt
            g += src[p + 1] * pa * wt
            b += src[p + 2] * pa * wt
            a += pa * wt
            wsum += wt
    if wsum <= 0.0 or a <= 1e-6:
        return (0, 0, 0, 0)
    return (
        min(255, int(round(r / a))),
        min(255, int(round(g / a))),
        min(255, int(round(b / a))),
        min(255, int(round((a / wsum) * 255.0))),
    )


def blend_over(dst: tuple[int, int, int, int], fg: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
    fa = fg[3] / 255.0
    if fa <= 0.0:
        return dst
    if fa >= 1.0:
        return fg
    da = dst[3] / 255.0
    oa = fa + da * (1.0 - fa)
    if oa <= 1e-6:
        return (0, 0, 0, 0)
    r = (fg[0] * fa + dst[0] * da * (1.0 - fa)) / oa
    g = (fg[1] * fa + dst[1] * da * (1.0 - fa)) / oa
    b = (fg[2] * fa + dst[2] * da * (1.0 - fa)) / oa
    return (min(255, int(round(r))), min(255, int(round(g))), min(255, int(round(b))), min(255, int(round(oa * 255.0))))


def squircle_alpha(px: float, py: float, cx: float, cy: float, half: float, radius: float) -> float:
    # Smooth signed distance to a rounded square with 1 px anti-aliasing.
    dx = abs(px - cx) - (half - radius)
    dy = abs(py - cy) - (half - radius)
    dist = math.hypot(max(dx, 0.0), max(dy, 0.0)) + min(max(dx, dy), 0.0) - radius
    return max(0.0, min(1.0, 0.5 - dist))


def render_framed(src: bytearray, sw: int, sh: int, size: int, margin_frac: float, art_frac: float, rounded: bool) -> bytearray:
    out = bytearray(size * size * 4)
    cx = cy = size * 0.5
    half = size * (0.5 - margin_frac)
    radius = half * 0.44 if rounded else 0.0
    art_size = size * art_frac
    art_x0 = (size - art_size) * 0.5
    art_y0 = (size - art_size) * 0.5
    rim_w = max(1.0, size * 0.012)
    for y in range(size):
        t = y / max(1, size - 1)
        br = int(round(BG_TOP[0] * (1.0 - t) + BG_BOT[0] * t))
        bg = int(round(BG_TOP[1] * (1.0 - t) + BG_BOT[1] * t))
        bb = int(round(BG_TOP[2] * (1.0 - t) + BG_BOT[2] * t))
        row = y * size * 4
        for x in range(size):
            px, py = x + 0.5, y + 0.5
            if rounded:
                ba = squircle_alpha(px, py, cx, cy, half, radius)
                if ba <= 0.0:
                    continue
                inner_a = squircle_alpha(px, py, cx, cy, half - rim_w, max(0.0, radius - rim_w))
                rim = max(0.0, ba - inner_a) * 0.35
                cr = min(255, int(round(br * (1.0 - rim) + RIM_COLOR[0] * rim)))
                cg = min(255, int(round(bg * (1.0 - rim) + RIM_COLOR[1] * rim)))
                cb = min(255, int(round(bb * (1.0 - rim) + RIM_COLOR[2] * rim)))
                pixel = (cr, cg, cb, int(round(ba * 255.0)))
            else:
                pixel = (br, bg, bb, 255)
            # Sample art
            if art_x0 <= px <= art_x0 + art_size and art_y0 <= py <= art_y0 + art_size:
                sx0 = ((x - art_x0) / art_size) * sw
                sy0 = ((y - art_y0) / art_size) * sh
                sx1 = ((x + 1.0 - art_x0) / art_size) * sw
                sy1 = ((y + 1.0 - art_y0) / art_size) * sh
                fg = sample_box(src, sw, sh, sx0, sy0, sx1, sy1)
                if rounded and pixel[3] < 255:
                    fg = (fg[0], fg[1], fg[2], int(round(fg[3] * (pixel[3] / 255.0))))
                pixel = blend_over(pixel, fg)
            p = row + x * 4
            out[p : p + 4] = bytes(pixel)
    return out


def render_transparent_padded(src: bytearray, sw: int, sh: int, size: int, art_frac: float) -> bytearray:
    out = bytearray(size * size * 4)
    art_size = size * art_frac
    art_x0 = (size - art_size) * 0.5
    art_y0 = (size - art_size) * 0.5
    for y in range(size):
        row = y * size * 4
        for x in range(size):
            px, py = x + 0.5, y + 0.5
            if art_x0 <= px <= art_x0 + art_size and art_y0 <= py <= art_y0 + art_size:
                sx0 = ((x - art_x0) / art_size) * sw
                sy0 = ((y - art_y0) / art_size) * sh
                sx1 = ((x + 1.0 - art_x0) / art_size) * sw
                sy1 = ((y + 1.0 - art_y0) / art_size) * sh
                pixel = sample_box(src, sw, sh, sx0, sy0, sx1, sy1)
                p = row + x * 4
                out[p : p + 4] = bytes(pixel)
    return out


def render_background(size: int) -> bytearray:
    out = bytearray(size * size * 4)
    for y in range(size):
        t = y / max(1, size - 1)
        br = int(round(BG_TOP[0] * (1.0 - t) + BG_BOT[0] * t))
        bg = int(round(BG_TOP[1] * (1.0 - t) + BG_BOT[1] * t))
        bb = int(round(BG_TOP[2] * (1.0 - t) + BG_BOT[2] * t))
        row_bytes = bytes((br, bg, bb, 255)) * size
        out[y * size * 4 : (y + 1) * size * 4] = row_bytes
    return out


def main() -> int:
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parent.parent
    src_path = root / "assets" / "icon-1024.png"
    sw, sh, src = read_png_rgba(src_path)

    # 1. macOS 1024x1024 HIG squircle master icon (100px margin around 824px squircle)
    mac_1024 = render_framed(src, sw, sh, 1024, margin_frac=100.0 / 1024.0, art_frac=0.68, rounded=True)
    write_png_rgba(root / "assets" / "icon-macos-1024.png", 1024, 1024, mac_1024)

    # 2. Android adaptive background (full-bleed navy gradient drawable) and density-bucketed foregrounds
    #    (108dp per bucket, cat centered inside the 60% safe zone)
    res = root / "client" / "android" / "app" / "src" / "main" / "res"
    write_png_rgba(res / "drawable-nodpi" / "ic_launcher_background.png", 432, 432, render_background(432))
    for bucket, px in [("mdpi", 108), ("hdpi", 162), ("xhdpi", 216), ("xxhdpi", 324), ("xxxhdpi", 432)]:
        fg = render_transparent_padded(src, sw, sh, px, art_frac=0.60)
        write_png_rgba(res / f"mipmap-{bucket}" / "ic_launcher_foreground.png", px, px, fg)

    # 3. Android legacy mipmap launcher icons (full bleed dark backdrop for Quest & older launchers)
    for bucket, px in [("mdpi", 48), ("hdpi", 72), ("xhdpi", 96), ("xxhdpi", 144), ("xxxhdpi", 192)]:
        icon = render_framed(src, sw, sh, px, margin_frac=0.0, art_frac=0.78, rounded=False)
        write_png_rgba(res / f"mipmap-{bucket}" / "ic_launcher.png", px, px, icon)

    print("Generated macOS and Android icons from", src_path)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
