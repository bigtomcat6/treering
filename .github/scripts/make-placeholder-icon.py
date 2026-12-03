#!/usr/bin/env python3
"""Write a deterministic placeholder macOS app icon set using only stdlib.

The repository has no product icon yet. This draws a simple ring mark and emits
the exact PNG sizes `iconutil` expects. It is packaging input, not UI code.
"""
import os
import struct
import sys
import zlib

SIZE = 1024
BACKGROUND = (14, 59, 58, 255)
RING = (242, 232, 207, 255)
CLEAR = (0, 0, 0, 0)


def rounded_square_coverage(x: float, y: float) -> bool:
    left, top, right, bottom, radius = 64.0, 64.0, 960.0, 960.0, 176.0
    if x < left or x >= right or y < top or y >= bottom:
        return False
    cx = min(max(x, left + radius), right - radius)
    cy = min(max(y, top + radius), bottom - radius)
    return (x - cx) ** 2 + (y - cy) ** 2 <= radius * radius


def pixel_at(x: float, y: float):
    if not rounded_square_coverage(x, y):
        return CLEAR
    dx, dy = x - 512.0, y - 512.0
    distance = (dx * dx + dy * dy) ** 0.5
    if 268.0 <= distance <= 354.0:
        return RING
    return BACKGROUND


def render_base():
    rows = []
    samples = ((0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75))
    for y in range(SIZE):
        row = bytearray()
        for x in range(SIZE):
            red = green = blue = alpha = 0
            for ox, oy in samples:
                r, g, b, a = pixel_at(x + ox, y + oy)
                red += r
                green += g
                blue += b
                alpha += a
            row.extend((red // 4, green // 4, blue // 4, alpha // 4))
        rows.append(bytes(row))
    return rows


def downscale(rows, factor: int):
    out = []
    for y in range(0, SIZE, factor):
        row = bytearray()
        for x in range(0, SIZE, factor):
            values = [0, 0, 0, 0]
            for yy in range(y, y + factor):
                source = rows[yy]
                for xx in range(x, x + factor):
                    index = xx * 4
                    values[0] += source[index]
                    values[1] += source[index + 1]
                    values[2] += source[index + 2]
                    values[3] += source[index + 3]
            count = factor * factor
            row.extend(value // count for value in values)
        out.append(bytes(row))
    return out


def chunk(kind: bytes, payload: bytes) -> bytes:
    return (
        struct.pack(">I", len(payload))
        + kind
        + payload
        + struct.pack(">I", zlib.crc32(kind + payload) & 0xFFFFFFFF)
    )


def write_png(path: str, rows) -> None:
    height = len(rows)
    width = len(rows[0]) // 4
    raw = b"".join(b"\x00" + row for row in rows)
    data = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )
    with open(path, "wb") as handle:
        handle.write(data)


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {os.path.basename(sys.argv[0])} <AppIcon.iconset>", file=sys.stderr)
        return 2
    iconset = sys.argv[1]
    os.makedirs(iconset, exist_ok=True)
    base = render_base()
    outputs = {
        "icon_16x16.png": 64,
        "icon_16x16@2x.png": 32,
        "icon_32x32.png": 32,
        "icon_32x32@2x.png": 16,
        "icon_128x128.png": 8,
        "icon_128x128@2x.png": 4,
        "icon_256x256.png": 4,
        "icon_256x256@2x.png": 2,
        "icon_512x512.png": 2,
        "icon_512x512@2x.png": 1,
    }
    cache = {}
    for name, factor in outputs.items():
        if factor not in cache:
            cache[factor] = downscale(base, factor)
        write_png(os.path.join(iconset, name), cache[factor])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
