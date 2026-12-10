#!/usr/bin/env python3
"""Draws the app icon and writes the set Tauri's bundler wants into icons/.

The icon: a watchful eye of fire on deep blue, its pupil the play symbol. Needs Python 3 and
Pillow (pip install pillow). Run from anywhere:
    python3 tools/make_icon.py
"""
import math
import random
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw, ImageFilter

SIZE = 1024
SCALE = 2  # drawn at twice the size and scaled down, for smooth edges
S = SIZE * SCALE
OUT = Path(__file__).resolve().parent.parent / "icons"

BLUE_TOP = (30, 52, 98)
BLUE_BOTTOM = (12, 22, 52)
# The eye's fire, from its white-hot centre to the rim.
FIRE = [(255, 250, 222), (255, 214, 110), (255, 140, 46), (226, 58, 34), (120, 18, 28)]
PUPIL = (10, 4, 6)


def lerp(a, b, t):
    return tuple(round(x + (y - x) * t) for x, y in zip(a, b))


def ramp(stops, t):
    t = min(max(t, 0.0), 1.0) * (len(stops) - 1)
    i = min(int(t), len(stops) - 2)
    return lerp(stops[i], stops[i + 1], t - i)


def solid(colour):
    return Image.new("RGB", (S, S), colour)


def paint(mask, colours, alpha=1.0):
    """A layer of `colours` showing through `mask`."""
    layer = colours.convert("RGBA")
    layer.putalpha(mask.point(lambda v: int(v * alpha)))
    return layer


def squircle(box, n=5.0):
    """A superellipse, close to Apple's continuous-corner icon shape."""
    x0, y0, x1, y1 = box
    cx, cy, a, b = (x0 + x1) / 2, (y0 + y1) / 2, (x1 - x0) / 2, (y1 - y0) / 2
    points = []
    for k in range(2000):
        th = 2 * math.pi * k / 2000
        c, s = math.cos(th), math.sin(th)
        points.append((cx + a * math.copysign(abs(c) ** (2 / n), c),
                       cy + b * math.copysign(abs(s) ** (2 / n), s)))
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).polygon(points, fill=255)
    return mask


def vertical(top, bottom, box):
    x0, y0, x1, y1 = [int(v) for v in box]
    h = y1 - y0
    strip = Image.new("RGB", (1, h))
    for y in range(h):
        strip.putpixel((0, y), lerp(top, bottom, y / (h - 1)))
    img = solid(bottom)
    img.paste(strip.resize((x1 - x0, h)), (x0, y0))
    return img


def radial(cx, cy, r, stops, squash=1.0):
    img = solid(stops[-1])
    d = ImageDraw.Draw(img)
    for k in range(160, 0, -1):
        t = k / 160
        d.ellipse((cx - r * t, cy - r * t * squash, cx + r * t, cy + r * t * squash), fill=ramp(stops, t))
    return img.filter(ImageFilter.GaussianBlur(r * 0.02))


def almond(cx, cy, w, h):
    """Two circular arcs meeting in points left and right: the outline of an eye."""
    radius = (w * w / 4 + h * h / 4) / h
    reach = math.asin((w / 2) / radius)
    outline = []
    for sign in (1, -1):
        centre = cy + sign * (radius - h / 2)
        for k in range(400):
            a = -reach + 2 * reach * k / 399
            outline.append((cx + radius * math.sin(a), centre - sign * radius * math.cos(a)))
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).polygon(outline, fill=255)
    return mask


def play_symbol(centre, height, radius):
    """A play triangle with rounded corners, placed by its optical centre."""
    cx, cy = centre
    w = height * math.sqrt(3) / 2
    left = cx - w / 3 - w * 0.04
    pts = [(left, cy - height / 2), (left + w, cy), (left, cy + height / 2)]
    # Shrink towards the centroid by the corner radius, then thicken with a round pen.
    gx, gy = sum(p[0] for p in pts) / 3, sum(p[1] for p in pts) / 3
    k = (w / 3 - radius) / (w / 3)
    inner = [(gx + (x - gx) * k, gy + (y - gy) * k) for x, y in pts]
    mask = Image.new("L", (S, S), 0)
    d = ImageDraw.Draw(mask)
    d.polygon(inner, fill=255)
    d.line(inner + [inner[0]], fill=255, width=int(radius * 2), joint="curve")
    for x, y in inner:
        d.ellipse((x - radius, y - radius, x + radius, y + radius), fill=255)
    return mask


