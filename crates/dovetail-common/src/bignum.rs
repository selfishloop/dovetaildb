//! Whole numbers of any size that are not negative: groups of nine digits, the lowest first, without
//! zeros at the end. Zero has no groups.

use std::cmp::Ordering;

pub type Digits = Vec<u32>;

const BASE: u64 = 1_000_000_000;

fn trim(mut a: Digits) -> Digits {
    while a.last() == Some(&0) {
        a.pop();
    }
    a
}

pub fn from_u128(mut n: u128) -> Digits {
    let mut out = vec![];
    while n > 0 {
        out.push((n % BASE as u128) as u32);
        n /= BASE as u128;
    }
    out
}

pub fn to_u128(a: &[u32]) -> Option<u128> {
    if a.len() > 5 {
        return None;
    }
    a.iter().rev().try_fold(0u128, |n, d| n.checked_mul(BASE as u128)?.checked_add(*d as u128))
}

/// From ASCII digits.
pub fn from_text(digits: &[u8]) -> Digits {
    let group = |g: &[u8]| g.iter().fold(0, |n, d| n * 10 + (d - b'0') as u32);
    trim(digits.rchunks(9).map(group).collect())
}

pub fn to_text(a: &[u32]) -> String {
    use std::fmt::Write;
    let Some((last, rest)) = a.split_last() else { return "0".into() };
    let mut out = last.to_string();
    rest.iter().rev().for_each(|g| write!(out, "{g:09}").unwrap());
    out
}

/// The number of decimal digits, 0 for zero.
pub fn len(a: &[u32]) -> usize {
    a.last().map_or(0, |last| a.len() * 9 - 9 + last.ilog10() as usize + 1)
}

pub fn cmp(a: &[u32], b: &[u32]) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

pub fn add(a: &[u32], b: &[u32]) -> Digits {
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let mut out = Vec::with_capacity(long.len() + 1);
    let mut carry = 0;
    for (i, d) in long.iter().enumerate() {
        let sum = d + short.get(i).unwrap_or(&0) + carry;
        carry = (sum >= BASE as u32) as u32;
        out.push(sum - carry * BASE as u32);
    }
    out.push(carry);
    trim(out)
}

/// `a - b`, where `b` is not greater.
pub fn sub(a: &[u32], b: &[u32]) -> Digits {
    let mut borrow = 0;
    let digits = a.iter().enumerate().map(|(i, d)| {
        let rest = *d as i64 - *b.get(i).unwrap_or(&0) as i64 - borrow;
        borrow = (rest < 0) as i64;
        (rest + borrow * BASE as i64) as u32
    });
    trim(digits.collect())
}

pub fn mul_small(a: &[u32], factor: u32) -> Digits {
    let mut carry = 0;
    let mut out: Digits = a
        .iter()
        .map(|d| {
            let product = *d as u64 * factor as u64 + carry;
            carry = product / BASE;
            (product % BASE) as u32
        })
        .collect();
    out.push(carry as u32);
    out.push(0);
    if carry >= BASE {
        let last = out.len() - 1;
        out[last - 1] = (carry % BASE) as u32;
        out[last] = (carry / BASE) as u32;
    }
    trim(out)
}

pub fn mul(a: &[u32], b: &[u32]) -> Digits {
    let mut out = vec![0u32; a.len() + b.len()];
    for (i, x) in a.iter().enumerate() {
        let mut carry = 0;
        for (slot, y) in out[i..].iter_mut().zip(b) {
            let sum = *slot as u64 + *x as u64 * *y as u64 + carry;
            carry = sum / BASE;
            *slot = (sum % BASE) as u32;
        }
        out[i + b.len()] = carry as u32;
    }
    trim(out)
}

pub fn div_small(a: &[u32], divisor: u32) -> (Digits, u32) {
    let mut rest = 0;
    let mut out = vec![0; a.len()];
    for (slot, d) in out.iter_mut().zip(a).rev() {
        let n = rest * BASE + *d as u64;
        *slot = (n / divisor as u64) as u32;
        rest = n % divisor as u64;
    }
    (trim(out), rest as u32)
}

