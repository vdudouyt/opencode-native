#!/usr/bin/env python3
"""Generate 64x64 monochrome alpha-mask PNG icons (white RGB + alpha coverage).
The Rust icon registry tints these masks by PaletteRole at runtime."""
from PIL import Image, ImageDraw
import math, os

SS = 4
SIZE = 64
N = SIZE * SS

def new_mask():
    return Image.new("L", (N, N), 0)

def save(mask, name):
    # Downsample coverage, then emit white RGB + alpha so tinting only needs alpha.
    a = mask.resize((SIZE, SIZE), Image.Resampling.LANCZOS)
    rgba = Image.new("RGBA", (SIZE, SIZE), (255, 255, 255, 0))
    rgba.putalpha(a)
    rgba.save(os.path.join(os.path.dirname(__file__), name + ".png"))

def sc(v):
    return int(round(v * SS))

def line(draw, pts, width, fill=255):
    pts = [(sc(x), sc(y)) for x, y in pts]
    w = sc(width)
    draw.line(pts, fill=fill, width=w, joint="curve")
    r = w / 2
    for x, y in pts:
        draw.ellipse((x - r, y - r, x + r, y + r), fill=fill)

def circle_fill():
    m = new_mask(); d = ImageDraw.Draw(m)
    d.ellipse((sc(5), sc(5), sc(59), sc(59)), fill=255)
    return m, d

# check-circle: filled disc with transparent check cutout
m, d = circle_fill()
line(d, [(18, 33), (28, 43), (47, 22)], 7, fill=0)
save(m, "check-circle")

# alert-circle: filled disc with transparent exclamation cutout
m, d = circle_fill()
line(d, [(32, 16), (32, 35)], 7, fill=0)
d.ellipse((sc(28.2), sc(42), sc(35.8), sc(49.6)), fill=0)
save(m, "alert-circle")

# info-circle: filled disc with transparent i cutout
m, d = circle_fill()
line(d, [(32, 29), (32, 46)], 7, fill=0)
d.ellipse((sc(28.2), sc(16.4), sc(35.8), sc(24)), fill=0)
save(m, "info-circle")

# clock / running: outlined disc + hands
m = new_mask(); d = ImageDraw.Draw(m)
d.ellipse((sc(7), sc(7), sc(57), sc(57)), outline=255, width=sc(5.5))
line(d, [(32, 18), (32, 33), (43, 39)], 5.5)
save(m, "clock")

# copy: filled front rounded page with an offset outlined back sheet
m = new_mask(); d = ImageDraw.Draw(m)
# Back sheet outline offset down-left.
d.rounded_rectangle((sc(7), sc(20), sc(39), sc(56)), radius=sc(6), outline=255, width=sc(5))
# Clear a gap around the filled front page so the outline reads separately.
d.rounded_rectangle((sc(19), sc(4), sc(59), sc(46)), radius=sc(9), fill=0)
# Filled front page offset up-right.
d.rounded_rectangle((sc(22), sc(7), sc(56), sc(43)), radius=sc(6), fill=255)
save(m, "copy")

# edit: open square frame with a solid diagonal pencil over it
m = new_mask(); d = ImageDraw.Draw(m)
# Rounded square frame with the top-right corner open.
d.rounded_rectangle((sc(8), sc(14), sc(50), sc(56)), radius=sc(8), outline=255, width=sc(6))
d.rectangle((sc(34), sc(4), sc(60), sc(34)), fill=0)
# Solid pencil from pointed lower-left tip to upper-right cap.
d.polygon([
    (sc(16), sc(48)),
    (sc(21.3), sc(37.3)),
    (sc(44.3), sc(14.7)),
    (sc(49.7), sc(20.1)),
    (sc(26.7), sc(42.7)),
], fill=255)
# Small rounded cap at the upper-right end.
line(d, [(sc(46.8), sc(17.2)), (sc(51.2), sc(21.6))], 5.0, fill=255)
save(m, "edit")

# tool: crossed wrench + screwdriver
m = new_mask(); d = ImageDraw.Draw(m)
# wrench from bottom-left to top-right
line(d, [(14, 50), (40, 24)], 6.5)
# wrench open head at top-right (C shape cutout)
d.ellipse((sc(35), sc(11), sc(55), sc(31)), fill=255)
d.ellipse((sc(40), sc(16), sc(50), sc(26)), fill=0)
d.polygon([(sc(44), sc(21)), (sc(54), sc(11)), (sc(56), sc(26))], fill=0)
# screwdriver from top-left to bottom-right
line(d, [(17, 15), (49, 47)], 6.0)
# screwdriver handle
line(d, [(13, 19), (21, 11)], 9.0)
# screwdriver tip slit / erase small bit? leave clean
save(m, "tool")

# chevron-right / down (slightly thicker to match the mock's bold arrows)
m = new_mask(); d = ImageDraw.Draw(m)
line(d, [(22, 13), (42, 32), (22, 51)], 9.5)
save(m, "chevron-right")
m = new_mask(); d = ImageDraw.Draw(m)
line(d, [(13, 22), (32, 42), (51, 22)], 9.5)
save(m, "chevron-down")

# reasoning: lightbulb
m = new_mask(); d = ImageDraw.Draw(m)
d.ellipse((sc(18), sc(7), sc(46), sc(35)), outline=255, width=sc(5.5))
# erase bottom of bulb arc? connect neck lines
line(d, [(25, 33), (27, 45)], 5.5)
line(d, [(39, 33), (37, 45)], 5.5)
line(d, [(26, 49), (38, 49)], 5.0)
line(d, [(28, 55), (36, 55)], 4.5)
save(m, "reasoning")

# terminal: rounded rect + prompt > and underscore
m = new_mask(); d = ImageDraw.Draw(m)
d.rounded_rectangle((sc(6), sc(11), sc(58), sc(53)), radius=sc(9), outline=255, width=sc(5))
line(d, [(17, 23), (27, 32), (17, 41)], 5.5)
line(d, [(32, 41), (45, 41)], 5.0)
save(m, "terminal")

# file: document outline with folded corner and text lines
m = new_mask(); d = ImageDraw.Draw(m)
d.polygon([(sc(15), sc(6)), (sc(39), sc(6)), (sc(52), sc(19)), (sc(52), sc(58)), (sc(15), sc(58))], fill=0)
line(d, [(15, 7), (39, 7), (52, 20), (52, 57), (15, 57), (15, 7)], 5.0)
line(d, [(39, 7), (39, 20), (52, 20)], 4.5)
line(d, [(23, 32), (44, 32)], 4.5)
line(d, [(23, 41), (44, 41)], 4.5)
line(d, [(23, 50), (37, 50)], 4.5)
save(m, "file")

print("icons generated")
