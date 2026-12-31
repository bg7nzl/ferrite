//! FNV-1a 32, shared by the link's APRS/subscription hashes and (when built) Live View's line hashes.

pub const FNV0: u32 = 0x811C_9DC5;

/// FNV-1a 32 of `b`, from `h`.
pub fn fnv(mut h: u32, b: &[u8]) -> u32 {
    for &c in b {
        h = (h ^ c as u32).wrapping_mul(0x0100_0193);
    }
    h
}
