#!/usr/bin/env python3
"""Verify a kaya icon source PNG satisfies the spec §3 acceptance criteria.

Usage:  python3 scripts/verify_icon_source.py <path-to-source.png>

Exit code: 0 if all checks pass, 1 if any fail.

Checks (from docs/superpowers/specs/2026-07-02-kaya-app-icon-redesign-design.md §3,
updated 2026-07-03 per user direction to allow Terminal.app-style pure-black):
  1. Dimensions exactly 1024 x 1024
  2. Mode is RGBA (alpha channel exists so corners can be alpha=0)
  3. 4 corners are fully transparent (alpha=0) — squircle drawn into the canvas
  4. Safe-area respected — no prominent content within 100px of any edge
  5. BG not pure-white (max RGB channel < 250 — main delivery is the dark variant)

Pure white is disallowed because the LIGHT variant ships as a separate file
(kaya-icon-1024-bg-light.png). The main delivery is the DARK variant.
"""
from __future__ import annotations
import sys
import warnings
from pathlib import Path

# Pillow 14 deprecation noise for getdata() — not actionable for a focused
# read-only verification script, suppress until the upstream migration
# (target 2027-10-15) actually ships.
warnings.filterwarnings("ignore", category=DeprecationWarning)
from PIL import Image


def verify(path: Path) -> int:
    failures: list[str] = []

    # Check 1: file exists + decodes as PNG
    try:
        im = Image.open(path)
    except Exception as e:
        print(f"FAIL: cannot open {path}: {e}")
        return 1

    # Check 2: dimensions == 1024 x 1024
    if im.size != (1024, 1024):
        failures.append(f"dimensions must be 1024x1024, got {im.size}")
    else:
        print("PASS: dimensions 1024x1024")

    # Check 3: mode is RGBA
    if im.mode != "RGBA":
        failures.append(f"mode must be RGBA, got {im.mode}")
    else:
        print("PASS: mode RGBA")

    # Check 4: 4 corners are fully transparent (alpha=0)
    w, h = im.size
    if im.mode == "RGBA":
        corner_pts = [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)]
        bad_corners = [p for p in corner_pts if im.getpixel(p)[3] != 0]
        if bad_corners:
            samples = [str((p, im.getpixel(p))) for p in bad_corners]
            failures.append(
                f"corners must have alpha=0 (squircle drawn in); "
                f"non-transparent corners: {samples}"
            )
        else:
            print("PASS: 4 corners alpha=0 (squircle drawn in)")

    # Check 5: not pure-white BG — sample the 100px margin ring, skip alpha=0.
    if im.mode in ("RGB", "RGBA"):
        ring_samples = []
        for box in ((0, 0, w, 100), (0, h - 100, w, h), (0, 0, 100, h), (w - 100, 0, w, h)):
            if im.mode == "RGBA":
                ring_samples.extend(
                    p[:3] for p in im.crop(box).getdata() if p[3] > 0
                )
            else:
                ring_samples.extend(im.crop(box).getdata())
        if not ring_samples:
            print("PASS: BG not pure-white (margin ring fully transparent)")
        else:
            ring_max = max(max(p) for p in ring_samples)
            if ring_max >= 250:
                failures.append(
                    f"BG appears pure white (margin-ring max channel={ring_max}); "
                    f"main delivery is the dark variant"
                )
            else:
                print(f"PASS: BG not pure-white (margin-ring max channel={ring_max})")

    # Check 6: safe-area — sample the 100px margin ring. Distinguish logo
    # content from squircle anti-aliasing via saturation: AA pixels are
    # gray (R≈G≈B) because they're a blend of BG color and the white
    # canvas; logo content is a saturated color (max(R,G,B) - min(R,G,B)
    # high) far from the BG color. Filter AA out by requiring both
    # saturation >= 20 and color-distance-from-BG >= 30.
    if im.mode == "RGBA":
        # Find BG color from the canvas's most-common opaque color — it's
        # the dominant squircle fill, often dark navy.
        opaque_canvas = [
            (p[0], p[1], p[2]) for p in im.getdata() if p[3] > 0
        ]
        if not opaque_canvas:
            print("PASS: safe-area (no opaque pixels in canvas)")
        else:
            from collections import Counter
            quant_canvas = [(p[0] // 16, p[1] // 16, p[2] // 16) for p in opaque_canvas]
            mode_q = Counter(quant_canvas).most_common(1)[0][0]
            bg_color = (mode_q[0] * 16 + 8, mode_q[1] * 16 + 8, mode_q[2] * 16 + 8)

            def is_content_pixel(p):
                r, g, b, a = p
                if a < 128:
                    return False
                sat = max(r, g, b) - min(r, g, b)
                if sat < 20:
                    return False  # gray = AA blend, not content
                dist = max(abs(r - bg_color[0]), abs(g - bg_color[1]), abs(b - bg_color[2]))
                if dist < 30:
                    return False  # too close to BG
                return True

            # Sample the FULL 100px margin ring (including corners — the
            # saturation filter handles AA there).
            ring_top = im.crop((0, 0, w, 100))
            ring_bot = im.crop((0, h - 100, w, h))
            ring_left = im.crop((0, 0, 100, h))
            ring_right = im.crop((w - 100, 0, w, h))

            content_pixels = 0
            ring_opaque = 0
            for crop in (ring_top, ring_bot, ring_left, ring_right):
                for p in crop.getdata():
                    if p[3] > 0:
                        ring_opaque += 1
                    if is_content_pixel(p):
                        content_pixels += 1

            total_ring = (w * 100) * 2 + (100 * h) * 2
            if content_pixels > total_ring * 0.01:
                failures.append(
                    f"safe-area violated: {content_pixels} saturated content "
                    f"pixels in 100px margin ring (>1% of {total_ring} ring "
                    f"pixels) — keep logo content inside central 824x824"
                )
            else:
                print(
                    f"PASS: safe-area respected "
                    f"({content_pixels} content pixels / {ring_opaque} opaque "
                    f"in 100px margin ring, BG={bg_color})"
                )

    if failures:
        print()
        print(f"FAIL: {len(failures)} check(s) failed:")
        for f in failures:
            print(f"  - {f}")
        return 1
    print()
    print("PASS: all acceptance checks (5/5)")
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 2:
        print("Usage: python3 scripts/verify_icon_source.py <path-to-source.png>")
        sys.exit(2)
    sys.exit(verify(Path(sys.argv[1])))
