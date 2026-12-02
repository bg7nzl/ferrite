# uft8

**FT8 protocol core for microcontrollers: CRC-14, LDPC(174, 91) and the 79-tone frame.**

uft8 turns a 77-bit payload into FT8 channel symbols, and folds soft bits back into a CRC-checked
payload. It is `no_std`, allocates nothing, and uses integers only.

- [`message`](src/message.rs): 77-bit text. Standard calls, `/R` and `/P`, nonstandard calls, free text
  and telemetry. Fixed buffers, no allocation.
- [`hash`](src/hash.rs): the 22-bit callsign hash and a 16-deep ring (242 bytes). Omit it with `NoHash`.
- [`crc`](src/crc.rs): CRC-14, polynomial `0x2757`, over the 77-bit payload zero-extended to 82 bits.
- [`encode`](src/encode.rs): the (174, 91) generator and the `S7 D29 S7 D29 S7` tone frame, Gray-mapped.
- [`ldpc`](src/ldpc.rs): a 930-byte scaled min-sum decoder and the 8-FSK Gray soft demapper. A positive
  LLR favours bit 0.
- [`stream`](src/stream.rs): streaming receiver. `24 kHz` or `12 kHz` or `6.4 kHz` PCM goes in;
  CRC-checked payloads come out. First-block Costas search, 24 soft tracks, early LDPC at symbol
  71. Static size fits Ferrite's `13 KiB` decoder slot.
- [`waterfall`](src/waterfall.rs): batch receiver for one 15 s slot. `udsp` complex baseband
  (`FrontEnd<64>` at 1,600 Hz; Zoom2x then a 12-tap 2:1 baseband decimator), a 178×128 4-bit
  companded waterfall, and a 21-symbol Costas search. Capture DSP and the LDPC decoder share one
  scratch union. Same 13 KiB slot.

Part of [udigimodes](../../README.md), digital-mode libraries for microcontrollers. Written for
[Ferrite](../../README.md), free firmware for the Radtel RT-950 Pro handheld.

Status: **prototype, 0.1**. Checked against the FT8 reference vectors (CRC, 174 codeword bits, tone
map) and against injected bit errors. Not yet run on a radio.