/// The quotient and the rest. `b` is not zero.
pub fn div(a: &[u32], b: &[u32]) -> (Digits, Digits) {
    if cmp(a, b).is_lt() {
        return (vec![], a.to_vec());
    }
    if let [b] = b {
        let (quotient, rest) = div_small(a, *b);
        return (quotient, trim(vec![rest]));
    }
    // Knuth's algorithm D: the first group of the divisor must be at least half of the base.
    let factor = (BASE / (b[b.len() - 1] as u64 + 1)) as u32;
    let (mut a, b) = (mul_small(a, factor), mul_small(b, factor));
    let n = b.len();
    a.push(0);
    let mut quotient = vec![0; a.len() - n];
    let (first, second) = (b[n - 1] as u64, b[n - 2] as u64);
    for at in (0..a.len() - n).rev() {
        let top = a[at + n] as u64 * BASE + a[at + n - 1] as u64;
        let (mut guess, mut rest) = (top / first, top % first);
        while guess >= BASE || guess * second > rest * BASE + a[at + n - 2] as u64 {
            guess -= 1;
            rest += first;
            if rest >= BASE {
                break;
            }
        }
        let (mut borrow, mut carry) = (0i64, 0u64);
        for (slot, d) in a[at..].iter_mut().zip(b.iter().chain(&[0])) {
            let product = *d as u64 * guess + carry;
            carry = product / BASE;
            let left = *slot as i64 - (product % BASE) as i64 - borrow;
            borrow = (left < 0) as i64;
            *slot = (left + borrow * BASE as i64) as u32;
        }
        if borrow != 0 {
            guess -= 1;
            let mut carry = 0;
            for (slot, d) in a[at..].iter_mut().zip(b.iter().chain(&[0])) {
                let sum = *slot + d + carry;
                carry = (sum >= BASE as u32) as u32;
                *slot = sum - carry * BASE as u32;
            }
        }
        quotient[at] = guess as u32;
    }
    (trim(quotient), div_small(&trim(a), factor).0)
}

/// `a * 10^n`
pub fn shift_up(a: &[u32], n: usize) -> Digits {
    if a.is_empty() {
        return vec![];
    }
    let mut out = vec![0; n / 9];
    match n % 9 {
        0 => out.extend(a),
        rest => out.extend(mul_small(a, 10u32.pow(rest as u32))),
    }
    out
}

/// `a / 10^n` without the rest, and the first digit that is left out.
pub fn shift_down(a: &[u32], n: usize) -> (Digits, u32) {
    if n == 0 {
        return (a.to_vec(), 0);
    }
    // One digit less, whose last one is then taken off.
    let (groups, rest) = ((n - 1) / 9, (n - 1) % 9);
    let a = a.get(groups..).unwrap_or(&[]);
    div_small(&div_small(a, 10u32.pow(rest as u32)).0, 10)
}

/// `a / 10^n`, where a half is rounded up.
pub fn round_down(a: &[u32], n: usize) -> Digits {
    let (out, dropped) = shift_down(a, n);
    if dropped >= 5 { add(&out, &[1]) } else { out }
}

/// The square root without the digits after the point.
pub fn sqrt(a: &[u32]) -> Digits {
    if a.is_empty() {
        return vec![];
    }
    // Newton's method from above.
    let mut root = shift_up(&[1], len(a).div_ceil(2));
    if len(a) > 30 {
        // The first digits by themselves are a better start.
        let skip = (len(a) - 24) / 2;
        root = shift_up(&add(&sqrt(&shift_down(a, skip * 2).0), &[1]), skip);
    }
    loop {
        let next = div_small(&add(&root, &div(a, &root).0), 2).0;
        if cmp(&next, &root).is_ge() {
            return root;
        }
        root = next;
    }
}
