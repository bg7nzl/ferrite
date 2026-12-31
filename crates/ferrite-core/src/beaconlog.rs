//! APRS beacons sent with a real GPS fix, packed into 64 bits (`RawRing` records in `layout::BEACON_LOG`).
//!
//! ```text
//! 63..38  time slot: (utc_s - 1_798_156_800) / 5  26 bits (5 s steps from 2026-12-25 00:00 UTC)
//! 37..19  latitude:  ((lat_e7 + 900_000_000) + 2^11) >> 12   19 bits
//! 18..0   longitude: ((lon_e7 + 1_800_000_000) + 2^12) >> 13  19 bits
//! ```
//!
//! All ones in the time slot (`0x3FF_FFFF`) is never written: it is the erased record's value. Lat/lon steps are
//! 0.0004096° (~45 m) and 0.0008192° (~85 m × cos lat), rounded to the nearest cell.

/// 2026-12-25 00:00:00 UTC, seconds.
pub const EPOCH_S: u64 = 1_798_156_800;
/// Time slots (26 bits); the last value is reserved for erased flash.
const TIME_MAX: u64 = (1 << 26) - 1;
const COORD_MAX: u64 = (1 << 19) - 1;

/// Packs a beacon at `utc_ms` and position (`degrees × 1e7`) into its 64-bit record. None when the time is before
/// the epoch or past the 26-bit range.
pub fn encode(utc_ms: u64, lat: i32, lon: i32) -> Option<u64> {
    let sec = utc_ms / 1000;
    if sec < EPOCH_S {
        return None;
    }
    let t = (sec - EPOCH_S) / 5;
    if t >= TIME_MAX {
        return None;
    }
    let lat = (lat.clamp(-900_000_000, 900_000_000) as i64 + 900_000_000 + (1 << 11)) as u64 >> 12;
    let lon = ((lon.clamp(-1_800_000_000, 1_800_000_000) as i64 + 1_800_000_000 + (1 << 12)) as u64) >> 13;
    Some((t << 38) | ((lat & COORD_MAX) << 19) | (lon & COORD_MAX))
}

/// The record's time in UTC milliseconds and position (`degrees × 1e7`), the cell's lower edge. None for an erased
/// or reserved record.
pub fn decode(rec: u64) -> Option<(u64, i32, i32)> {
    let t = rec >> 38;
    if t == TIME_MAX {
        return None;
    }
    let lat = (((rec >> 19) & COORD_MAX) << 12) as i64 - 900_000_000;
    let lon = ((rec & COORD_MAX) << 13) as i64 - 1_800_000_000;
    Some((EPOCH_S * 1000 + t * 5000, lat as i32, lon as i32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_steps() {
        let ms = EPOCH_S * 1000 + 1234 * 5000 + 4999; // same 5 s slot
        let r = encode(ms, 231_290_000, 1_133_200_000).unwrap();
        assert_eq!(r >> 38, 1234);
        let (got_ms, lat, lon) = decode(r).unwrap();
        assert_eq!(got_ms, EPOCH_S * 1000 + 1234 * 5000);
        assert!((lat - 231_290_000).abs() <= 2048, "lat {lat}");
        assert!((lon - 1_133_200_000).abs() <= 4096, "lon {lon}");
    }

    #[test]
    fn bounds_and_invalid() {
        assert_eq!(EPOCH_S, 1_798_156_800, "2026-12-25 00:00:00 UTC");
        assert_eq!(encode(EPOCH_S * 1000 - 1, 0, 0), None);
        assert_eq!(encode((EPOCH_S + TIME_MAX * 5) * 1000, 0, 0), None);
        assert!(encode(EPOCH_S * 1000, -900_000_000, -1_800_000_000).is_some());
        assert!(encode((EPOCH_S + (TIME_MAX - 1) * 5) * 1000, 900_000_000, 1_800_000_000).is_some());
        assert_eq!(decode(u64::MAX), None);
        assert_eq!(decode(TIME_MAX << 38), None);
    }

    #[test]
    fn extremes_stay_in_range() {
        for (lat, lon) in [(-900_000_000, -1_800_000_000), (900_000_000, 1_800_000_000), (0, 0)] {
            let r = encode(EPOCH_S * 1000, lat, lon).unwrap();
            let (_, la, lo) = decode(r).unwrap();
            assert!((la - lat).abs() <= 2048 && (lo - lon).abs() <= 4096, "{lat},{lon} -> {la},{lo}");
        }
    }
}
