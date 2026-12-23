use crate::error::{DovetailError, Result};

// ============================================================================
// 1. RFC 8439 ChaCha20 + Poly1305 AEAD (Zero External Dependencies)
// ============================================================================

#[inline(always)]
fn quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(16);

    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(12);

    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(8);

    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(7);
}

/// Computes one 64-byte RFC 8439 ChaCha20 keystream block.
pub fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut state = [0u32; 16];
    state[0] = 0x6170_7865; // "expa"
    state[1] = 0x3320_646e; // "nd 3"
    state[2] = 0x7962_2d32; // "2-by"
    state[3] = 0x6b20_6574; // "te k"
    for i in 0..8 {
        state[4 + i] = u32::from_le_bytes(key[i * 4..i * 4 + 4].try_into().unwrap());
    }
    state[12] = counter;
    state[13] = u32::from_le_bytes(nonce[0..4].try_into().unwrap());
    state[14] = u32::from_le_bytes(nonce[4..8].try_into().unwrap());
    state[15] = u32::from_le_bytes(nonce[8..12].try_into().unwrap());

    let mut working = state;
    for _ in 0..10 {
        // Column rounds
        quarter_round(&mut working, 0, 4, 8, 12);
        quarter_round(&mut working, 1, 5, 9, 13);
        quarter_round(&mut working, 2, 6, 10, 14);
        quarter_round(&mut working, 3, 7, 11, 15);
        // Diagonal rounds
        quarter_round(&mut working, 0, 5, 10, 15);
        quarter_round(&mut working, 1, 6, 11, 12);
        quarter_round(&mut working, 2, 7, 8, 13);
        quarter_round(&mut working, 3, 4, 9, 14);
    }

    let mut out = [0u8; 64];
    for i in 0..16 {
        let word = working[i].wrapping_add(state[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    out
}

/// Eight ChaCha20 blocks at a time.
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    const GROUP: usize = 8 * 64;

    /// Encrypts the whole groups of eight blocks in `data`. Returns the number of bytes done.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn xor_groups(key: &[u8; 32], counter: u32, nonce: &[u8; 12], data: &mut [u8]) -> usize {
        let word = |bytes: &[u8], i: usize| i32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
        // One vector per word of the state, with that word of all eight blocks.
        let mut state = [_mm256_setzero_si256(); 16];
        // "expand 32-byte k"
        for (i, constant) in [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574].into_iter().enumerate() {
            state[i] = _mm256_set1_epi32(constant);
        }
        for i in 0..8 {
            state[4 + i] = _mm256_set1_epi32(word(key, i));
        }
        for i in 0..3 {
            state[13 + i] = _mm256_set1_epi32(word(nonce, i));
        }
        state[12] = _mm256_add_epi32(_mm256_set1_epi32(counter as i32), _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7));

        let mut done = 0;
        for group in data.chunks_exact_mut(GROUP) {
            let mut v = state;
            for _ in 0..10 {
                quarter_round(&mut v, 0, 4, 8, 12);
                quarter_round(&mut v, 1, 5, 9, 13);
                quarter_round(&mut v, 2, 6, 10, 14);
                quarter_round(&mut v, 3, 7, 11, 15);
                quarter_round(&mut v, 0, 5, 10, 15);
                quarter_round(&mut v, 1, 6, 11, 12);
                quarter_round(&mut v, 2, 7, 8, 13);
                quarter_round(&mut v, 3, 4, 9, 14);
            }
            for (v, s) in v.iter_mut().zip(&state) {
                *v = _mm256_add_epi32(*v, *s);
            }
            let first: [__m256i; 8] = v[..8].try_into().unwrap();
            let second: [__m256i; 8] = v[8..].try_into().unwrap();
            let halves = [transpose(first), transpose(second)];
            for (block, bytes) in group.chunks_exact_mut(64).enumerate() {
                for (half, bytes) in bytes.chunks_exact_mut(32).enumerate() {
                    // SAFETY: `bytes` has the 32 bytes read and written, which need no alignment.
                    unsafe {
                        let at = bytes.as_mut_ptr().cast::<__m256i>();
                        let plain = _mm256_loadu_si256(at);
                        _mm256_storeu_si256(at, _mm256_xor_si256(plain, halves[half][block]));
                    }
                }
            }
            state[12] = _mm256_add_epi32(state[12], _mm256_set1_epi32(8));
            done += GROUP;
        }
        done
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn quarter_round(v: &mut [__m256i; 16], a: usize, b: usize, c: usize, d: usize) {
        let by_16 = _mm256_setr_epi8(
            2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13, //
            2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13,
        );
        let by_8 = _mm256_setr_epi8(
            3, 0, 1, 2, 7, 4, 5, 6, 11, 8, 9, 10, 15, 12, 13, 14, //
            3, 0, 1, 2, 7, 4, 5, 6, 11, 8, 9, 10, 15, 12, 13, 14,
        );
        v[a] = _mm256_add_epi32(v[a], v[b]);
        v[d] = _mm256_shuffle_epi8(_mm256_xor_si256(v[d], v[a]), by_16);
        v[c] = _mm256_add_epi32(v[c], v[d]);
        let x = _mm256_xor_si256(v[b], v[c]);
        v[b] = _mm256_or_si256(_mm256_slli_epi32::<12>(x), _mm256_srli_epi32::<20>(x));
        v[a] = _mm256_add_epi32(v[a], v[b]);
        v[d] = _mm256_shuffle_epi8(_mm256_xor_si256(v[d], v[a]), by_8);
        v[c] = _mm256_add_epi32(v[c], v[d]);
        let x = _mm256_xor_si256(v[b], v[c]);
        v[b] = _mm256_or_si256(_mm256_slli_epi32::<7>(x), _mm256_srli_epi32::<25>(x));
    }

    /// Turns vectors of one word of eight blocks into vectors of eight words of one block.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn transpose(v: [__m256i; 8]) -> [__m256i; 8] {
        let mut pairs = v;
        for i in (0..8).step_by(2) {
            pairs[i] = _mm256_unpacklo_epi32(v[i], v[i + 1]);
            pairs[i + 1] = _mm256_unpackhi_epi32(v[i], v[i + 1]);
        }
        let mut fours = pairs;
        for i in [0, 4] {
            fours[i] = _mm256_unpacklo_epi64(pairs[i], pairs[i + 2]);
            fours[i + 1] = _mm256_unpackhi_epi64(pairs[i], pairs[i + 2]);
            fours[i + 2] = _mm256_unpacklo_epi64(pairs[i + 1], pairs[i + 3]);
            fours[i + 3] = _mm256_unpackhi_epi64(pairs[i + 1], pairs[i + 3]);
        }
        let mut blocks = fours;
        for i in 0..4 {
            blocks[i] = _mm256_permute2x128_si256::<0x20>(fours[i], fours[i + 4]);
            blocks[i + 4] = _mm256_permute2x128_si256::<0x31>(fours[i], fours[i + 4]);
        }
        blocks
    }
}

