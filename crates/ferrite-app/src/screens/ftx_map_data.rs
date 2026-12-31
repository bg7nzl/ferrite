//! The FT8 map's world data (FT8MAP-5, FT8MAP-7, FT8MAP-8), generated at build time by `tools/mkworld.py`
//! from `assets/world/ne_110m_land.geojson` (Natural Earth 1:110m land, public domain). Not committed: the
//! build fails instead of using empty data when Python 3 or Pillow is missing.

include!(concat!(env!("OUT_DIR"), "/ft8map_data.rs"));
