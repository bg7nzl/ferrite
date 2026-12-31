#!/usr/bin/env python3
"""The FT8 map's world data (FT8MAP-5, FT8MAP-7, FT8MAP-8): from Natural Earth's 1:110m land polygons,

    python3 tools/mkworld.py [--src assets/world/ne_110m_land.geojson] --out OUT_DIR/ft8map_data.rs
    python3 tools/mkworld.py [--src assets/world/ne_110m_land.geojson] --bin OUT/ftx-map.bin

writes three statics for `screens/ftx_map_data.rs` to include:

  LAND    720 x 360, 1 bit/px, equirectangular: the great-circle view's land mask.
  MERC    240 x 235, 1 bit/px, Mercator with latitude clamped to ±84°: the fixed world map.
  MERC_Y  361 bytes, latitude -90..90 in 0.5° steps, to the Mercator bitmap's row.

`--bin` writes the SPI part `ftx-map.bin` (layout.rs FTX_MAP): a 16-byte header (magic FMAP, version 1, CRC-32 of
the body) and the three tables in that order.

Everything is rasterised at 4x and thresholded at 50 % coverage, so a 1 px coast is the sea/land boundary.
The source is Natural Earth, public domain; see assets/world/README.md.

The build (crates/ferrite-app/build.rs) calls this; a missing Python 3 or Pillow fails the build rather than
producing empty data.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import struct
import sys
import zlib

try:
    from PIL import Image, ImageDraw
except ImportError as e:  # pragma: no cover - the build's hard dependency
    sys.exit(f"mkworld.py: Pillow is required ({e})")

LAND_W, LAND_H = 720, 360
MERC_W, MERC_H = 240, 235
SUP = 4
MERC_LAT = 84.0


def merc(lat_deg: float) -> float:
    lat = math.radians(lat_deg)
    return math.log(math.tan(math.pi / 4 + lat / 2))


MERC_M = merc(MERC_LAT)


def load_rings(path: str):
    """Every polygon ring as (outer, [holes]) of (lon, lat) lists."""
    with open(path, "r", encoding="utf-8") as f:
        doc = json.load(f)
    polys = []
    for feat in doc.get("features", []):
        geom = feat.get("geometry") or {}
        typ = geom.get("type")
        coords = geom.get("coordinates") or []
        if typ == "Polygon":
            groups = [coords]
        elif typ == "MultiPolygon":
            groups = coords
        else:
            continue
        for poly in groups:
            if not poly:
                continue
            rings = []
            for ring in poly:
                pts = [(float(p[0]), float(p[1])) for p in ring if len(p) >= 2]
                if len(pts) >= 3:
                    rings.append(pts)
            if rings:
                polys.append((rings[0], rings[1:]))
    return polys


def unwrap(ring):
    """A ring with each longitude within 180° of the one before, so a date-line crossing is one long way round
    and can be drawn at -360, 0 and +360."""
    out = []
    prev = None
    for lon, lat in ring:
        if prev is not None:
            while lon - prev > 180.0:
                lon -= 360.0
            while lon - prev < -180.0:
                lon += 360.0
        out.append((lon, lat))
        prev = lon
    return out


def equirect(lon, lat, w, h):
    return ((lon + 180.0) / 360.0 * (w - 1), (90.0 - lat) / 180.0 * (h - 1))


def mercator(lon, lat, w, h):
    la = max(-MERC_LAT, min(MERC_LAT, lat))
    m = merc(la)
    return ((lon + 180.0) / 360.0 * (w - 1), (1.0 - (m + MERC_M) / (2.0 * MERC_M)) * (h - 1))


def rasterise(polys, w, h, project):
    img = Image.new("L", (w * SUP, h * SUP), 0)
    draw = ImageDraw.Draw(img)
    W, H = w * SUP, h * SUP
    for outer, holes in polys:
        # A ring that reaches a pole already closes along the map's bottom (its -90 edge runs from +180 to
        # -180). Unwrapping that would move the edge to +180 and lose the cap; draw it once, as written.
        polar = any(abs(lat) >= 89.0 for _, lat in outer)
        ring = outer if polar else unwrap(outer)
        shifts = (0.0,) if polar else (-720.0, -360.0, 0.0, 360.0, 720.0)
        for shift in shifts:
            pts = [project(lon + shift, lat, W, H) for lon, lat in ring]
            if len(pts) >= 3:
                draw.polygon(pts, fill=255)
        for hole in holes:
            ring = hole if polar else unwrap(hole)
            for shift in shifts:
                pts = [project(lon + shift, lat, W, H) for lon, lat in ring]
                if len(pts) >= 3:
                    draw.polygon(pts, fill=0)
    small = img.resize((w, h), Image.Resampling.BOX)
    return small.tobytes()


def pack_bits(gray, w, h):
    out = bytearray(w * h // 8)
    for y in range(h):
        row = y * w
        for x in range(w):
            if gray[row + x] >= 128:
                i = row + x
                out[i >> 3] |= 0x80 >> (i & 7)
    return bytes(out)


def merc_y_table():
    out = []
    for i in range(361):
        lat = -90.0 + i * 0.5
        lat = max(-MERC_LAT, min(MERC_LAT, lat))
        m = merc(lat)
        y = round((1.0 - (m + MERC_M) / (2.0 * MERC_M)) * 234.0)
        out.append(max(0, min(234, y)))
    return bytes(out)


def rust_bytes(name: str, data: bytes) -> str:
    lines = [f"#[cfg_attr(target_os = \"none\", link_section = \".slow_rodata\")]"]
    lines.append(f"pub static {name}: [u8; {len(data)}] = [")
    for i in range(0, len(data), 24):
        lines.append("    " + ", ".join(f"0x{b:02X}" for b in data[i : i + 24]) + ",")
    lines.append("];")
    return "\n".join(lines)


def main() -> int:
    here = os.path.dirname(os.path.abspath(__file__))
    root = os.path.dirname(here)
    ap = argparse.ArgumentParser()
    ap.add_argument("--src", default=os.path.join(root, "assets", "world", "ne_110m_land.geojson"))
    ap.add_argument("--out")
    ap.add_argument("--bin")
    a = ap.parse_args()
    if not a.out and not a.bin:
        sys.exit("mkworld.py: --out or --bin")

    polys = load_rings(a.src)
    if not polys:
        sys.exit("mkworld.py: no land polygons in the source")
    land = pack_bits(rasterise(polys, LAND_W, LAND_H, equirect), LAND_W, LAND_H)
    merc_bits = pack_bits(rasterise(polys, MERC_W, MERC_H, mercator), MERC_W, MERC_H)
    ys = merc_y_table()
    assert len(land) == LAND_W * LAND_H // 8
    assert len(merc_bits) == MERC_W * MERC_H // 8
    assert len(ys) == 361

    body = land + merc_bits + ys
    if a.out:
        rs = ["// Generated by tools/mkworld.py. Do not edit.", ""]
        rs.append(rust_bytes("LAND", land))
        rs.append(rust_bytes("MERC", merc_bits))
        rs.append(rust_bytes("MERC_Y", ys))
        rs.append("#[allow(dead_code)]")
        rs.append(f"pub const LAND_CRC: u32 = 0x{zlib.crc32(land) & 0xFFFF_FFFF:08X};")
        rs.append("#[allow(dead_code)]")
        rs.append(f"pub const MERC_CRC: u32 = 0x{zlib.crc32(merc_bits) & 0xFFFF_FFFF:08X};")
        rs.append("#[allow(dead_code)]")
        rs.append(f"pub const MERC_Y_CRC: u32 = 0x{zlib.crc32(ys) & 0xFFFF_FFFF:08X};")
        rs.append("")
        os.makedirs(os.path.dirname(os.path.abspath(a.out)) or ".", exist_ok=True)
        with open(a.out, "w", encoding="utf-8") as f:
            f.write("\n".join(rs))
        print(f"mkworld: {len(land)} + {len(merc_bits)} + {len(ys)} bytes -> {a.out}")
    if a.bin:
        header = struct.pack("<4sHHII", b"FMAP", 1, 0, zlib.crc32(body) & 0xFFFF_FFFF, 0)
        os.makedirs(os.path.dirname(os.path.abspath(a.bin)) or ".", exist_ok=True)
        with open(a.bin, "wb") as f:
            f.write(header + body)
        print(f"mkworld: {len(header) + len(body)} bytes -> {a.bin}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
