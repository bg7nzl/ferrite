"""An SSTV picture slot read from the radio over the cable (DATA_READ, LINK-59; read only), saved as a PNG; with no
SLOT, every slot's header (SSTV-4.3).

  sstvslot.py PORT [SLOT OUT.png]

Layout 4 stores three 21-sector slots: slot 0 is a picture to send (8-bit palette indexes, with its 256-entry
RGB565 palette after the header), slots 1 and 2 are received pictures in RGB332.
"""
import os, struct, sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
from ferrite_link import Link, Port  # noqa: E402

BASE, SLOT_LEN, PIXELS, W = 0x1C2000, 21 * 4096, 4096, 320
HEADER, PALETTE = 64, 256 * 2
FORMAT, RGB332, INDEXED = 2, 1, 2
MODES = {8: "Robot 36", 44: "Martin M1", 60: "Scottie S1", 99: "PD90", 95: "PD120", 0: "-"}


def header(link, s):
    b = link.data_read(BASE + s * SLOT_LEN, HEADER)
    if b[:4] != b"SSTV" or b[4] != FORMAT:
        return None
    kind, vis, flags, pixels = b[5], b[6], b[7], b[40]
    if pixels not in (RGB332, INDEXED) or (kind == 2) != (pixels == INDEXED) or kind not in (1, 2):
        return None
    lines, = struct.unpack("<H", b[10:12])
    utc, freq, = struct.unpack("<II", b[12:20])
    name = b[20:36].split(b"\0")[0].split(b"\xff")[0].decode(errors="replace")
    seq, = struct.unpack("<I", b[36:40])
    return dict(kind={1: "received", 2: "to send"}.get(kind, kind), mode=MODES.get(vis, vis), complete=not flags & 1,
                lines=None if lines == 0xFFFF else lines, freq=freq * 10 / 1e6 if freq else None, name=name, seq=seq,
                utc=utc, pixels={RGB332: "RGB332", INDEXED: "palette"}[pixels])


def rgb565(v):
    r, g, b = v >> 11, v >> 5 & 63, v & 31
    return r << 3 | r >> 2, g << 2 | g >> 4, b << 3 | b >> 2


def main():
    link = Link(Port(sys.argv[1]))
    link.hello(b"sstvslot.py")  # the cable to the link first (TERM-2), as ferrite_link.py does
    if len(sys.argv) < 3:
        for s in range(3):
            print(s, header(link, s))
        return
    s, out = int(sys.argv[2]), sys.argv[3]
    h = header(link, s)
    print(h)
    lines = (h or {}).get("lines") or 256
    raw = bytearray()
    a, end = BASE + s * SLOT_LEN + PIXELS, BASE + s * SLOT_LEN + PIXELS + lines * W
    while a < end:
        n = min(232, end - a)
        raw += link.data_read(a, n)
        a += n
    palette = None
    if h and h["pixels"] == "palette":
        palette = bytearray()
        at = BASE + s * SLOT_LEN + HEADER
        while len(palette) < PALETTE:
            n = min(232, PALETTE - len(palette))
            palette += link.data_read(at + len(palette), n)
    from PIL import Image
    px = bytearray()
    for i, c in enumerate(raw):
        if palette is None:
            v = c
            r, g, b = (v >> 5) & 7, (v >> 2) & 7, v & 3
            px += bytes((r * 255 // 7, g * 255 // 7, b * 255 // 3))
        else:
            v = palette[2 * c] | palette[2 * c + 1] << 8
            px += bytes(rgb565(v))
    Image.frombytes("RGB", (W, lines), bytes(px)).save(out)
    print(out, lines, "lines")


main()
