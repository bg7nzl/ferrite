# FT8/FT4 transmit spurs reduced

FT8/FT4 transmit spurs have been reduced. Measured on 144.170 MHz, 2.4 MHz IQ recordings:

| Metric | Before (low power) | Now low | Now mid | Now high |
|---|---:|---:|---:|---:|
| Relock spur peak | -7.5 dB | -16.2 dB | -21.0 dB | -13.2 dB |
| Out-of-band, +/-200 Hz | -25.9 dBc | -34.5 dBc | -37.3 dBc | -33.3 dBc |
| Out-of-band, +/-500 Hz | -34.1 dBc | -43.0 dBc | -47.1 dBc | -40.1 dBc |
| Out-of-band, +/-1 kHz | -40.3 dBc | -49.0 dBc | -52.3 dBc | -46.0 dBc |
| 99% occupied bandwidth | 340 Hz | 164 Hz | 152 Hz | 164 Hz |
| jt9 SNR | +17 dB | +26 dB | +30 dB | +23 dB |

- Most of the testing was done at low power; mid and high power were each measured at a single setting.
- Out-of-band spurs: about 9 dB lower at low power, about 13 dB at mid power, about 6 dB at high power.
- Close in at +/-100 Hz the improvement is only 2-3 dB at every power level; most of the gain is beyond +/-200 Hz.
- Occupied bandwidth is halved (340 Hz to about 160 Hz).
- Average power is about 0.6 dB lower (compared within the same low-power recording).
- No settings to change; it takes effect with the firmware update.

## Source data

Full analysis report: `ft4_spurs_analysis_131539.7z`

SHA-256: `90435351bc196e6283ff6baa60b975127d863be1e75f2664b95b58d887acc143`
