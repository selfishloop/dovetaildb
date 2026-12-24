//! Digests and encodings of bytes.

use std::sync::OnceLock;

pub fn md5(data: &[u8]) -> [u8; 16] {
    const SHIFTS: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];
    let mut state: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend(((data.len() as u64) << 3).to_le_bytes());
    for block in message.chunks_exact(64) {
        let words: Vec<u32> = block.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect();
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let k = (((i + 1) as f64).sin().abs() * 4_294_967_296.0) as u32;
            let sum = a.wrapping_add(f).wrapping_add(k).wrapping_add(words[g]);
            (a, d, c) = (d, c, b);
            b = b.wrapping_add(sum.rotate_left(SHIFTS[i / 16][i % 4]));
        }
        for (s, x) in state.iter_mut().zip([a, b, c, d]) {
            *s = s.wrapping_add(x);
        }
    }
    let mut out = [0; 16];
    for (o, s) in out.chunks_exact_mut(4).zip(state) {
        o.copy_from_slice(&s.to_le_bytes());
    }
    out
}

/// The first `count` prime numbers.
fn primes(count: usize) -> impl Iterator<Item = u64> {
    (2u64..).filter(|n| (2..).take_while(|d| d * d <= *n).all(|d| n % d != 0)).take(count)
}

/// The first 64 bits after the point of the square root (`cube` false) or the cube root of `n`.
fn root_fraction(n: u64, cube: bool) -> u64 {
    // Finds the largest x with x^k <= n * 2^(64 k), one bit after the other.
    let fits = |x: u128| {
        let limbs = |mut v: u128| {
            let mut out = [0u64; 8];
            for limb in out.iter_mut().take(2) {
                *limb = v as u64;
                v >>= 64;
            }
            out
        };
        let multiply = |a: [u64; 8], b: [u64; 8]| {
            let mut out = [0u64; 8];
            for i in 0..8 {
                let mut carry = 0u128;
                for j in 0..8 - i {
                    let sum = a[i] as u128 * b[j] as u128 + out[i + j] as u128 + carry;
                    out[i + j] = sum as u64;
                    carry = sum >> 64;
                }
            }
            out
        };
        let x = limbs(x);
        let (power, k) = if cube { (multiply(multiply(x, x), x), 3) } else { (multiply(x, x), 2) };
        let mut limit = [0u64; 8];
        limit[k] = n;
        power.iter().rev().le(limit.iter().rev())
    };
    let mut x = 0u128;
    for bit in (0..70).rev() {
        if fits(x | 1 << bit) {
            x |= 1 << bit;
        }
    }
    x as u64
}

/// SHA-2 with 32-bit words (224, 256) or 64-bit words (384, 512).
fn sha2(data: &[u8], wide: bool, mut state: [u64; 8]) -> Vec<u8> {
    let (block, rounds, bits, mask) = if wide { (128, 80, 64, u64::MAX) } else { (64, 64, 32, u32::MAX as u64) };
    let size = block / 16;
    static KEYS: [OnceLock<Vec<u64>>; 2] = [OnceLock::new(), OnceLock::new()];
    let keys = KEYS[wide as usize].get_or_init(|| primes(rounds).map(|p| root_fraction(p, true) >> (64 - bits)).collect());
    let rotate = |x: u64, n: u32| ((x >> n) | (x << (bits - n))) & mask;
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % block != block - 2 * size {
        message.push(0);
    }
    message.resize(message.len() + 2 * size - 8, 0);
    message.extend(((data.len() as u64) << 3).to_be_bytes());
    let r: [[u32; 3]; 4] = match wide {
        true => [[1, 8, 7], [19, 61, 6], [28, 34, 39], [14, 18, 41]],
        false => [[7, 18, 3], [17, 19, 10], [2, 13, 22], [6, 11, 25]],
    };
    for chunk in message.chunks_exact(block) {
        let mut w: Vec<u64> = chunk.chunks_exact(size).map(|b| b.iter().fold(0, |n, x| n << 8 | *x as u64)).collect();
        for i in 16..rounds {
            let (x, y) = (w[i - 15], w[i - 2]);
            let s0 = rotate(x, r[0][0]) ^ rotate(x, r[0][1]) ^ (x >> r[0][2]);
            let s1 = rotate(y, r[1][0]) ^ rotate(y, r[1][1]) ^ (y >> r[1][2]);
            w.push(w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1) & mask);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..rounds {
            let s1 = rotate(e, r[3][0]) ^ rotate(e, r[3][1]) ^ rotate(e, r[3][2]);
            let t1 = h.wrapping_add(s1).wrapping_add((e & f) ^ (!e & g)).wrapping_add(keys[i]).wrapping_add(w[i]);
            let s0 = rotate(a, r[2][0]) ^ rotate(a, r[2][1]) ^ rotate(a, r[2][2]);
            let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
            (h, g, f, e) = (g, f, e, d.wrapping_add(t1) & mask);
            (d, c, b, a) = (c, b, a, t1.wrapping_add(t2) & mask);
        }
        for (s, x) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(x) & mask;
        }
    }
    state.iter().flat_map(|s| s.to_be_bytes()[8 - size..].to_vec()).collect()
}

