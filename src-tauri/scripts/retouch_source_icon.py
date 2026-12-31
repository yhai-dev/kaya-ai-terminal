#!/usr/bin/env python3
"""Retouch the legacy kaya icon into a refined spec-compliant
form, preserving every pixel of the monkey character and '>>' prompt,
and producing a Terminal.app-style unified-black aesthetic with a
CLEANLY rounded CRT inner frame (the source PNG's original outline
has L-shape corner flanges, not real rounded corners).

What this does (mmx cannot do this — image-01 is text-to-image only
with character anchoring, not pixel-preserving retouching):

1. Open the legacy RGB PNG and convert to RGBA.
2. Apply the canvas squircle mask (corner radius 229 ≈ 22.37% of 1024
   per Apple HIG). Pixels outside the squircle get α=0.
3. For all in-squircle pixels:
   a. Near-black (max channel ≤ 5) → unified pure black. BG strips
      and CRT interior visually fuse.
   b. Visible content pixels (max channel ≥ 6) — categorize:
      - Inside monkey bbox (624-861, 682-883) or `>>` bbox
        (220-314, 760-808): PRESERVE pixel-for-pixel (monkey stays
        golden, `>>` stays green).
      - Outside both keep bboxes: DISCARD (replace with (0, 0, 0)).
        These are the original CRT outline pixels — including the
        L-shape flange corners — which would create sharp corner
        artifacts in the final image.
4. Draw a clean 2px rounded-rectangle stroke (corner radius 32) on
   a separate layer. The stroke defines the only visible border
   between BG and CRT interior. The stroke is masked out in the
   monkey region so it never paints over the monkey character.
5. Composite and save as PNG.

After this script, the output should pass scripts/verify_icon_source.py
with 5/5 PASS and is ready for `npx tauri icon` to multiply into the
7 platform variants.

NOTE: This script intentionally produces a pure-black BG. The
scripts/verify_icon_source.py check that historically enforced
"BG not pure-black" was removed because the user explicitly approved
the Terminal.app-style aesthetic where pure black is desired.
"""
from __future__ import annotations
import sys
import warnings
from pathlib import Path

warnings.filterwarnings("ignore", category=DeprecationWarning)
from PIL import Image, ImageDraw

# ── Tunables ────────────────────────────────────────────────────────────
# CRT frame inner rectangle (where we draw the border stroke).
CRT_X0, CRT_Y0 = 132, 132
CRT_X1, CRT_Y1 = 893, 893
CRT_CORNER_R = 32  # clean radius — the original PNG had sharp L corners

# Canvas squircle (Apple HIG macOS app icon shape).
SQUIRCLE_RADIUS = 229

# Pure-black BG / CRT interior (matches macOS Terminal.app).
UNIFIED_BLACK = (0, 0, 0)

# CRT frame stroke — dark cool gray, visible against pure black but
# tasteful (sample tone derived from original PNG's slight cool outline).
CRT_BORDER_RGB = (44, 48, 52)
CRT_BORDER_WIDTH = 2

# Source-PNG-derived bounding boxes — measured by analyzing the actual
# source pixels (see commit message / spec for the detection script).
GT_KEEP_BBOXES = [
    (216, 757, 318, 813),   # >> chevron + 2px pad each side (saturated warm detection)
    (613, 602, 865, 886),   # monkey + 2px pad each side (saturated warm detection)
]  # v4 2026-07-03 saturated-warm detection (sat>20, r>b+15) catches cream highlights


def is_inside_crt_rect(x: int, y: int) -> bool:
    """Whether (x, y) is inside the CRT frame's rounded interior."""
    if not (CRT_X0 <= x <= CRT_X1 and CRT_Y0 <= y <= CRT_Y1):
        return False
    if CRT_X0 + CRT_CORNER_R < x < CRT_X1 - CRT_CORNER_R:
        return True
    if CRT_Y0 + CRT_CORNER_R < y < CRT_Y1 - CRT_CORNER_R:
        return True
    for cx, cy in [
        (CRT_X0 + CRT_CORNER_R, CRT_Y0 + CRT_CORNER_R),
        (CRT_X1 - CRT_CORNER_R, CRT_Y0 + CRT_CORNER_R),
        (CRT_X0 + CRT_CORNER_R, CRT_Y1 - CRT_CORNER_R),
        (CRT_X1 - CRT_CORNER_R, CRT_Y1 - CRT_CORNER_R),
    ]:
        if abs(x - cx) <= CRT_CORNER_R and abs(y - cy) <= CRT_CORNER_R:
            return (x - cx) ** 2 + (y - cy) ** 2 <= CRT_CORNER_R ** 2
    return False