/// Applies RFC 8439 ChaCha20 XOR stream cipher in-place starting at `initial_counter`.
pub fn chacha20_xor_in_place(key: &[u8; 32], initial_counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    #[allow(unused_mut)]
    let mut done = 0;
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has AVX2.
        done = unsafe { avx2::xor_groups(key, initial_counter, nonce, data) };
    }
    let mut counter = initial_counter.wrapping_add((done / 64) as u32);
    for chunk in data[done..].chunks_mut(64) {
        let block = chacha20_block(key, counter, nonce);
        for (b, k) in chunk.iter_mut().zip(block.iter()) {
            *b ^= *k;
        }
        counter = counter.wrapping_add(1);
    }
}

/// RFC 8439 Poly1305 with limbs of 44, 44 and 42 bits. Takes the same time for all secrets.
struct Poly1305 {
    r: [u64; 3],
    h: [u64; 3],
    pad: [u64; 2],
}

const MASK_44: u64 = (1 << 44) - 1;
const MASK_42: u64 = (1 << 42) - 1;

/// The low 44, middle 44 and high 40 bits of 16 bytes.
#[inline(always)]
fn poly1305_limbs(block: &[u8; 16]) -> [u64; 3] {
    let low = u64::from_le_bytes(block[..8].try_into().unwrap());
    let high = u64::from_le_bytes(block[8..].try_into().unwrap());
    [low & MASK_44, ((low >> 44) | (high << 20)) & MASK_44, high >> 24]
}

impl Poly1305 {
    fn new(one_time_key: &[u8; 32]) -> Self {
        let mut r: [u8; 16] = one_time_key[..16].try_into().unwrap();
        // Clamp r according to RFC 8439 Section 2.5
        for i in [3, 7, 11, 15] {
            r[i] &= 15;
        }
        for i in [4, 8, 12] {
            r[i] &= 252;
        }
        let pad = |from: usize| u64::from_le_bytes(one_time_key[from..from + 8].try_into().unwrap());
        Self { r: poly1305_limbs(&r), h: [0; 3], pad: [pad(16), pad(24)] }
    }

