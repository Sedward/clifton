//! CRC32C (Castagnoli) checksum as specified in `spec/log-format.md`.

/// The CRC table, computed at compile time.
const TABLE: [u32; 256] = build_table();

/// Build the 256-entry CRC32C lookup table.
const fn build_table() -> [u32; 256] {
    // Reflected polynomial 0x82F63B78
    const POLY: u32 = 0x82F6_3B78;
    let mut table = [0u32; 256];
    let mut i = 0u32;
    while (i as usize) < 256 {
        let mut crc = i;
        let mut j = 0;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ POLY;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i as usize] = crc;
        i += 1;
    }
    table
}

/// Compute the CRC32C of `data`.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    let mut i = 0;
    while i < data.len() {
        let idx = ((crc ^ data[i] as u32) & 0xFF) as usize;
        crc = TABLE[idx] ^ (crc >> 8);
        i += 1;
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn check_value() {
        // From spec/log-format.md
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    /// Bitwise reference implementation — not table-driven.
    fn crc32c_ref(data: &[u8]) -> u32 {
        let poly: u32 = 0x82F6_3B78;
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ poly;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    proptest! {
        #[test]
        fn matches_reference(data: Vec<u8>) {
            assert_eq!(crc32c(&data), crc32c_ref(&data));
        }
    }
}
