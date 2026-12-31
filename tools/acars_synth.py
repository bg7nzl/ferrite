#!/usr/bin/env python3
"""Synthetic ACARS audio (ACARS-11, ferrite#853): bursts as the radio's AM receiver gives them, for the decoder's tests.

Each burst is a real frame (random aircraft, flight, label and text; parity and CRC-16/KERMIT as sent: pre-key ones,
`+*` SYN SYN SOH, the frame, CRC, DEL) as continuous-phase MSK on 1200 and 2400 Hz, through a 300-3000 Hz voice band,
with white noise at a set SNR (signal power over noise power in the voice band) and optionally:
  --flutter HZ     the amplitude fading at HZ (an aircraft's propeller or a moving reflector), 60 % deep
  --wobble DEG     the carrier's phase wandering slowly, up to DEG degrees
  --offset HZ      both tones off by HZ (the aircraft's modem clock)
  --jumps N        N bursts with the phase jumping half a turn mid-frame (a polarity slip, every bit after it inverted)
Writes 16-bit mono WAV (16 kHz by default, as `audio --raw`) and prints each burst's frame text.

  tools/acars_synth.py OUT.wav --bursts 40 --snr 8 [--seed 1] [--rate 16000] [...]
"""
import argparse
import math
import random
import struct
import wave

ETX, ETB, STX, SOH, SYN, NAK, DEL = 0x03, 0x17, 0x02, 0x01, 0x16, 0x15, 0x7F


def parity(c):
    c &= 0x7F
    return c | 0x80 if bin(c).count("1") % 2 == 0 else c


def crc16(data):
    c = 0
    for b in data:
        c ^= b
        for _ in range(8):
            c = (c >> 1) ^ 0x8408 if c & 1 else c >> 1
    return c


AIRLINES = ["AC", "WS", "UA", "AA", "DL", "BR", "CX", "NH", "QF", "BA", "LH", "AS"]
WORDS = ["POS", "ETA", "FUEL", "WX", "REQ", "CLR", "GATE", "OUT", "OFF", "ON", "IN", "ALT", "SPD", "HDG", "TEMP",
         "WIND", "RWY", "DEP", "ARR", "CYVR", "KSEA", "KSFO", "RJTT", "RCTP", "N49", "W123"]


def frame(rng):
    """One downlink block's bytes after SOH (with parity), and its text for the log."""
    reg = "." + rng.choice("CNB") + "-" + "".join(rng.choice("ABCDEFGHJKLMNPQRSTUVWXYZ") for _ in range(4))
    label = rng.choice(["H1", "5Z", "10", "Q0", "_d", "80", "B6"])
    block = str(rng.randint(1, 9))
    msgno = "M%02d%s" % (rng.randint(1, 99), rng.choice("ABC"))
    flight = rng.choice(AIRLINES) + "%04d" % rng.randint(1, 9999)
    words = " ".join(rng.choice(WORDS) + (str(rng.randint(0, 999)) if rng.random() < 0.5 else "") for _ in range(rng.randint(2, 30)))
    text = (msgno + flight + words)[:220]
    body = [ord("2")] + [ord(c) for c in reg[:7].ljust(7, ".")] + [NAK] + [ord(c) for c in label] + [ord(block), STX]
    body += [ord(c) for c in text] + [ETX]
    body = [parity(c) for c in body]
    c = crc16(body)
    return body + [c & 0xFF, c >> 8, DEL], text


def bits(frame_bytes, prekey):
    """The burst's data bits, least significant first."""
    out = []
    for b in [0xFF] * prekey + [parity(ord("+")), parity(ord("*")), SYN, SYN, SOH] + frame_bytes:
        out += [(b >> i) & 1 for i in range(8)]
    return out


class Band:
    """A 300-3000 Hz band-pass: two first-order high-pass and two low-pass sections."""

    def __init__(self, rate):
        self.a_hp = math.exp(-2 * math.pi * 300 / rate)
        self.a_lp = math.exp(-2 * math.pi * 3000 / rate)
        self.s = [0.0] * 6

    def __call__(self, x):
        s = self.s
        y = x
        for k in (0, 2):  # high-pass: y = a (y1 + x - x1)
            hp = self.a_hp * (s[k] + y - s[k + 1])
            s[k + 1], s[k] = y, hp
            y = hp
        for k in (4, 5):
            s[k] = s[k] + (1 - self.a_lp) * (y - s[k])
            y = s[k]
        return y


def burst_audio(data, rate, rng, a):
    spb = rate / 2400.0
    n = int(len(data) * spb)
    prev, ph, out = 1, rng.random() * 2 * math.pi, []
    jump = int((8 * (a.prekey + 5) + rng.randint(8 * 14, len(data) - 8 * (a.prekey + 5) - 24)) * spb) if a.jump_this else -1
    wob_f, wob_p = rng.uniform(0.3, 1.5), rng.random() * 2 * math.pi
    fl_p = rng.random() * 2 * math.pi
    for i in range(n):
        d = data[int(i / spb)]
        f = (1200.0 if d != prev else 2400.0) + a.offset
        if int((i + 1) / spb) != int(i / spb):
            prev = d
        ph += 2 * math.pi * f / rate
        if i == jump:
            ph += math.pi
        p = ph + math.radians(a.wobble) * math.sin(2 * math.pi * wob_f * i / rate + wob_p)
        amp = 1.0 - (0.6 * (0.5 + 0.5 * math.sin(2 * math.pi * a.flutter * i / rate + fl_p)) if a.flutter else 0.0)
        out.append(amp * math.sin(p))
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("out")
    ap.add_argument("--bursts", type=int, default=40)
    ap.add_argument("--snr", type=float, default=10.0, help="dB in the voice band")
    ap.add_argument("--rate", type=int, default=16000)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--prekey", type=int, default=16)
    ap.add_argument("--flutter", type=float, default=0.0)
    ap.add_argument("--wobble", type=float, default=0.0)
    ap.add_argument("--offset", type=float, default=0.0)
    ap.add_argument("--jumps", type=int, default=0)
    a = ap.parse_args()
    rng = random.Random(a.seed)
    band = Band(a.rate)
    sig, texts = [], []
    gap = [0.0] * int(0.25 * a.rate)
    for k in range(a.bursts):
        fb, text = frame(rng)
        texts.append(text)
        a.jump_this = k < a.jumps
        sig += gap + burst_audio(bits(fb, a.prekey), a.rate, rng, a)
    sig += gap
    # the noise: white, band-limited like the signal, scaled to the SNR over the bursts' power
    p_sig = sum(x * x for x in sig if x) / max(1, sum(1 for x in sig if x))
    noise = [rng.gauss(0, 1) for _ in sig]
    nb = Band(a.rate)
    noise = [nb(x) for x in noise]
    p_noise = sum(x * x for x in noise) / len(noise)
    g = math.sqrt(p_sig / p_noise / 10 ** (a.snr / 10))
    mix = [band(s) + g * n for s, n in zip(sig, noise)]
    peak = max(abs(x) for x in mix) or 1.0
    scale = 0.7 * 32767 / peak
    with wave.open(a.out, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(a.rate)
        w.writeframes(b"".join(struct.pack("<h", int(x * scale)) for x in mix))
    for t in texts:
        print(t)


if __name__ == "__main__":
    main()