    /// Adds a block; `top` is what comes above its 128 bits, in units of 2^128.
    #[inline(always)]
    fn block(&mut self, block: &[u8; 16], top: u64) {
        let [r0, r1, r2] = self.r;
        // 2^132 is 20 modulo 2^130 - 5.
        let (s1, s2) = (r1 * 20, r2 * 20);
        let m = poly1305_limbs(block);
        let h0 = self.h[0] + m[0];
        let h1 = self.h[1] + m[1];
        let h2 = self.h[2] + (m[2] | top << 40);
        let mul = |a: u64, b: u64| a as u128 * b as u128;

        let d0 = mul(h0, r0) + mul(h1, s2) + mul(h2, s1);
        let d1 = mul(h0, r1) + mul(h1, r0) + mul(h2, s2) + (d0 >> 44);
        let d2 = mul(h0, r2) + mul(h1, r1) + mul(h2, r0) + (d1 >> 44);
        let h0 = (d0 as u64 & MASK_44) + (d2 >> 42) as u64 * 5;
        self.h = [h0 & MASK_44, (d1 as u64 & MASK_44) + (h0 >> 44), d2 as u64 & MASK_42];
    }

    /// Adds `bytes`, filled up with zeros to whole blocks.
    fn update_padded(&mut self, bytes: &[u8]) {
        let mut blocks = bytes.chunks_exact(16);
        for block in &mut blocks {
            self.block(block.try_into().unwrap(), 1);
        }
        let rest = blocks.remainder();
        if !rest.is_empty() {
            let mut block = [0u8; 16];
            block[..rest.len()].copy_from_slice(rest);
            self.block(&block, 1);
        }
    }

    fn finish(self) -> [u8; 16] {
        let [mut h0, mut h1, mut h2] = self.h;
        // Twice, as the first carry out of the top may reach it again.
        for _ in 0..2 {
            h2 += h1 >> 44;
            h1 &= MASK_44;
            h0 += (h2 >> 42) * 5;
            h2 &= MASK_42;
            h1 += h0 >> 44;
            h0 &= MASK_44;
        }

        // g = h - (2^130 - 5), taken unless it is negative.
        let g0 = h0 + 5;
        let g1 = h1 + (g0 >> 44);
        let g2 = (h2 + (g1 >> 44)).wrapping_sub(1 << 42);
        let take = (g2 >> 63).wrapping_sub(1);
        let h0 = (h0 & !take) | (g0 & MASK_44 & take);
        let h1 = (h1 & !take) | (g1 & MASK_44 & take);
        let h2 = (h2 & !take) | (g2 & take);

        let hash = h0 as u128 | (h1 as u128) << 44 | (h2 as u128) << 88;
        let pad = self.pad[0] as u128 | (self.pad[1] as u128) << 64;
        hash.wrapping_add(pad).to_le_bytes()
    }
}

/// Computes the 16-byte RFC 8439 Poly1305 MAC.
pub fn poly1305_mac(one_time_key: &[u8; 32], msg: &[u8]) -> [u8; 16] {
    let mut mac = Poly1305::new(one_time_key);
    let whole = msg.len() / 16 * 16;
    mac.update_padded(&msg[..whole]);
    let rest = &msg[whole..];
    if !rest.is_empty() {
        let mut block = [0u8; 16];
        block[..rest.len()].copy_from_slice(rest);
        block[rest.len()] = 1;
        mac.block(&block, 0);
    }
    mac.finish()
}

