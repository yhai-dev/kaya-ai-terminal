#!/usr/bin/env python3
"""Post-process an AI-generated kaya icon to satisfy spec §3.

The AI generator (mmx image-01) tends to draw the squircle as a dark navy
fill within an off-white canvas. We need to flip that off-white region to
alpha=0 so corners/sides become transparent — the squircle's silhouette
visible against the macOS Launchpad / dock background.

Usage:
    python3 scripts/postprocess_ai_icon.py <input.jpg|input.png> <output.png>
"""
from __future__ import annotations
import sys
import warnings
from pathlib import Path

warnings.filterwarnings("ignore", category=DeprecationWarning)
from PIL import Image

# Spec §3: threshold for "outside the squircle" — pure-white canvas.
# Threshold chosen so any pixel with all RGB channels >= 240 (i.e. a near-
# white canvas color) becomes alpha=0. Interior content (navy BG ~#262d35,
# monkey tan ~#f7c07f) has at least one channel well below 240, so they
# survive unaffected.
WHITE_THRESHOLD = 240


def postprocess(input_path: Path, output_path: Path) -> int:
    im = Image.open(input_path).convert("RGB")
    w, h = im.size

    if w != 1024 or h != 1024:
        print(f"FAIL: input must be 1024x1024, got {w}x{h}")
        return 1

    rgba = im.convert("RGBA")
    pixels = list(rgba.getdata())
    out_pixels = []
    transparent_count = 0
    for (r, g, b, _a) in pixels:
        if r >= WHITE_THRESHOLD and g >= WHITE_THRESHOLD and b >= WHITE_THRESHOLD:
            out_pixels.append((r, g, b, 0))
            transparent_count += 1
        else:
            out_pixels.append((r, g, b, 255))
    rgba.putdata(out_pixels)
    rgba.save(output_path, "PNG")

    total = len(pixels)
    pct = transparent_count / total * 100
    print(f"PASS: wrote {output_path}")
    print(f"  {transparent_count}/{total} pixels ({pct:.1f}%) set to alpha=0")
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 3:
        print("Usage: python3 scripts/postprocess_ai_icon.py <input> <output.png>")
        sys.exit(2)
    sys.exit(postprocess(Path(sys.argv[1]), Path(sys.argv[2])))
