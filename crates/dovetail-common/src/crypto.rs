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

/// Applies RFC 8439 ChaCha20 XOR stream cipher in-place starting at `initial_counter`.
pub fn chacha20_xor_in_place(key: &[u8; 32], initial_counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    let mut counter = initial_counter;
    for chunk in data.chunks_mut(64) {
        let block = chacha20_block(key, counter, nonce);
        for (b, k) in chunk.iter_mut().zip(block.iter()) {
            *b ^= *k;
        }
        counter = counter.wrapping_add(1);
    }
}

/// Computes the 16-byte RFC 8439 Poly1305 MAC using 26-bit limb arithmetic (constant-time, no bigint crate).
pub fn poly1305_mac(one_time_key: &[u8; 32], msg: &[u8]) -> [u8; 16] {
    // Clamp r according to RFC 8439 Section 2.5
    let mut r_bytes = [0u8; 16];
    r_bytes.copy_from_slice(&one_time_key[0..16]);
    r_bytes[3] &= 15;
    r_bytes[7] &= 15;
    r_bytes[11] &= 15;
    r_bytes[15] &= 15;
    r_bytes[4] &= 252;
    r_bytes[8] &= 252;
    r_bytes[12] &= 252;

    let t0 = u32::from_le_bytes(r_bytes[0..4].try_into().unwrap());
    let t1 = u32::from_le_bytes(r_bytes[4..8].try_into().unwrap());
    let t2 = u32::from_le_bytes(r_bytes[8..12].try_into().unwrap());
    let t3 = u32::from_le_bytes(r_bytes[12..16].try_into().unwrap());

    let r0 = (t0 & 0x03ff_ffff) as u64;
    let r1 = (((t0 >> 26) | (t1 << 6)) & 0x03ff_ffff) as u64;
    let r2 = (((t1 >> 20) | (t2 << 12)) & 0x03ff_ffff) as u64;
    let r3 = (((t2 >> 14) | (t3 << 18)) & 0x03ff_ffff) as u64;
    let r4 = (t3 >> 8) as u64;

    let s1 = r1 * 5;
    let s2 = r2 * 5;
    let s3 = r3 * 5;
    let s4 = r4 * 5;

    let mut h0: u64 = 0;
    let mut h1: u64 = 0;
    let mut h2: u64 = 0;
    let mut h3: u64 = 0;
    let mut h4: u64 = 0;

    for chunk in msg.chunks(16) {
        let mut block = [0u8; 17];
        block[..chunk.len()].copy_from_slice(chunk);
        block[chunk.len()] = 1; // hibit

        let b0 = u32::from_le_bytes(block[0..4].try_into().unwrap()) as u64;
        let b1 = u32::from_le_bytes(block[4..8].try_into().unwrap()) as u64;
        let b2 = u32::from_le_bytes(block[8..12].try_into().unwrap()) as u64;
        let b3 = u32::from_le_bytes(block[12..16].try_into().unwrap()) as u64;
        let b4 = block[16] as u64;

        h0 += b0 & 0x03ff_ffff;
        h1 += ((b0 >> 26) | (b1 << 6)) & 0x03ff_ffff;
        h2 += ((b1 >> 20) | (b2 << 12)) & 0x03ff_ffff;
        h3 += ((b2 >> 14) | (b3 << 18)) & 0x03ff_ffff;
        h4 += (b3 >> 8) | (b4 << 24);

        let d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let mut d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let mut d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let mut d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let mut d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;

        let mut c = d0 >> 26;
        h0 = d0 & 0x03ff_ffff;
        d1 += c;
        c = d1 >> 26;
        h1 = d1 & 0x03ff_ffff;
        d2 += c;
        c = d2 >> 26;
        h2 = d2 & 0x03ff_ffff;
        d3 += c;
        c = d3 >> 26;
        h3 = d3 & 0x03ff_ffff;
        d4 += c;
        c = d4 >> 26;
        h4 = d4 & 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;
    }

    // Final carry propagation & conditional subtraction mod (2^130 - 5)
    let mut c = h1 >> 26;
    h1 &= 0x03ff_ffff;
    h2 += c;
    c = h2 >> 26;
    h2 &= 0x03ff_ffff;
    h3 += c;
    c = h3 >> 26;
    h3 &= 0x03ff_ffff;
    h4 += c;
    c = h4 >> 26;
    h4 &= 0x03ff_ffff;
    h0 += c * 5;
    c = h0 >> 26;
    h0 &= 0x03ff_ffff;
    h1 += c;

    // Compute g = h + 5 - 2^130
    let mut g0 = h0 + 5;
    c = g0 >> 26;
    g0 &= 0x03ff_ffff;
    let mut g1 = h1 + c;
    c = g1 >> 26;
    g1 &= 0x03ff_ffff;
    let mut g2 = h2 + c;
    c = g2 >> 26;
    g2 &= 0x03ff_ffff;
    let mut g3 = h3 + c;
    c = g3 >> 26;
    g3 &= 0x03ff_ffff;
    let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

    // Select h if g4 borrowed (bit 63 set), else select g
    let mask = (g4 >> 63).wrapping_sub(1);
    let nmask = !mask;
    h0 = (h0 & nmask) | (g0 & mask);
    h1 = (h1 & nmask) | (g1 & mask);
    h2 = (h2 & nmask) | (g2 & mask);
    h3 = (h3 & nmask) | (g3 & mask);
    h4 = (h4 & nmask) | (g4 & mask);

    // Reassemble 128-bit h and add s = one_time_key[16..32] mod 2^128
    let f0 = ((h0) | (h1 << 26)) as u32;
    let f1 = ((h1 >> 6) | (h2 << 20)) as u32;
    let f2 = ((h2 >> 12) | (h3 << 14)) as u32;
    let f3 = ((h3 >> 18) | (h4 << 8)) as u32;

    let mut acc: u64 = f0 as u64 + u32::from_le_bytes(one_time_key[16..20].try_into().unwrap()) as u64;
    let out0 = acc as u32;
    acc = (acc >> 32) + f1 as u64 + u32::from_le_bytes(one_time_key[20..24].try_into().unwrap()) as u64;
    let out1 = acc as u32;
    acc = (acc >> 32) + f2 as u64 + u32::from_le_bytes(one_time_key[24..28].try_into().unwrap()) as u64;
    let out2 = acc as u32;
    acc = (acc >> 32) + f3 as u64 + u32::from_le_bytes(one_time_key[28..32].try_into().unwrap()) as u64;
    let out3 = acc as u32;

    let mut tag = [0u8; 16];
    tag[0..4].copy_from_slice(&out0.to_le_bytes());
    tag[4..8].copy_from_slice(&out1.to_le_bytes());
    tag[8..12].copy_from_slice(&out2.to_le_bytes());
    tag[12..16].copy_from_slice(&out3.to_le_bytes());
    tag
}

/// Computes the RFC 8439 ChaCha20-Poly1305 authentication tag over `aad` and `ciphertext`.
pub fn aead_poly1305_tag(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext: &[u8],
) -> [u8; 16] {
    let block0 = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&block0[0..32]);

    let aad_pad = (16 - (aad.len() % 16)) % 16;
    let ct_pad = (16 - (ciphertext.len() % 16)) % 16;
    let mut mac_data = Vec::with_capacity(aad.len() + aad_pad + ciphertext.len() + ct_pad + 16);
    mac_data.extend_from_slice(aad);
    mac_data.resize(mac_data.len() + aad_pad, 0);
    mac_data.extend_from_slice(ciphertext);
    mac_data.resize(mac_data.len() + ct_pad, 0);
    mac_data.extend_from_slice(&(aad.len() as u64).to_le_bytes());
    mac_data.extend_from_slice(&(ciphertext.len() as u64).to_le_bytes());

    poly1305_mac(&otk, &mac_data)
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