/// Computes the RFC 8439 ChaCha20-Poly1305 authentication tag over `aad` and `ciphertext`.
pub fn aead_poly1305_tag(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext: &[u8],
) -> [u8; 16] {
    let block0 = chacha20_block(key, 0, nonce);
    let mut mac = Poly1305::new(block0[..32].try_into().unwrap());
    mac.update_padded(aad);
    mac.update_padded(ciphertext);
    let mut lengths = [0u8; 16];
    lengths[..8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
    lengths[8..].copy_from_slice(&(ciphertext.len() as u64).to_le_bytes());
    mac.block(&lengths, 1);
    mac.finish()
}

#[inline]
pub fn constant_time_eq_16(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Encrypts `buf` in-place with RFC 8439 ChaCha20-Poly1305 AEAD and returns the 16-byte MAC tag.
pub fn chacha20_poly1305_encrypt_in_place(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
) -> [u8; 16] {
    chacha20_xor_in_place(key, 1, nonce, buf);
    aead_poly1305_tag(key, nonce, aad, buf)
}

/// Verifies the 16-byte MAC tag first, then decrypts `buf` in-place with RFC 8439 ChaCha20-Poly1305.
pub fn chacha20_poly1305_decrypt_in_place(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
    expected_tag: &[u8; 16],
) -> Result<()> {
    let actual_tag = aead_poly1305_tag(key, nonce, aad, buf);
    if !constant_time_eq_16(&actual_tag, expected_tag) {
        return Err(DovetailError::Corruption(
            "ChaCha20-Poly1305 authentication failed (wrong key or tampered data)".into(),
        ));
    }
    chacha20_xor_in_place(key, 1, nonce, buf);
    Ok(())
}

/// Parses a 64-character hex string into a 32-byte ChaCha20-Poly1305 encryption key.
pub fn parse_hex_key_32(hex: &str) -> Result<[u8; 32]> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 {
        return Err(DovetailError::InvalidArgument(
            "Encryption key must be exactly 64 hex characters (32 bytes)".into(),
        ));
    }
    let bytes = trimmed.as_bytes();
    let mut key = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        key[i] = (hi << 4) | lo;
    }
    Ok(key)
}

#[inline]
fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(DovetailError::InvalidArgument(
            "Invalid hex character in encryption key".into(),
        )),
    }
}

// ============================================================================
// 2. Fast LZ4-Style Block Compressor / Decompressor (Zero External Dependencies)
// ============================================================================

const LZ_HASH_LOG: usize = 12;
const LZ_HASH_SIZE: usize = 1 << LZ_HASH_LOG;
const LZ_MIN_MATCH: usize = 4;

#[inline(always)]
fn lz_hash4(src: &[u8], pos: usize) -> usize {
    let v = u32::from_le_bytes(src[pos..pos + 4].try_into().unwrap());
    ((v.wrapping_mul(2_654_435_761)) >> (32 - LZ_HASH_LOG)) as usize
}

/// Compresses `src` using a fast LZ4-style block format.
/// Format: `[uncompressed_len: u32 LE]`, followed by LZ4-style sequences:
///   `token = (lit_len_code << 4) | match_len_code`
///   optional extra lit_len bytes (`255` continuation)
///   literal bytes
///   (if not last sequence): `offset: u16 LE` + optional extra match_len bytes (`255` continuation)
pub fn lz_compress(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() / 2 + 16);
    out.extend_from_slice(&(src.len() as u32).to_le_bytes());
    if src.is_empty() {
        return out;
    }

    let mut table = [0u32; LZ_HASH_SIZE];
    let mut anchor = 0usize;
    let mut ip = 0usize;
    let limit = src.len().saturating_sub(8);

    while ip < limit {
        let h = lz_hash4(src, ip);
        let candidate = table[h] as usize;
        table[h] = ip as u32;

        if candidate < ip
            && (ip - candidate) <= 65535
            && (ip - candidate) > 0
            && src[candidate..candidate + 4] == src[ip..ip + 4]
        {
            // Found a match of at least 4 bytes! Extend match length.
            let mut mlen = LZ_MIN_MATCH;
            while ip + mlen < src.len() && src[candidate + mlen] == src[ip + mlen] {
                mlen += 1;
            }

            let lit_len = ip - anchor;
            let enc_mlen = mlen - LZ_MIN_MATCH;
            let token_lit = lit_len.min(15) as u8;
            let token_mat = enc_mlen.min(15) as u8;
            out.push((token_lit << 4) | token_mat);

            if lit_len >= 15 {
                let mut rem = lit_len - 15;
                while rem >= 255 {
                    out.push(255);
                    rem -= 255;
                }
                out.push(rem as u8);
            }
            out.extend_from_slice(&src[anchor..ip]);

            let offset = (ip - candidate) as u16;
            out.extend_from_slice(&offset.to_le_bytes());

            if enc_mlen >= 15 {
                let mut rem = enc_mlen - 15;
                while rem >= 255 {
                    out.push(255);
                    rem -= 255;
                }
                out.push(rem as u8);
            }

            ip += mlen;
            anchor = ip;
        } else {
            ip += 1;
        }
    }

    // Emit final literals sequence (no match offset after literals)
    let last_lits = src.len() - anchor;
    let token_lit = last_lits.min(15) as u8;
    out.push(token_lit << 4);
    if last_lits >= 15 {
        let mut rem = last_lits - 15;
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(rem as u8);
    }
    out.extend_from_slice(&src[anchor..]);
    out
}