fn start(skip: usize, wide: bool) -> [u64; 8] {
    let mut state = [0; 8];
    for (s, p) in state.iter_mut().zip(primes(16).skip(skip)) {
        *s = root_fraction(p, false) >> if wide { 0 } else { 32 };
    }
    state
}

pub fn sha1(data: &[u8]) -> Vec<u8> {
    let mut state = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476, 0xc3d2_e1f0];
    let mut message = data.to_vec();
    message.push(0x80);
    message.resize((message.len() + 8).next_multiple_of(64) - 8, 0);
    message.extend((data.len() as u64 * 8).to_be_bytes());
    for block in message.chunks_exact(64) {
        let mut words = [0u32; 80];
        for (word, bytes) in words.iter_mut().zip(block.chunks_exact(4)) {
            *word = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        for i in 16..80 {
            words[i] = (words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (i, word) in words.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => (b & c | !b & d, 0x5a82_7999),
                1 => (b ^ c ^ d, 0x6ed9_eba1),
                2 => (b & c | b & d | c & d, 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6u32),
            };
            let next = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*word);
            (a, b, c, d, e) = (next, a, b.rotate_left(30), c, d);
        }
        for (sum, value) in state.iter_mut().zip([a, b, c, d, e]) {
            *sum = sum.wrapping_add(value);
        }
    }
    state.iter().flat_map(|word| word.to_be_bytes()).collect()
}

pub fn sha256(data: &[u8]) -> Vec<u8> {
    sha2(data, false, start(0, false))
}

/// Starts with the second 32 bits of the roots that SHA-384 starts with.
pub fn sha224(data: &[u8]) -> Vec<u8> {
    let state = start(8, true).map(|s| s & u32::MAX as u64);
    sha2(data, false, state)[..28].to_vec()
}

pub fn sha384(data: &[u8]) -> Vec<u8> {
    sha2(data, true, start(8, true))[..48].to_vec()
}

pub fn sha512(data: &[u8]) -> Vec<u8> {
    sha2(data, true, start(0, true))
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Lines have 76 characters, as in PostgreSQL.
pub fn to_base64(data: &[u8]) -> String {
    let mut out = String::new();
    for (i, chunk) in data.chunks(3).enumerate() {
        if i > 0 && i % 19 == 0 {
            out.push('\n');
        }
        let bits = chunk.iter().fold(0u32, |n, b| n << 8 | *b as u32) << (8 * (3 - chunk.len()));
        for j in 0..4 {
            let index = (bits >> (18 - 6 * j)) as usize & 63;
            out.push(if j <= chunk.len() { BASE64[index] as char } else { '=' });
        }
    }
    out
}

pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = vec![];
    if digits.len() % 4 != 0 {
        return None;
    }
    let count = digits.len() / 4;
    for (i, chunk) in digits.chunks(4).enumerate() {
        let padding = chunk.iter().rev().take_while(|b| **b == b'=').count();
        if padding > 2 || (padding > 0 && i + 1 < count) {
            return None;
        }
        let mut bits = 0u32;
        for b in &chunk[..4 - padding] {
            bits = bits << 6 | BASE64.iter().position(|x| x == b)? as u32;
        }
        bits <<= 6 * padding;
        out.extend(&bits.to_be_bytes()[1..4 - padding]);
    }
    Some(out)
}

