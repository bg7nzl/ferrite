#!/usr/bin/env python3
"""APRS-56.7 (ferrite#566): registers that tasks at different priorities change go through `hal::modify_shared`.

ADC1's CTRL2 and the APB1 and APB2 clock enables (and a UART's enable register, `u.en_reg`) are changed by the DSP
task (priority 6, the capture), the Radio task (7, the sensors, the tone) and thread mode (the backlight, the
UARTs). A plain `modify` (read, change, write) interrupted by a higher priority's change writes the old value back:
the capture's trigger or its timer's clock undone, APRS deaf until a restart. This fails on any plain `modify` of
them in firmware/src; `modify_shared` holds interrupts off between the read and the write.

  python3 tools/regcheck.py [TREE]   # "regcheck: ok ..." or the lines to change, exit 1
"""
import pathlib
import re
import sys

ROOT = pathlib.Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else pathlib.Path(__file__).resolve().parent.parent
SRC = ROOT / "firmware/src"
SHARED = ("ADC_CTRL2", "CRM_APB1EN", "CRM_APB2EN", "u.en_reg")
PLAIN = re.compile(r"(?<![a-z_])modify\(\s*(" + "|".join(re.escape(r) for r in SHARED) + r")\b")
SHARED_WRITE = re.compile(r"(?<![a-z_])modify_shared\(")
DEFINITION = re.compile(r"\bfn\s+modify_shared\(")


def main():
    bad, n = [], 0
    for f in sorted(SRC.rglob("*.rs")):
        for i, line in enumerate(f.read_text().splitlines(), 1):
            code = line.split("//")[0]
            if SHARED_WRITE.search(code) and not DEFINITION.search(code):
                n += 1
            if PLAIN.search(code):
                bad.append(f"  {f.relative_to(ROOT)}:{i}: {line.strip()}")
    if bad:
        print("regcheck: shared registers changed with a plain modify (use hal::modify_shared, APRS-56.7):")
        print("\n".join(bad))
        return 1
    print(f"regcheck: ok ({n} changes of shared registers, each through modify_shared)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
