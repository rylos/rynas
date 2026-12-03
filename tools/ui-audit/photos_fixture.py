#!/usr/bin/env python3
"""A small photo library for the Photos plugin's test instance (start.sh FAKE_PHOTOS=1).

    photos_fixture.py <folder>

Writes, once, about sixty PNG pictures (plain zlib, no imaging library) in dated folders
(`2024/Mare`, `2024/Montagna`, `2023/Neve`, `2022/Casa`, …), sizes and shapes mixed (landscape,
portrait, square, panorama), each with the file time of its fake date: the plugin falls back to
the file's time when a picture has no metadata. Test data only.
"""
import os
import struct
import sys
import time
import zlib


def png(path, w, h, rgb):
    """A w×h PNG: a vertical gradient from `rgb` to a darker shade, a lighter band in the middle."""
    r0, g0, b0 = rgb
    rows = []
    for y in range(h):
        k = 1.0 - 0.55 * y / max(1, h - 1)
        band = 1.25 if abs(y - h // 2) < h // 12 else 1.0
        px = bytes(min(255, int(c * k * band)) for c in (r0, g0, b0))
        rows.append(b"\x00" + px * w)
    raw = zlib.compress(b"".join(rows), 6)

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)

    with open(path, "wb") as f:
        f.write(b"\x89PNG\r\n\x1a\n")
        f.write(chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)))
        f.write(chunk(b"IDAT", raw))
        f.write(chunk(b"IEND", b""))


ALBUMS = [
    ("2024/Mare", (2024, 7, 14), 14, (40, 120, 200)),
    ("2024/Montagna", (2024, 2, 3), 10, (60, 150, 80)),
    ("2023/Neve", (2023, 12, 27), 8, (210, 220, 235)),
    ("2023/Compleanno", (2023, 5, 20), 9, (220, 120, 60)),
    ("2022/Casa", (2022, 9, 9), 7, (150, 110, 80)),
    ("Telefono", (2025, 3, 1), 12, (170, 80, 160)),
]
SHAPES = [(640, 480), (480, 640), (560, 560), (900, 300), (640, 360), (360, 640)]


def main():
    root = sys.argv[1]
    if os.path.exists(os.path.join(root, ".fixture-done")):
        return
    n = 0
    for folder, (y, m, d), count, color in ALBUMS:
        os.makedirs(os.path.join(root, folder), exist_ok=True)
        for i in range(count):
            w, h = SHAPES[(n + i) % len(SHAPES)]
            shade = tuple(max(0, min(255, c + (i * 23) % 60 - 30)) for c in color)
            p = os.path.join(root, folder, f"IMG_{1000 + n:04d}.png")
            png(p, w, h, shade)
            # a few photos a day over a few days, hours apart
            t = time.mktime((y, m, d + i // 4, 9 + (i % 4) * 3, 15, 0, 0, 0, -1))
            os.utime(p, (t, t))
            n += 1
    # a "video" no browser plays (and no decoder reads): the viewer's fallback to a copy
    os.makedirs(os.path.join(root, "Video"), exist_ok=True)
    clip = os.path.join(root, "Video", "clip.mp4")
    with open(clip, "wb") as f:
        f.write(b"\0\0\0\x18ftypmp42" + bytes(range(256)) * 16)
    t = time.mktime((2025, 4, 2, 12, 0, 0, 0, 0, -1))
    os.utime(clip, (t, t))
    open(os.path.join(root, ".fixture-done"), "w").close()


if __name__ == "__main__":
    main()
