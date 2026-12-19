"""The boot crystal, packed for the logo SPI part (logo.rs).

    python3 tools/mkcrystal.py [boot.gif]

Reads the crystal GIF, keeps every 4th 40 ms frame and every hold, scales each one to the
112 px boot mark, and writes assets/boot/crystal.bin. Pixels near a frame's own corner
colour are the ground (index 0). The rest are bright (1) or dim (2). The radio colours
those three from the theme when it draws, so this file has no theme in it.

Body, little-endian: frame count u16, width u16, height u16, then one u16 byte-length
per frame, then the frames. A frame byte is (index << 6) | (len - 1): index 0-2, len 1-64.
Runs cross rows. The part's body must fit in 32736 bytes (32 KiB slot, 32 byte header).
"""
import os
import struct
import sys

from PIL import Image

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.path.join(HERE, "..", "assets", "boot", "crystal.bin")
DEFAULT_GIF = os.path.join(HERE, "..", "..", "boot.gif")
S = 112
BODY_MAX = 0x8000 - 32
ORANGE = (240, 160, 80)
TEAL = (48, 112, 128)


def classify(im):
    px = im.load()
    corners = [px[0, 0], px[S - 1, 0], px[0, S - 1], px[S - 1, S - 1]]
    out = []
    for y in range(S):
        for x in range(S):
            p = px[x, y]
            if min(sum((a - b) ** 2 for a, b in zip(p, c)) for c in corners) < 900:
                out.append(0)
                continue
            ro = sum((a - b) ** 2 for a, b in zip(p, ORANGE))
            rt = sum((a - b) ** 2 for a, b in zip(p, TEAL))
            out.append(1 if ro < rt else 2)
    return out


def rle(idx):
    out = []
    i = 0
    n = len(idx)
    while i < n:
        v = idx[i]
        j = i + 1
        while j < n and j - i < 64 and idx[j] == v:
            j += 1
        out.append((v << 6) | (j - i - 1))
        i = j
    return bytes(out)


def decode(buf):
    px = []
    for b in buf:
        px.extend([b >> 6] * ((b & 63) + 1))
    return px


def main():
    src = Image.open(sys.argv[1] if len(sys.argv) > 1 else DEFAULT_GIF)
    raw = []
    for i in range(src.n_frames):
        src.seek(i)
        d = src.info.get("duration") or 40
        fr = src.convert("RGB").resize((S, S), Image.Resampling.BOX)
        raw.append((d, classify(fr)))
    frames = []
    step = 0
    for d, px in raw:
        if d == 40:
            if step % 4 == 0:
                frames.append(px)
            step += 1
        else:
            frames.append(px)
    packed = []
    for i, px in enumerate(frames):
        b = rle(px)
        got = decode(b)
        if got != px:
            raise SystemExit(f"frame {i} did not round-trip")
        if any(px[y * S + x] != 0 for y, x in ((0, 0), (0, S - 1), (S - 1, 0), (S - 1, S - 1))):
            raise SystemExit(f"frame {i} corner is ink")
        packed.append(b)
    n = len(packed)
    blob = struct.pack("<HHH", n, S, S)
    blob += struct.pack("<" + "H" * n, *(len(b) for b in packed))
    blob += b"".join(packed)
    if len(blob) > BODY_MAX:
        raise SystemExit(f"{len(blob)} bytes, the logo part holds {BODY_MAX}")
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    with open(OUT, "wb") as f:
        f.write(blob)
    counts = [(px.count(1), px.count(2), px.count(0)) for px in frames]
    mid = max(range(n), key=lambda i: min(counts[i][0], counts[i][1]))
    print(f"frames {n}  body {len(blob)}  left {BODY_MAX - len(blob)}")
    for i in (0, mid, n - 1):
        bright, dim, bg = counts[i]
        print(f"  frame {i}: bright {bright} dim {dim} bg {bg}")


if __name__ == "__main__":
    main()