/// Decompresses a block produced by `lz_compress`, performing strict bounds checks.
pub fn lz_decompress(compressed: &[u8]) -> Result<Vec<u8>> {
    if compressed.len() < 4 {
        return Err(DovetailError::Corruption(
            "Truncated LZ compressed header".into(),
        ));
    }
    let expected_len = u32::from_le_bytes(compressed[0..4].try_into().unwrap()) as usize;
    if expected_len == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(expected_len.min(64 * 1024 * 1024));
    let mut pos = 4usize;

    while pos < compressed.len() {
        let token = compressed[pos];
        pos += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if pos >= compressed.len() {
                    return Err(DovetailError::Corruption("Truncated LZ lit_len".into()));
                }
                let b = compressed[pos];
                pos += 1;
                lit_len += b as usize;
                if b != 255 {
                    break;
                }
            }
        }
        if pos + lit_len > compressed.len() {
            return Err(DovetailError::Corruption("Truncated LZ literals".into()));
        }
        out.extend_from_slice(&compressed[pos..pos + lit_len]);
        pos += lit_len;

        if pos >= compressed.len() {
            break; // End of stream after final literals
        }

        if pos + 2 > compressed.len() {
            return Err(DovetailError::Corruption("Truncated LZ match offset".into()));
        }
        let offset = u16::from_le_bytes(compressed[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;
        if offset == 0 || offset > out.len() {
            return Err(DovetailError::Corruption("Invalid LZ match offset".into()));
        }

        let mut mlen = (token & 0x0F) as usize + LZ_MIN_MATCH;
        if (token & 0x0F) == 15 {
            loop {
                if pos >= compressed.len() {
                    return Err(DovetailError::Corruption("Truncated LZ match_len".into()));
                }
                let b = compressed[pos];
                pos += 1;
                mlen += b as usize;
                if b != 255 {
                    break;
                }
            }
        }

        // Copy byte-by-byte to handle overlapping RLE-style matches (`offset < mlen`) accurately!
        let mut match_pos = out.len() - offset;
        out.reserve(mlen);
        for _ in 0..mlen {
            let b = out[match_pos];
            out.push(b);
            match_pos += 1;
        }
    }

    if out.len() != expected_len {
        return Err(DovetailError::Corruption(format!(
            "LZ decompressed size mismatch: expected {}, got {}",
            expected_len,
            out.len()
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_chacha20_is_the_block_function() {
        let key: [u8; 32] = std::array::from_fn(|i| (i * 7) as u8);
        let nonce: [u8; 12] = std::array::from_fn(|i| (i * 11) as u8);
        for counter in [0, 1, u32::MAX - 9] {
            for len in (0..1200).chain([16_384]) {
                let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
                let expected: Vec<u8> = data
                    .chunks(64)
                    .enumerate()
                    .flat_map(|(i, chunk)| {
                        let block = chacha20_block(&key, counter.wrapping_add(i as u32), &nonce);
                        chunk.iter().zip(block).map(|(b, k)| b ^ k).collect::<Vec<_>>()
                    })
                    .collect();
                let mut wide = data;
                chacha20_xor_in_place(&key, counter, &nonce, &mut wide);
                assert!(wide == expected, "{len} bytes from block {counter}");
            }
        }
    }

    /// Vectors 7 to 11 of RFC 8439 A.3, which need every carry and the final reduction.
    #[test]
    fn poly1305_carries_and_reduces() {
        let bytes = |first: u8, rest: u8| {
            let mut block = [rest; 16];
            block[0] = first;
            block
        };
        let check = |r: [u8; 16], s: [u8; 16], msg: &[[u8; 16]], tag: [u8; 16]| {
            let key: Vec<u8> = [r, s].concat();
            assert_eq!(poly1305_mac(key.as_slice().try_into().unwrap(), &msg.concat()), tag);
        };
        let (one, two, zero) = (bytes(1, 0), bytes(2, 0), [0; 16]);
        check(two, zero, &[[0xff; 16]], bytes(3, 0));
        check(two, [0xff; 16], &[two], bytes(3, 0));
        check(one, zero, &[[0xff; 16], bytes(0xf0, 0xff), bytes(0x11, 0)], bytes(5, 0));
        check(one, zero, &[[0xff; 16], bytes(0xfb, 0xfe), [1; 16]], zero);
        check(two, zero, &[bytes(0xfd, 0xff)], bytes(0xfa, 0xff));
    }

    #[test]
    fn rfc8439_chacha20_poly1305_official_test_vector() {
        // RFC 8439 Section 2.8.2 test vector
        let key: [u8; 32] = [
            0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
            0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e, 0x8f,
            0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
            0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9d, 0x9e, 0x9f,
        ];
        let nonce: [u8; 12] = [
            0x07, 0x00, 0x00, 0x00, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47,
        ];
        let aad: [u8; 12] = [
            0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
        ];
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

        let expected_ct: [u8; 114] = [
            0xd3, 0x1a, 0x8d, 0x34, 0x64, 0x8e, 0x60, 0xdb, 0x7b, 0x86, 0xaf, 0xbc, 0x53, 0xef, 0x7e, 0xc2,
            0xa4, 0xad, 0xed, 0x51, 0x29, 0x6e, 0x08, 0xfe, 0xa9, 0xe2, 0xb5, 0xa7, 0x36, 0xee, 0x62, 0xd6,
            0x3d, 0xbe, 0xa4, 0x5e, 0x8c, 0xa9, 0x67, 0x12, 0x82, 0xfa, 0xfb, 0x69, 0xda, 0x92, 0x72, 0x8b,
            0x1a, 0x71, 0xde, 0x0a, 0x9e, 0x06, 0x0b, 0x29, 0x05, 0xd6, 0xa5, 0xb6, 0x7e, 0xcd, 0x3b, 0x36,
            0x92, 0xdd, 0xbd, 0x7f, 0x2d, 0x77, 0x8b, 0x8c, 0x98, 0x03, 0xae, 0xe3, 0x28, 0x09, 0x1b, 0x58,
            0xfa, 0xb3, 0x24, 0xe4, 0xfa, 0xd6, 0x75, 0x94, 0x55, 0x85, 0x80, 0x8b, 0x48, 0x31, 0xd7, 0xbc,
            0x3f, 0xf4, 0xde, 0xf0, 0x8e, 0x4b, 0x7a, 0x9d, 0xe5, 0x76, 0xd2, 0x65, 0x86, 0xce, 0xc6, 0x4b,
            0x61, 0x16,
        ];
        let expected_tag: [u8; 16] = [
            0x1a, 0xe1, 0x0b, 0x59, 0x4f, 0x09, 0xe2, 0x6a, 0x7e, 0x90, 0x2e, 0xcb, 0xd0, 0x60, 0x06, 0x91,
        ];

        let mut buf = plaintext.to_vec();
        let tag = chacha20_poly1305_encrypt_in_place(&key, &nonce, &aad, &mut buf);
        assert_eq!(buf.as_slice(), expected_ct.as_slice());
        assert_eq!(tag, expected_tag);

        // Tamper 1 bit -> MUST fail authentication!
        let mut tampered = buf.clone();
        tampered[10] ^= 0x01;
        assert!(chacha20_poly1305_decrypt_in_place(&key, &nonce, &aad, &mut tampered, &tag).is_err());

        // Authentic decrypt -> exact plaintext
        chacha20_poly1305_decrypt_in_place(&key, &nonce, &aad, &mut buf, &tag).unwrap();
        assert_eq!(buf.as_slice(), plaintext.as_slice());
    }

    #[test]
    fn lz_compress_roundtrip_and_high_json_compression_ratio() {
        assert_eq!(lz_decompress(&lz_compress(b"")).unwrap(), b"");
        assert_eq!(lz_decompress(&lz_compress(b"abc")).unwrap(), b"abc");

        // Realistic repetitive JSON payload (~60 KB) -> should compress > 10x!
        let mut json = String::from(r#"{"records":["#);
        for i in 0..500 {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!(
                r#"{{"id":{},"status":"active","region":"eu-central-1","tags":["rust","wal","mvcc","jsonb"]}}"#,
                i
            ));
        }
        json.push_str("]}");

        let comp = lz_compress(json.as_bytes());
        assert!(
            comp.len() * 8 < json.len(),
            "Expected >8x compression, got {} -> {}",
            json.len(),
            comp.len()
        );
        let decomp = lz_decompress(&comp).unwrap();
        assert_eq!(decomp, json.as_bytes());
    }
}
