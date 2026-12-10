#!/usr/bin/env python3
"""Cuts the generated face kit (one transparent sheet: bodies, eyes, mouths, extras) into one
PNG per part in assets/faces/, all at one shared scale so the parts still fit together.

    python3 scripts/slice-faces.py assets/face-kit.png

Parts are found on the sheet's rows by the gaps between them; pairs (eyes, ear bolts, blush) are
joined. Re-run it after regenerating the sheet: names and order must stay as listed here.
"""

import sys
from pathlib import Path

from PIL import Image

# Each row of the sheet, top to bottom: its parts left to right, and how many separate blobs make
# each part (a pair of eyes is two). A part named None is on the sheet but not used.
ROWS = [
    [("body-round", 1), ("body-pebble", 1), ("body-squircle", 1), ("body-dome", 1), ("body-screen", 1), ("body-blob", 1)],
    [("eyes-dot", 2), ("eyes-tall", 2), ("eyes-wide", 2), (None, 2), ("eyes-wink", 2), ("eyes-curious", 2), ("eyes-side", 2)],
    [(None, 1), (None, 1), (None, 1), (None, 1), (None, 1), (None, 1), (None, 1), (None, 1)],
    [("antenna", 1), ("tip", 1), ("tip-lit", 1), ("antenna-bent", 1), (None, 2), ("sprout", 1), (None, 2), ("ring", 1)],
]
# The widest body is drawn this many pixels wide; every part keeps the sheet's proportions.
BODY_PX = 128
SOLID = 128  # alpha that counts as the part itself, for finding it
FAINT = 6  # alpha kept around it (soft glow edges)


def runs(flags):
    out, start = [], None
    for i, on in enumerate([*flags, False]):
        if on and start is None:
            start = i
        elif not on and start is not None:
            out.append((start, i))
            start = None
    return out


def main(sheet: Path, out: Path):
    im = Image.open(sheet).convert("RGBA")
    alpha = im.getchannel("A")
    w, h = im.size
    px = alpha.load()
    bands = runs([any(px[x, y] > SOLID for x in range(0, w, 2)) for y in range(h)])
    if len(bands) != len(ROWS):
        sys.exit(f"found {len(bands)} rows on the sheet, expected {len(ROWS)}")
    bodies = runs([any(px[x, y] > SOLID for y in range(*bands[0])) for x in range(w)])
    scale = BODY_PX / max(b - a for a, b in bodies)
    out.mkdir(parents=True, exist_ok=True)
    for (top, bottom), parts in zip(bands, ROWS):
        blobs = runs([any(px[x, y] > SOLID for y in range(top, bottom)) for x in range(w)])
        if len(blobs) != sum(n for _, n in parts):
            sys.exit(f"row at y={top}: found {len(blobs)} blobs, expected {sum(n for _, n in parts)}")
        for name, n in parts:
            group, blobs = blobs[:n], blobs[n:]
            if name is None:
                continue
            # Grow the box to take in the faint glow, but not past half the gap to a neighbour.
            box = (max(group[0][0] - 24, 0), max(top - 24, 0), min(group[-1][1] + 24, w), min(bottom + 24, h))
            part = im.crop(box)
            part.putalpha(part.getchannel("A").point(lambda a: a if a > FAINT else 0))
            part = part.crop(part.getbbox())
            size = (max(1, round(part.width * scale)), max(1, round(part.height * scale)))
            part.resize(size, Image.LANCZOS).save(out / f"{name}.png", optimize=True)
            print(f"{name}: {size[0]}x{size[1]}")


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2] if len(sys.argv) > 2 else "assets/faces"))
