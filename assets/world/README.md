# World map source

`ne_110m_land.geojson` is Natural Earth 1:110m Physical Vectors → land, from
<https://github.com/nvkelso/natural-earth-vector/blob/master/geojson/ne_110m_land.geojson>.

- Version: the current `master` file, downloaded 2026-12-06.
- Size: 138,160 bytes.
- SHA-256: `9e0729ee253ca7d7a5c4ae9395fb1902264c5377c52e224d13dd85010e2835d9`.
- Licence: public domain (<https://www.naturalearthdata.com/about/terms-of-use/>).

`tools/mkworld.py` reads it at build time and writes the FT8 map's `LAND`, `MERC` and `MERC_Y` statics.
