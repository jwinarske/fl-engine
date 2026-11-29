#!/usr/bin/env python3
"""The README's comparison strips, from the app lane's frames.

Each strip is one app three ways, side by side: the stock engine's golden
(flutter_tester with Impeller), fl-engine's frame of the same app at the same
size, and the difference as the app lane draws it, every pixel that differs
in red over the golden faded. The caption under each is measured here, from
those two images, not copied from a tolerance file.

Run the app lane first, on lavapipe as CI does, so target/tmp/dart/apps holds
fresh frames:

    FLUTTER_ROOT=$PWD/.flutter \
    VK_DRIVER_FILES=/usr/share/vulkan/icd.d/lvp_icd.x86_64.json \
        cargo test -p fl-dart-cli --test app -- --ignored matches_its_golden
    python3 tools/readme-images/compose.py             # the README's four
    python3 tools/readme-images/compose.py shadows     # any others, to look

It also writes docs/images/social-preview.png, the card GitHub shows for a
link to the repository (Settings, Social preview: uploaded by hand).

Needs Pillow, and FLUTTER_ROOT for Roboto (Flutter's material_fonts).
"""

import os
import sys
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parents[2]
FRAMES = ROOT / "target/tmp/dart/apps"
OUT = ROOT / "docs/images"

# The apps the README shows, and what each one exercises.
APPS = [
    ("blend_modes", "the advanced blend modes on a paint, a gradient and a layer"),
    ("gradients", "linear, radial, sweep and two-point gradients, every tile mode"),
    ("fragment_shader", "a FragmentProgram, drawn as an emblema runtime effect"),
    ("text", "paragraphs: styles, decorations, shadows, alignment, wrapping"),
]

PANEL = 480  # each panel's width
GAP = 12
LABEL = 34
CAPTION = 30
INK = (36, 41, 47)
MUTED = (101, 109, 118)
PAPER = (255, 255, 255)


def font(weight, size):
    root = os.environ.get("FLUTTER_ROOT")
    if not root:
        sys.exit("compose.py: set FLUTTER_ROOT for Roboto")
    return ImageFont.truetype(
        f"{root}/bin/cache/artifacts/material_fonts/Roboto-{weight}.ttf", size
    )


def measure(ours, golden):
    """Percent of pixels that differ in any channel, and by more than 32."""
    d = ImageChops.difference(ours.convert("RGB"), golden.convert("RGB"))
    channels = d.split()
    worst = ImageChops.lighter(ImageChops.lighter(channels[0], channels[1]), channels[2])
    hist = worst.histogram()
    total = ours.width * ours.height
    differ = sum(hist[1:]) / total * 100
    over = sum(hist[33:]) / total * 100
    return differ, over


def strip(app, what):
    golden = Image.open(ROOT / f"apps/{app}/test/goldens/{app}.png").convert("RGB")
    ours = Image.open(FRAMES / f"{app}.png").convert("RGB")
    diff = Image.open(FRAMES / f"{app}-diff.png").convert("RGB")
    if not (golden.size == ours.size == diff.size):
        sys.exit(f"compose.py: {app}: the three images differ in size")
    differ, over = measure(ours, golden)

    h = round(golden.height * PANEL / golden.width)
    width = 3 * PANEL + 2 * GAP
    canvas = Image.new("RGB", (width, LABEL + h + CAPTION), PAPER)
    draw = ImageDraw.Draw(canvas)
    bold, regular = font("Bold", 17), font("Regular", 15)
    for i, (img, label) in enumerate(
        [(golden, "Stock engine (Impeller)"), (ours, "fl-engine"), (diff, "Difference")]
    ):
        x = i * (PANEL + GAP)
        draw.text((x, 8), label, font=bold, fill=INK)
        panel = img.resize((PANEL, h), Image.LANCZOS)
        canvas.paste(panel, (x, LABEL))
        draw.rectangle([x, LABEL, x + PANEL - 1, LABEL + h - 1], outline=(208, 215, 222))
    caption = f"{app}" + (f": {what}" if what else "") + (
        f".  {differ:.2f}% of pixels differ, {over:.3f}% by more than 32 of 255."
    )
    draw.text((0, LABEL + h + 8), caption, font=regular, fill=MUTED)
    OUT.mkdir(parents=True, exist_ok=True)
    path = OUT / f"compare-{app}.png"
    canvas.save(path, optimize=True)
    print(f"{path.relative_to(ROOT)}: {differ:.2f}% differ, {over:.3f}% > 32")


def social():
    """1280x640: the name, the line under it, and four of fl-engine's frames."""
    card = Image.new("RGB", (1280, 640), (13, 17, 23))
    draw = ImageDraw.Draw(card)
    draw.text((64, 56), "fl-engine", font=font("Bold", 88), fill=(240, 246, 252))
    draw.text(
        (64, 168),
        "A Flutter engine in Rust, for embedded Linux",
        font=font("Regular", 38),
        fill=(201, 209, 217),
    )
    draw.text(
        (64, 222),
        "Runs libapp.so on KMS, no display server.  Frames checked against the stock engine's.",
        font=font("Regular", 24),
        fill=(139, 148, 158),
    )
    # A crop of each frame, the same square from each.
    tiles = [
        ("blend_modes", (40, 40, 760, 760)),
        ("gradients", (0, 0, 640, 640)),
        ("fragment_shader", (20, 220, 760, 960)),
        ("text", (0, 500, 700, 1200)),
    ]
    side, gap, top = 272, 21, 300
    for i, (app, box) in enumerate(tiles):
        tile = Image.open(FRAMES / f"{app}.png").convert("RGB").crop(box)
        x = 64 + i * (side + gap)
        card.paste(tile.resize((side, side), Image.LANCZOS), (x, top))
    path = OUT / "social-preview.png"
    card.save(path, optimize=True)
    print(f"{path.relative_to(ROOT)}")


def main():
    if sys.argv[1:]:
        for app in sys.argv[1:]:
            strip(app, "")
        return
    for app, what in APPS:
        strip(app, what)
    social()


if __name__ == "__main__":
    main()
