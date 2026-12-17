/// Hardware-accelerated CRC32C (Castagnoli, polynomial 0x82F63B78) with bit-identical software fallback.
/// Used for 16KB page integrity verification and WAL record torn-write detection.

const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

#[inline]
pub fn crc32c_sw(initial: u32, data: &[u8]) -> u32 {
    let mut crc = !initial;
    for &b in data {
        let idx = ((crc ^ (b as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[idx];
    }
    !crc
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_sse42(initial: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u64, _mm_crc32_u8};

    let mut crc = (!initial) as u64;
    let mut chunks = data.chunks_exact(8);
    for chunk in &mut chunks {
        let v = u64::from_le_bytes(chunk.try_into().unwrap());
        crc = _mm_crc32_u64(crc, v);
    }
    let mut crc32 = crc as u32;
    for &b in chunks.remainder() {
        crc32 = _mm_crc32_u8(crc32, b);
    }
    !crc32
}

#[inline]
pub fn crc32c_append(initial: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("sse4.2") {
            // SAFETY: SSE4.2 support is checked immediately above.
            return unsafe { crc32c_sse42(initial, data) };
        }
    }
    crc32c_sw(initial, data)
}

#[inline]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_append(0, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_test_vector() {
        // RFC 3720 / iSCSI standard CRC32C check value for "123456789" is 0xE3069283
        assert_eq!(crc32c_sw(0, b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn hw_matches_sw_across_lengths() {
        let mut buf = Vec::with_capacity(512);
        for len in 0..=257 {
            buf.clear();
            for i in 0..len {
                buf.push(((i * 37 + 13) & 0xFF) as u8);
            }
            assert_eq!(crc32c(&buf), crc32c_sw(0, &buf), "mismatch at len={}", len);
        }
    }
}