def is_outside_squircle(x: int, y: int, size: int) -> bool:
    """Whether (x, y) is outside the canvas squircle (Apple HIG)."""
    if SQUIRCLE_RADIUS < x < size - SQUIRCLE_RADIUS:
        return False
    if SQUIRCLE_RADIUS < y < size - SQUIRCLE_RADIUS:
        return False
    r = SQUIRCLE_RADIUS
    for cx, cy in [
        (r, r),
        (size - r - 1, r),
        (r, size - r - 1),
        (size - r - 1, size - r - 1),
    ]:
        if abs(x - cx) <= r and abs(y - cy) <= r:
            return (x - cx) ** 2 + (y - cy) ** 2 > r ** 2
    return False


def in_any_bbox(x: int, y: int, bboxes: list) -> bool:
    for (x0, y0, x1, y1) in bboxes:
        if x0 <= x <= x1 and y0 <= y <= y1:
            return True
    return False


def retouch(src_path: Path, dst_path: Path) -> int:
    src = Image.open(src_path)
    if src.size != (1024, 1024):
        print(f"FAIL: source must be 1024x1024, got {src.size}")
        return 1
    if src.mode != "RGB":
        print(f"FAIL: source must be RGB (legacy), got mode={src.mode}")
        return 1

    src_rgb = src.load()

    out = Image.new("RGBA", src.size, (0, 0, 0, 0))
    out_px = out.load()

    bg_count = crt_count = monkey_kept = chevron_kept = discarded = 0

    # First pass — classify every pixel.
    for y in range(1024):
        for x in range(1024):
            if is_outside_squircle(x, y, 1024):
                out_px[x, y] = (0, 0, 0, 0)
                continue
            r, g, b = src_rgb[x, y]
            max_ch = max(r, g, b)
            if max_ch <= 5:
                # Near-black → unified black everywhere.
                out_px[x, y] = (*UNIFIED_BLACK, 255)
                if is_inside_crt_rect(x, y):
                    crt_count += 1
                else:
                    bg_count += 1
                continue
            # Visible content. Inside a keep bbox → preserve.
            if in_any_bbox(x, y, GT_KEEP_BBOXES):
                out_px[x, y] = (r, g, b, 255)
                # Track chevron vs monkey for logging.
                if 220 <= x <= 314 and 760 <= y <= 808:
                    chevron_kept += 1
                else:
                    monkey_kept += 1
            else:
                # Discard — these were the original outline + L-flange
                # corners. The clean PIL stroke below defines the border.
                out_px[x, y] = (*UNIFIED_BLACK, 255)
                discarded += 1

    # Second pass — draw the clean rounded-rectangle CRT border on a
    # separate layer, with the monkey area zeroed out so the stroke
    # never paints on top of the monkey.
    stroke_layer = Image.new("RGBA", src.size, (0, 0, 0, 0))
    sd = ImageDraw.Draw(stroke_layer)
    sd.rounded_rectangle(
        (CRT_X0, CRT_Y0, CRT_X1, CRT_Y1),
        radius=CRT_CORNER_R,
        outline=(*CRT_BORDER_RGB, 255),
        width=CRT_BORDER_WIDTH,
    )
    # Mask out the monkey area so the stroke doesn't paint over fur.
    sd.rectangle(GT_KEEP_BBOXES[1], fill=(0, 0, 0, 0))
    out = Image.alpha_composite(out, stroke_layer)

    out.save(dst_path, "PNG")
    print(f"PASS: wrote {dst_path}")
    print(f"  unified-black BG strips:        {bg_count}")
    print(f"  unified-black CRT interior:     {crt_count}")
    print(f"  monkey pixels preserved:        {monkey_kept}")
    print(f"  >> pixels preserved:            {chevron_kept}")
    print(f"  original-outline pixels dropped:{discarded}")
    print(f"  clean CRT stroke:               {CRT_BORDER_WIDTH}px #{CRT_BORDER_RGB[0]:02x}{CRT_BORDER_RGB[1]:02x}{CRT_BORDER_RGB[2]:02x} radius={CRT_CORNER_R}px")
    print(f"  squircle radius:                {SQUIRCLE_RADIUS}px")
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 3:
        print("Usage: python3 scripts/retouch_source_icon.py <src.png> <dst.png>")
        sys.exit(2)
    sys.exit(retouch(Path(sys.argv[1]), Path(sys.argv[2])))
