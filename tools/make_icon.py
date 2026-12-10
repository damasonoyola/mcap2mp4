#!/usr/bin/env python3
"""Draws the app icon and writes the set Tauri's bundler wants into icons/.

Needs Python 3 and Pillow (pip install pillow). Run from anywhere:
    python3 tools/make_icon.py
"""
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw, ImageFilter

SIZE = 1024
SCALE = 2  # drawn at twice the size and scaled down, for smooth edges
OUT = Path(__file__).resolve().parent.parent / "icons"

TOP = (58, 142, 255)
BOTTOM = (22, 76, 200)


def draw(margin):
    """A blue rounded square with a white play triangle, on a SIZE x SIZE canvas.

    margin is the empty border in pixels at SIZE. macOS wants a wide one (its icons
    sit inside the canvas with room for a shadow); Windows and Linux fill the canvas.
    """
    s = SIZE * SCALE
    m = margin * SCALE
    body = s - 2 * m
    radius = body * 0.2237  # the corner ratio of macOS app icons

    mask = Image.new("L", (s, s), 0)
    ImageDraw.Draw(mask).rounded_rectangle((m, m, s - m, s - m), radius, fill=255)

    # Vertical gradient inside the body.
    gradient = Image.new("RGB", (1, body))
    for y in range(body):
        t = y / (body - 1)
        gradient.putpixel((0, y), tuple(round(a + (b - a) * t) for a, b in zip(TOP, BOTTOM)))
    fill = Image.new("RGB", (s, s), BOTTOM)
    fill.paste(gradient.resize((body, body)), (m, m))

    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    if margin:
        shadow = Image.new("L", (s, s), 0)
        ImageDraw.Draw(shadow).rounded_rectangle(
            (m, m + 10 * SCALE, s - m, s - m + 10 * SCALE), radius, fill=110
        )
        shadow = shadow.filter(ImageFilter.GaussianBlur(14 * SCALE))
        img.paste((0, 0, 0, 255), mask=shadow)
    img.paste(fill, mask=mask)

    # Play triangle with rounded corners: a smaller triangle, thickened by an outline
    # of round-capped lines. Its centre of mass sits at the middle of the body, which looks balanced.
    cx, cy = s / 2, s / 2
    h = body * 0.42  # height of the drawn triangle, outline included
    w = h * 0.9
    r = body * 0.035  # corner rounding
    pts = [
        (cx - w / 2 + r + w * 0.08, cy - h / 2 + r),
        (cx - w / 2 + r + w * 0.08, cy + h / 2 - r),
        (cx + w / 2 - r + w * 0.08, cy),
    ]
    tri = Image.new("L", (s, s), 0)
    d = ImageDraw.Draw(tri)
    d.polygon(pts, fill=255)
    for a, b in zip(pts, pts[1:] + pts[:1]):
        d.line([a, b], fill=255, width=round(2 * r))
    for x, y in pts:
        d.ellipse((x - r, y - r, x + r, y + r), fill=255)
    tri = ImageChops.multiply(tri, mask)
    img.paste((255, 255, 255, 255), mask=tri)

    return img.resize((SIZE, SIZE), Image.LANCZOS)


def main():
    OUT.mkdir(exist_ok=True)
    mac = draw(margin=100)
    flat = draw(margin=32)

    for name, px in [("32x32.png", 32), ("128x128.png", 128), ("128x128@2x.png", 256), ("icon.png", 512)]:
        flat.resize((px, px), Image.LANCZOS).save(OUT / name)

    flat.save(OUT / "icon.ico", sizes=[(n, n) for n in (16, 24, 32, 48, 64, 128, 256)])
    mac.save(OUT / "icon.icns", sizes=[(n, n) for n in (16, 32, 64, 128, 256, 512, 1024)])

    # Full-size drawings, for looking at the result; not read by the bundler.
    mac.save(OUT / "source.png")


if __name__ == "__main__":
    main()