def draw(margin):
    """The icon on a SIZE x SIZE canvas with `margin` pixels of empty border (at SIZE).

    macOS wants a wide border (its icons sit inside the canvas); Windows and Linux fill it.
    """
    random.seed(7)  # the flames' shapes, the same on every run
    m = margin * SCALE
    body = S - 2 * m
    box = (m, m, S - m, S - m)
    mask = squircle(box)
    canvas = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    canvas.paste(vertical(BLUE_TOP, BLUE_BOTTOM, box).convert("RGBA"), (0, 0), mask)

    cx, cy = S / 2, S / 2 + body * 0.01
    w, h = body * 0.66, body * 0.30
    eye = almond(cx, cy, w, h)

    # Flames: tongues rising from the upper lid (and a few short ones under the lower),
    # three layers from deep red to yellow, softened.
    for colour, blur, length, alpha in [
            ((150, 22, 18), 0.030, 0.34, 0.85),
            ((236, 84, 30), 0.020, 0.26, 0.85),
            ((255, 170, 60), 0.012, 0.17, 0.75)]:
        tongues = Image.new("L", (S, S), 0)
        d = ImageDraw.Draw(tongues)
        for k in range(70):
            t = k / 69
            ang = math.pi * (0.04 + 0.92 * t) + random.uniform(-0.03, 0.03)
            upper = k % 5 != 0
            ex = cx - (w / 2) * math.cos(ang)
            ey = cy - (h / 2) * math.sin(ang) * (1 if upper else -1)
            length_here = body * length * random.uniform(0.45, 1.0) * (math.sin(ang) ** 0.6 + 0.25) * (1 if upper else 0.35)
            bend = random.uniform(-0.25, 0.25)
            tip = (ex + length_here * bend, ey - length_here if upper else ey + length_here * 0.6)
            base = body * 0.028 * random.uniform(0.7, 1.3)
            d.polygon([(ex - base, ey), (ex + base, ey), tip], fill=255)
        tongues = ImageChops.multiply(tongues.filter(ImageFilter.GaussianBlur(body * blur)), mask)
        canvas.alpha_composite(paint(tongues, solid(colour), alpha))

    glow = ImageChops.multiply(eye.filter(ImageFilter.GaussianBlur(body * 0.08)), mask)
    canvas.alpha_composite(paint(glow, solid((255, 120, 40)), 0.9))
    canvas.alpha_composite(paint(eye, radial(cx, cy, w * 0.5, FIRE, squash=h / w * 1.25)))

    # Fine radial fibres in the iris, fading out towards the rim.
    fibres = Image.new("L", (S, S), 0)
    fd = ImageDraw.Draw(fibres)
    for k in range(110):
        ang = 2 * math.pi * k / 110
        r0, r1 = h * 0.16, w * (0.32 + 0.06 * ((k * 7) % 5) / 4)
        fd.line((cx + r0 * math.cos(ang), cy + r0 * math.sin(ang) * 0.9,
                 cx + r1 * math.cos(ang), cy + r1 * math.sin(ang) * 0.9), fill=255, width=int(S * 0.0022))
    fade = radial(cx, cy, w * 0.5, [(255, 255, 255), (150, 150, 150), (0, 0, 0)], squash=h / w * 1.25).convert("L")
    fibres = ImageChops.multiply(ImageChops.multiply(fibres, eye), fade)
    canvas.alpha_composite(paint(fibres, solid((255, 238, 190)), 0.35))
    # A thin darker rim gives the lids an edge.
    lids = ImageChops.subtract(eye, eye.filter(ImageFilter.MinFilter(int(S * 0.008) | 1)))
    canvas.alpha_composite(paint(lids, solid((90, 14, 20)), 0.7))

    # The pupil: the play symbol, narrowed like a slit, kept inside the lids, with a hot edge.
    ph = h * 0.74
    pupil = play_symbol((cx + w * 0.012, cy), ph, ph * 0.07)
    pupil = pupil.transform((S, S), Image.AFFINE, (1 / 0.78, 0, cx - cx / 0.78, 0, 1, 0), Image.BICUBIC)
    pupil = ImageChops.multiply(pupil, eye.filter(ImageFilter.MinFilter(int(S * 0.010) | 1)))
    canvas.alpha_composite(paint(pupil.filter(ImageFilter.GaussianBlur(S * 0.006)), solid((255, 210, 120)), 0.7))
    canvas.alpha_composite(paint(pupil, solid(PUPIL)))

    return canvas.resize((SIZE, SIZE), Image.LANCZOS)


def main():
    OUT.mkdir(exist_ok=True)
    mac = draw(margin=100)
    flat = draw(margin=32)

    for name, px in [("32x32.png", 32), ("128x128.png", 128), ("128x128@2x.png", 256), ("icon.png", 512)]:
        flat.resize((px, px), Image.LANCZOS).save(OUT / name)

    flat.save(OUT / "icon.ico", sizes=[(n, n) for n in (16, 24, 32, 48, 64, 128, 256)])
    mac.save(OUT / "icon.icns", sizes=[(n, n) for n in (16, 32, 64, 128, 256, 512, 1024)])

    # Full-size drawing, for looking at the result; not read by the bundler.
    mac.save(OUT / "source.png")


if __name__ == "__main__":
    main()
