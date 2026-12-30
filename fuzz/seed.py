"""Seed libFuzzer near the scan thresholds without waiting for inputs to grow."""

from pathlib import Path
from struct import pack


corpus = Path(__file__).parent / "corpus" / "triangulate"
corpus.mkdir(parents=True, exist_ok=True)

# One byte per hole offset, then little-endian coordinate pairs.
for count in (18, 22, 160, 162, 256):
    width = count // 2
    ring = [(x, -16 - x % 3) for x in range(width)]
    ring += [(x, 16 + x % 5) for x in reversed(range(width))]
    for mode, fmt in enumerate(("<bb", "<bb", "<ff", "<dd")):
        data = bytes([mode]) + b"".join(pack(fmt, x, y) for x, y in ring)
        (corpus / f"ring-{count}-{mode}").write_bytes(data)

points = [(-100, -100), (100, -100), (100, 100), (-100, 100)]
offsets = []
for x in range(-80, 81, 40):
    offsets.append(len(points))
    points.extend([(x, -8), (x, 8), (x + 8, 8), (x + 8, -8)])
header = bytes([len(offsets) << 4, *offsets])
(corpus / "holes").write_bytes(header + b"".join(pack("<bb", x, y) for x, y in points))
