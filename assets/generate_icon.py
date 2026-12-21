#!/usr/bin/env python3
"""Generate assets/icon.png (256x256) and assets/eithne.ico from scratch.

The icon recreates the reference artwork with only the stdlib: a black
rounded-square (squircle) tile with a subtle top sheen, an inset pill, and a
grey ">_" prompt glyph inside the pill. Rendering is supersampled 4x and
scanline-based (painter's algorithm, per subpixel), so edges come out smooth
without any imaging library.

Run:  py assets/generate_icon.py
"""

import math
import struct
import zlib
from pathlib import Path

SIZE = 256          # final icon size (px)
SS = 4              # supersampling factor
SUB = SIZE * SS     # render size

# Shapes in final-image coordinates: (x0, y0, x1, y1, corner radius)
OUTER = (6.0, 6.0, 250.0, 250.0, 52.0)
INNER = (8.5, 8.5, 247.5, 247.5, 50.0)
PILL_EDGE = (34.0, 116.0, 222.0, 198.0, 41.0)
PILL = (36.5, 118.5, 219.5, 195.5, 38.5)
CHEVRON = [(62.0, 126.0), (118.0, 157.0), (62.0, 188.0),
           (62.0, 169.0), (95.0, 157.0), (62.0, 145.0)]
UNDER = (132.0, 175.0, 193.0, 189.0, 7.0)


def lerp(a, b, t):
    return a + (b - a) * t


def grad(c_top, c_bot, t):
    return tuple(lerp(c_top[i], c_bot[i], t) for i in range(3))


def rr_interval(y, rect):
    """(x_lo, x_hi) of a rounded rect at scanline y, or None."""
    x0, y0, x1, y1, r = rect
    if y < y0 or y > y1:
        return None
    if y0 + r <= y <= y1 - r:
        return (x0, x1)
    cy = y0 + r if y < y0 + r else y1 - r
    dy = y - cy
    dx = math.sqrt(max(0.0, r * r - dy * dy))
    return (x0 + r - dx, x1 - r + dx)


def poly_intervals(y, pts):
    """Even-odd scanline spans of a polygon at height y."""
    xs = []
    n = len(pts)
    for i in range(n):
        x_a, y_a = pts[i]
        x_b, y_b = pts[(i + 1) % n]
        if y_a == y_b:
            continue
        if min(y_a, y_b) <= y < max(y_a, y_b):
            xs.append(x_a + (y - y_a) * (x_b - x_a) / (y_b - y_a))
    xs.sort()
    return [(xs[i], xs[i + 1]) for i in range(0, len(xs) - 1, 2)]


def render():
    """Return PNG scanlines (RGBA8) of the icon."""
    acc = [[0.0] * (SIZE * 4) for _ in range(SIZE)]
    cov = [[0] * SIZE for _ in range(SIZE)]

    for sy in range(SUB):
        y = (sy + 0.5) / SS
        oy = sy // SS
        t = y / SIZE
        inner_c = grad((0x3B, 0x3E, 0x47), (0x15, 0x16, 0x1A), t)
        if y < 22.0:  # top sheen on the tile
            inner_c = grad(inner_c, (0x52, 0x56, 0x61), (22.0 - y) / 22.0 * 0.45)
        pill_c = grad((0x07, 0x07, 0x09), (0x12, 0x13, 0x17), (y - 116.0) / 82.0)
        if y < 134.0:  # inner shadow at the top of the pill
            pill_c = grad(pill_c, (0, 0, 0), (134.0 - y) / 18.0 * 0.5)
        glyph_t = min(1.0, max(0.0, (y - 126.0) / 63.0))
        glyph_c = grad((0x9A, 0x9D, 0xA6), (0x6E, 0x71, 0x77), glyph_t)

        # Span list back-to-front; later spans paint over earlier ones.
        layers = []
        iv = rr_interval(y, OUTER)
        if iv:
            layers.append((iv, (0x55, 0x59, 0x63)))
        iv = rr_interval(y, INNER)
        if iv:
            layers.append((iv, inner_c))
        iv = rr_interval(y, PILL_EDGE)
        if iv:
            layers.append((iv, (0x44, 0x47, 0x50)))
        iv = rr_interval(y, PILL)
        if iv:
            layers.append((iv, pill_c))
        for iv in poly_intervals(y, CHEVRON):
            layers.append((iv, glyph_c))
        iv = rr_interval(y, UNDER)
        if iv:
            layers.append((iv, glyph_c))
        if not layers:
            continue

        row_acc = acc[oy]
        row_cov = cov[oy]
        for sx in range(SUB):
            x = (sx + 0.5) / SS
            col = None
            for (x_lo, x_hi), c in layers:
                if x_lo <= x <= x_hi:
                    col = c
            if col is None:
                continue
            ox = sx // SS
            base = ox * 4
            row_acc[base] += col[0]
            row_acc[base + 1] += col[1]
            row_acc[base + 2] += col[2]
            row_cov[ox] += 1

    rows = []
    for oy in range(SIZE):
        line = bytearray()
        for ox in range(SIZE):
            n = cov[oy][ox]
            if n == 0:
                line += bytes((0, 0, 0, 0))
            else:
                base = ox * 4
                alpha = int(round(n * 255 / (SS * SS)))
                line += bytes((
                    int(round(acc[oy][base] / n)),
                    int(round(acc[oy][base + 1] / n)),
                    int(round(acc[oy][base + 2] / n)),
                    alpha,
                ))
        rows.append(bytes(line))
    return rows


def write_png(path, rows):
    def chunk(tag, data):
        c = struct.pack(">I", len(data)) + tag + data
        return c + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

    raw = b"".join(b"\x00" + row for row in rows)
    ihdr = struct.pack(">IIBBBBB", SIZE, SIZE, 8, 6, 0, 0, 0)
    png = (b"\x89PNG\r\n\x1a\n"
           + chunk(b"IHDR", ihdr)
           + chunk(b"IDAT", zlib.compress(raw, 9))
           + chunk(b"IEND", b""))
    Path(path).write_bytes(png)
    return png


def write_ico(path, png):
    header = struct.pack("<HHH", 0, 1, 1)
    entry = struct.pack("<BBBBHHII", 0, 0, 0, 0, 1, 32, len(png), 6 + 16)
    Path(path).write_bytes(header + entry + png)


def main():
    here = Path(__file__).resolve().parent
    rows = render()
    png = write_png(here / "icon.png", rows)
    write_ico(here / "eithne.ico", png)
    print(f"wrote {here / 'icon.png'} ({len(png)} bytes) and eithne.ico")


if __name__ == "__main__":
    main()
