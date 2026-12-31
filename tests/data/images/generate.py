#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
"""Writes the test pictures into this directory: small, made here, no third-party
content. Run with Pillow and libjpeg-turbo 3's `cjpeg` installed:
`python3 -I tests/data/images/generate.py`. The large JPEG of the scenario
`tests/scenarios/image/large.lua` is made by the scenario itself, not kept here."""

import io
import subprocess
from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).resolve().parent


def gradient(w, h):
    image = Image.new("RGBA", (w, h))
    for y in range(h):
        for x in range(w):
            image.putpixel((x, y), (x * 255 // (w - 1), y * 255 // (h - 1), 160, 255))
    return image


def main():
    # A gradient with a transparent disc: the PNG goldens show its colours and its alpha.
    png = gradient(64, 40)
    ImageDraw.Draw(png).ellipse((40, 4, 60, 24), fill=(0, 0, 0, 0))
    png.save(HERE / "gradient.png")
    # A JPEG stored on its side with EXIF orientation 6 (turn 90° clockwise to view): 48x64 stored,
    # 64x48 shown, red band at the top once turned.
    photo = Image.new("RGB", (64, 48), (40, 120, 200))
    ImageDraw.Draw(photo).rectangle((0, 0, 63, 11), fill=(220, 40, 40))
    stored = photo.transpose(Image.Transpose.ROTATE_90)
    exif = Image.Exif()
    exif[0x0112] = 6
    stored.save(HERE / "photo.jpg", quality=95, exif=exif)
    # Three frames of a square moving right, 100 ms each.
    frames = []
    for i in range(3):
        frame = Image.new("RGB", (32, 32), (24, 24, 24))
        ImageDraw.Draw(frame).rectangle((i * 10, 10, i * 10 + 9, 19), fill=(240, 202, 84))
        frames.append(frame)
    frames[0].save(HERE / "spin.gif", save_all=True, append_images=frames[1:], duration=100, loop=0)
    # A lossless WebP.
    gradient(24, 24).save(HERE / "tile.webp", lossless=True)
    # The gradient as a progressive JPEG, and a CMYK one (Adobe's inverted inks, with black): jpeg-decoder
    # reads both at an eighth of their size.
    gradient(64, 48).convert("RGB").save(HERE / "progressive.jpg", quality=95, progressive=True)
    cmyk = Image.new("CMYK", (64, 48))
    for y in range(48):
        for x in range(64):
            cmyk.putpixel((x, y), (x * 4, y * 5, 60, (x + y) * 2))
    cmyk.save(HERE / "cmyk.jpg", quality=95)
    # The gradient's grey as a lossless JPEG (SOF3), which Pillow cannot write: libjpeg-turbo 3's
    # `cjpeg -lossless 1`. jpeg-decoder ignores its scale there, so the `image` crate's path keeps it.
    grey = io.BytesIO()
    gradient(64, 48).convert("L").save(grey, format="PPM")
    cjpeg = subprocess.run(
        ["cjpeg", "-lossless", "1"], input=grey.getvalue(), capture_output=True, check=True
    )
    (HERE / "lossless.jpg").write_bytes(cjpeg.stdout)


if __name__ == "__main__":
    main()