/// PostgreSQL's `hash_bytes_extended`, whose lower half is `hash_bytes` if the seed is 0.
pub fn postgres(bytes: &[u8], seed: u64) -> u64 {
    fn mix(a: &mut u32, b: &mut u32, c: &mut u32) {
        let mut step = |x: u8, by: u32| {
            let (p, q, r) = match x {
                0 => (&mut *a, &mut *c, &mut *b),
                1 => (&mut *b, &mut *a, &mut *c),
                _ => (&mut *c, &mut *b, &mut *a),
            };
            *p = p.wrapping_sub(*q) ^ q.rotate_left(by);
            *q = q.wrapping_add(*r);
        };
        for (i, by) in [4, 6, 8, 16, 19, 4].into_iter().enumerate() {
            step(i as u8 % 3, by);
        }
    }
    let start = 0x9e37_79b9u32.wrapping_add(bytes.len() as u32).wrapping_add(3_923_095);
    let (mut a, mut b, mut c) = (start, start, start);
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        mix(&mut a, &mut b, &mut c);
    }
    let word = |s: &[u8]| s.iter().rev().fold(0u32, |n, b| n << 8 | *b as u32);
    let mut chunks = bytes.chunks_exact(12);
    for chunk in &mut chunks {
        a = a.wrapping_add(word(&chunk[..4]));
        b = b.wrapping_add(word(&chunk[4..8]));
        c = c.wrapping_add(word(&chunk[8..]));
        mix(&mut a, &mut b, &mut c);
    }
    let rest = chunks.remainder();
    let part = |i: usize| word(&rest[(i * 4).min(rest.len())..(i * 4 + 4).min(rest.len())]);
    a = a.wrapping_add(part(0));
    b = b.wrapping_add(part(1));
    // The lowest byte of the last word is left out.
    c = c.wrapping_add(part(2) << 8);
    let step = |x: &mut u32, y: u32, by: u32| *x = (*x ^ y).wrapping_sub(y.rotate_left(by));
    step(&mut c, b, 14);
    step(&mut a, c, 11);
    step(&mut b, a, 25);
    step(&mut c, b, 16);
    step(&mut a, c, 4);
    step(&mut b, a, 14);
    step(&mut c, b, 24);
    (b as u64) << 32 | c as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn digests_of_known_texts() {
        assert_eq!(hex(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        let digits = "12345678901234567890123456789012345678901234567890123456789012345678901234567890";
        assert_eq!(hex(&md5(digits.as_bytes())), "57edf4a22be3c955ac49da2e2107b67a");
        assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(hex(&sha224(b"abc")), "23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7");
        assert!(hex(&sha384(b"abc")).starts_with("cb00753f45a35e8bb5a03d699ac65007272c32ab0eded163"));
        assert!(hex(&sha512(b"abc")).starts_with("ddaf35a193617abacc417349ae20413112e6fa4e89a97ea2"));
        for len in 50..130 {
            // Lengths around the end of a block.
            assert_eq!(md5(&vec![b'x'; len]).len() + sha256(&vec![b'x'; len]).len(), 48);
        }
    }

    #[test]
    fn base64_in_both_directions() {
        for len in 0..200 {
            let data: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
            assert_eq!(from_base64(&to_base64(&data)), Some(data));
        }
        assert_eq!(to_base64(b"abcd"), "YWJjZA==");
        assert_eq!(from_base64("YWJ"), None);
    }

    /// The answers are those of `hashtext` and `hashtextextended`.
    #[test]
    fn hashes_like_postgresql() {
        let long = b"hello world, this is long";
        assert_eq!(postgres(b"a", 0) as u32 as i32, 1075015857);
        assert_eq!(postgres(long, 0) as u32 as i32, -1137652777);
        assert_eq!(postgres(b"", 0) as u32 as i32, -1477818771);
        assert_eq!(postgres(b"a", 0) as i64, 3591986179850072241);
        assert_eq!(postgres(long, 5) as i64, 7804259045075872070);
    }
}
