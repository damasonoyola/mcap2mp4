#!/usr/bin/env python3
"""Draws the picture behind the icons in the macOS .dmg window: an arrow from the app to the
Applications folder, so it is plain what to do with them.

Writes icons/dmg-background.png (660 x 400, the window's size), icons/dmg-background@2x.png
for sharp screens, and, on macOS, icons/dmg-background.tiff holding both, which is the file
tauri.conf.json names. Needs Python 3 and Pillow (pip install pillow). Run from anywhere:
    python3 tools/make_dmg_background.py

The icons sit where tauri.conf.json puts them (APP and APPLICATIONS below must agree with
bundle.macOS.dmg there). Finder writes their names in black in the light appearance and in
white in the dark one, so the picture is a middle blue that both can be read on.
"""
import shutil
import subprocess
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter, ImageFont

WIDTH, HEIGHT = 660, 400
APP = (180, 170)            # centres of the two icons, in window points
APPLICATIONS = (480, 170)
ICON = 128                  # the icons' size
SCALE = 4                   # drawn larger and scaled down, for smooth edges
OUT = Path(__file__).resolve().parent.parent / "icons"

TOP = (118, 138, 176)
BOTTOM = (90, 110, 150)
ARROW = (246, 248, 252)


def draw(points_to_pixels):
    """The picture with `points_to_pixels` pixels to a window point (1 or 2)."""
    s = SCALE * points_to_pixels
    w, h = WIDTH * s, HEIGHT * s
    picture = Image.new("RGB", (w, h))
    strip = Image.new("RGB", (1, h))
    for y in range(h):
        t = y / (h - 1)
        strip.putpixel((0, y), tuple(round(a + (b - a) * t) for a, b in zip(TOP, BOTTOM)))
    picture.paste(strip.resize((w, h)))

    # A soft lighter patch behind each icon lifts it off the background.
    glow = Image.new("L", (w, h), 0)
    g = ImageDraw.Draw(glow)
    for cx, cy in (APP, APPLICATIONS):
        r = ICON * 0.78 * s
        g.ellipse((cx * s - r, cy * s - r, cx * s + r, cy * s + r), fill=70)
    glow = glow.filter(ImageFilter.GaussianBlur(ICON * 0.3 * s))
    picture = Image.composite(Image.new("RGB", (w, h), (255, 255, 255)), picture, glow)

    # The arrow: a rounded shaft and an open head, between the two icons.
    y = APP[1] * s
    x0 = (APP[0] + ICON / 2 + 26) * s
    x1 = (APPLICATIONS[0] - ICON / 2 - 26) * s
    thick = round(7 * s)
    head = 20 * s
    layer = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    d = ImageDraw.Draw(layer)
    colour = ARROW + (235,)
    d.line((x0, y, x1, y), fill=colour, width=thick)
    d.line((x1 - head, y - head, x1, y, x1 - head, y + head), fill=colour, width=thick, joint="curve")
    for x, yy in ((x0, y), (x1, y), (x1 - head, y - head), (x1 - head, y + head)):
        d.ellipse((x - thick / 2, yy - thick / 2, x + thick / 2, yy + thick / 2), fill=colour)
    shadow = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    shadow.paste((20, 30, 60, 90), (0, round(2 * s)), layer.getchannel("A"))
    picture = picture.convert("RGBA")
    picture.alpha_composite(shadow.filter(ImageFilter.GaussianBlur(3 * s)))
    picture.alpha_composite(layer)

    # What to do, in words, under the icons' own names.
    text = "Drag mcap2mp4 onto Applications to install it"
    font = None
    for name in ("/System/Library/Fonts/SFNS.ttf", "/System/Library/Fonts/Helvetica.ttc"):
        try:
            font = ImageFont.truetype(name, round(13 * s))
            break
        except OSError:
            continue
    d = ImageDraw.Draw(picture)
    box = d.textbbox((0, 0), text, font=font)
    d.text(((w - (box[2] - box[0])) / 2, 318 * s), text, font=font, fill=(255, 255, 255, 215))

    size = (WIDTH * points_to_pixels, HEIGHT * points_to_pixels)
    return picture.convert("RGB").resize(size, Image.LANCZOS)


def main():
    OUT.mkdir(exist_ok=True)
    one, two = OUT / "dmg-background.png", OUT / "dmg-background@2x.png"
    draw(1).save(one, dpi=(72, 72))
    draw(2).save(two, dpi=(144, 144))
    # One file holding both sizes: Finder picks the one for the screen.
    if shutil.which("tiffutil"):
        subprocess.run(["tiffutil", "-cathidpicheck", str(one), str(two), "-out", str(OUT / "dmg-background.tiff")],
                       check=True, capture_output=True)


if __name__ == "__main__":
    main()
