use std::cmp::Ordering;
use std::fmt;

use crate::error::{DovetailError, Result};

/// Exact fixed-point decimal supporting up to 35 significant digits (`DECIMAL(p, s)`).
///
/// Stored inline in 16 bytes: `[scale: u8 | mantissa_le_120bit: [u8; 15]]`,
/// giving zero heap allocations, O(1) fixed-offset row access, and exact financial arithmetic
/// (`0.1 + 0.2 == 0.3` with zero IEEE-754 floating-point drift).
#[derive(Debug, Clone, Copy, Eq)]
pub struct Decimal {
    pub mantissa: i128,
    pub scale: u8,
}

pub const MAX_DECIMAL_SCALE: u8 = 28;
const MAX_I120: i128 = (1i128 << 119) - 1;
const MIN_I120: i128 = -(1i128 << 119);

fn overflow() -> DovetailError {
    DovetailError::sql("22003", "value overflows numeric format")
}

#[inline]
fn pow10_i128(exp: u8) -> Option<i128> {
    10i128.checked_pow(exp as u32)
}

impl Decimal {
    #[inline]
    pub const fn new(mantissa: i128, scale: u8) -> Self {
        Self { mantissa, scale }
    }

    #[inline]
    pub const fn from_i64(n: i64) -> Self {
        Self {
            mantissa: n as i128,
            scale: 0,
        }
    }

    /// The value of `f` at the precision that PostgreSQL uses for the conversion, 15 digits.
    pub fn from_f64(f: f64) -> Result<Self> {
        if !f.is_finite() {
            return Err(DovetailError::sql("22003", "NaN and infinity are not supported in numeric"));
        }
        Ok(Self::parse_str(&format!("{f:.14e}"))?.normalize())
    }

    /// Digits that do not fit are rounded off if they are after the decimal point.
    pub fn parse_str(s: &str) -> Result<Self> {
        let invalid = || DovetailError::sql("22P02", format!("invalid input syntax for type numeric: \"{s}\""));
        let trimmed = s.trim();
        let (neg, rest) = match trimmed.as_bytes().first() {
            Some(b'-') => (true, &trimmed[1..]),
            Some(b'+') => (false, &trimmed[1..]),
            _ => (false, trimmed),
        };
        let (number, exponent) = match rest.find(['e', 'E']) {
            Some(at) => (&rest[..at], rest[at + 1..].parse::<i32>().map_err(|_| invalid())?),
            None => (rest, 0),
        };
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        let digits = whole.bytes().chain(fraction.bytes()).filter(|b| *b != b'_');
        if digits.clone().any(|b| !b.is_ascii_digit()) || digits.clone().next().is_none() {
            return Err(invalid());
        }
        // How many digits are before the decimal point once the exponent is applied.
        let whole_len = whole.bytes().filter(|b| *b != b'_').count() as i64 + exponent as i64;

        let mut mantissa = 0i128;
        let mut scale = -whole_len;
        for digit in digits {
            let digit = (digit - b'0') as i128;
            let next = mantissa * 10 + digit;
            if next > MAX_I120 && scale < 0 {
                return Err(overflow());
            }
            if next > MAX_I120 || (scale >= MAX_DECIMAL_SCALE as i64 && next > 0) {
                if scale <= MAX_DECIMAL_SCALE as i64 {
                    mantissa += (digit >= 5) as i128;
                }
                break;
            }
            mantissa = next;
            scale += 1;
        }
        if scale < 0 && mantissa != 0 {
            let factor = u8::try_from(-scale).ok().and_then(pow10_i128).ok_or_else(overflow)?;
            mantissa = mantissa.checked_mul(factor).ok_or_else(overflow)?;
        }
        Self::checked(if neg { -mantissa } else { mantissa }, scale.clamp(0, MAX_DECIMAL_SCALE as i64) as u8)
    }

    fn checked(mantissa: i128, scale: u8) -> Result<Self> {
        if (MIN_I120..=MAX_I120).contains(&mantissa) {
            Ok(Self { mantissa, scale })
        } else {
            Err(overflow())
        }
    }

    pub fn rescale(self, target_scale: u8) -> Result<Self> {
        if self.scale == target_scale {
            return Ok(self);
        }
        if target_scale > self.scale {
            let factor = pow10_i128(target_scale - self.scale).ok_or_else(overflow)?;
            let mantissa = self.mantissa.checked_mul(factor).ok_or_else(overflow)?;
            Self::checked(mantissa, target_scale)
        } else {
            let Some(div) = pow10_i128(self.scale - target_scale) else {
                return Ok(Self { mantissa: 0, scale: target_scale });
            };
            let half = div / 2;
            let mantissa = if self.mantissa >= 0 {
                (self.mantissa + half) / div
            } else {
                (self.mantissa - half) / div
            };
            Ok(Self { mantissa, scale: target_scale })
        }
    }

    /// The greatest integer that is not above the value, or the smallest that is not below it.
    pub fn to_integer(self, up: bool) -> Self {
        let Some(one) = pow10_i128(self.scale) else {
            return Self::from_i64(0);
        };
        let floor = self.mantissa.div_euclid(one);
        let inexact = self.mantissa.rem_euclid(one) != 0;
        Self { mantissa: floor + (up && inexact) as i128, scale: 0 }
    }

    pub fn trunc(self, scale: u8) -> Self {
        match pow10_i128(self.scale.saturating_sub(scale)) {
            Some(div) if scale < self.scale => Self { mantissa: self.mantissa / div, scale },
            _ => self,
        }
    }

    /// Strips trailing fractional zeros for canonical equality / hashing.
    pub fn normalize(mut self) -> Self {
        if self.mantissa == 0 {
            return Self {
                mantissa: 0,
                scale: 0,
            };
        }
        while self.scale > 0 && self.mantissa % 10 == 0 {
            self.mantissa /= 10;
            self.scale -= 1;
        }
        self
    }

    pub fn align_pair(a: Self, b: Self) -> Result<(i128, i128, u8)> {
        let s = a.scale.max(b.scale);
        let ra = a.rescale(s)?;
        let rb = b.rescale(s)?;
        Ok((ra.mantissa, rb.mantissa, s))
    }

    /// `align_pair` for sums, which gives up trailing digits after the decimal point if both do not fit.
    fn align_sum(a: Self, b: Self) -> (i128, i128, u8) {
        let mut scale = a.scale.max(b.scale);
        loop {
            // At the smaller of the two scales both fit.
            match (a.rescale(scale), b.rescale(scale)) {
                (Ok(x), Ok(y)) => return (x.mantissa, y.mantissa, scale),
                _ => scale -= 1,
            }
        }
    }

    pub fn checked_add(self, rhs: Self) -> Result<Self> {
        let (a, b, s) = Self::align_sum(self, rhs);
        Self::checked(a + b, s)
    }

    pub fn checked_sub(self, rhs: Self) -> Result<Self> {
        self.checked_add(rhs.neg())
    }

    pub fn checked_mul(self, rhs: Self) -> Result<Self> {
        let scale = self.scale + rhs.scale;
        if let Some(mantissa) = self.mantissa.checked_mul(rhs.mantissa) {
            if (MIN_I120..=MAX_I120).contains(&mantissa) && scale <= MAX_DECIMAL_SCALE {
                return Ok(Self { mantissa, scale });
            }
        }
        let negative = (self.mantissa < 0) != (rhs.mantissa < 0);
        let (mantissa, scale) =
            round_product(self.mantissa.unsigned_abs(), rhs.mantissa.unsigned_abs(), scale)
                .ok_or_else(overflow)?;
        Self::checked(if negative { -mantissa } else { mantissa }, scale)
    }

    /// The quotient with the scale that PostgreSQL chooses, which gives at least 16 significant digits.
    pub fn checked_div(self, rhs: Self) -> Result<Self> {
        if rhs.mantissa == 0 {
            return Err(DovetailError::sql("22012", "division by zero"));
        }
        // PostgreSQL counts in groups of four digits: the weight of the first group and its value.
        fn first_group(d: Decimal) -> (i32, u128) {
            let mut mantissa = d.mantissa.unsigned_abs();
            if mantissa == 0 {
                return (0, 0);
            }
            let pad = (4 - d.scale % 4) % 4;
            let mut weight = -((d.scale + pad) as i32) / 4;
            // The last group is filled up with zeros, which only matters if it is also the first.
            let power = 10u128.pow(pad as u32);
            if mantissa < 10_000 / power {
                return (weight, mantissa * power);
            }
            mantissa /= 10_000 / power;
            weight += 1;
            while mantissa >= 10_000 {
                mantissa /= 10_000;
                weight += 1;
            }
            (weight, mantissa)
        }
        let ((weight1, first1), (weight2, first2)) = (first_group(self), first_group(rhs));
        let quotient_weight = weight1 - weight2 - (first1 <= first2) as i32;
        let wanted = (16 - quotient_weight * 4)
            .max(self.scale as i32)
            .max(rhs.scale as i32)
            .min(MAX_DECIMAL_SCALE as i32);

        let divisor = rhs.mantissa.unsigned_abs();
        let dividend = self.mantissa.unsigned_abs();
        let mut quotient = dividend / divisor;
        let mut rest = dividend % divisor;
        let mut scale = self.scale as i32 - rhs.scale as i32;
        while scale < wanted {
            let next = quotient * 10 + rest * 10 / divisor;
            if next > MAX_I120 as u128 {
                if scale < 0 {
                    return Err(overflow());
                }
                break;
            }
            quotient = next;
            rest = rest * 10 % divisor;
            scale += 1;
        }
        if rest * 2 >= divisor {
            quotient += 1;
        }
        let negative = (self.mantissa < 0) != (rhs.mantissa < 0);
        let quotient = quotient as i128;
        Self::checked(if negative { -quotient } else { quotient }, scale as u8)
    }

    /// The remainder of the division that truncates, so it has the sign of `self`.
    pub fn checked_rem(self, rhs: Self) -> Result<Self> {
        if rhs.mantissa == 0 {
            return Err(DovetailError::sql("22012", "division by zero"));
        }
        let (a, b, scale) = Self::align_pair(self, rhs)?;
        Ok(Self { mantissa: a % b, scale })
    }

    pub fn neg(self) -> Self {
        Self {
            mantissa: -self.mantissa,
            scale: self.scale,
        }
    }

    pub fn abs(self) -> Self {
        Self {
            mantissa: self.mantissa.abs(),
            scale: self.scale,
        }
    }

    pub fn to_f64(self) -> f64 {
        if self.mantissa.unsigned_abs() < 1 << 53 && self.scale <= 22 {
            return (self.mantissa as f64) / 10f64.powi(self.scale as i32);
        }
        self.to_string().parse().expect("a decimal is a valid float")
    }

    /// The nearest integer, a half is rounded away from zero. `None` if it is out of range.
    pub fn to_i64(self) -> Option<i64> {
        i64::try_from(self.rescale(0).ok()?.mantissa).ok()
    }

    /// Packs into a compact 16-byte fixed wire representation:
    /// `byte 0 = scale`, `bytes 1..16 = 120-bit two's-complement little-endian mantissa`.
    #[inline]
    pub fn to_bytes_16(self) -> [u8; 16] {
        let raw = self.mantissa.to_le_bytes();
        let mut out = [0u8; 16];
        out[0] = self.scale;
        out[1..16].copy_from_slice(&raw[0..15]);
        out
    }

    #[inline]
    pub fn from_bytes_16(bytes: &[u8]) -> Self {
        let scale = bytes[0];
        let sign_fill = if (bytes[15] & 0x80) != 0 { 0xFFu8 } else { 0x00u8 };
        let mut raw = [sign_fill; 16];
        raw[0..15].copy_from_slice(&bytes[1..16]);
        let mantissa = i128::from_le_bytes(raw);
        Self { mantissa, scale }
    }

    pub fn cmp_exact(self, other: Self) -> Ordering {
        if self.scale == other.scale {
            return self.mantissa.cmp(&other.mantissa);
        }
        // The parts after the decimal point fit into any scale.
        let parts = |d: Self| {
            let one = 10i128.pow(d.scale.min(MAX_DECIMAL_SCALE) as u32);
            let fill = 10i128.pow((MAX_DECIMAL_SCALE - d.scale.min(MAX_DECIMAL_SCALE)) as u32);
            (d.mantissa.div_euclid(one), d.mantissa.rem_euclid(one) * fill)
        };
        parts(self).cmp(&parts(other))
    }
}

/// `a * b` with as many of the `scale` digits after the decimal point as fit, and the scale of the result.
fn round_product(a: u128, b: u128, mut scale: u8) -> Option<(i128, u8)> {
    // Digits in base 2^32, the lowest first.
    let digits = |n: u128| [0, 32, 64, 96].map(|shift| (n >> shift) as u32 as u64);
    let mut product = [0u64; 8];
    for (i, x) in digits(a).into_iter().enumerate() {
        let mut carry = 0;
        for (j, y) in digits(b).into_iter().enumerate() {
            let sum = product[i + j] + x * y + carry;
            product[i + j] = sum & 0xFFFF_FFFF;
            carry = sum >> 32;
        }
        product[i + 4] = carry;
    }
    let mut dropped = 0;
    loop {
        let low = product[..4].iter().rev().fold(0u128, |n, digit| n << 32 | *digit as u128);
        let fits = product[4..] == [0; 4] && low < MAX_I120 as u128;
        if fits && scale <= MAX_DECIMAL_SCALE {
            return Some((low as i128 + (dropped >= 5) as i128, scale));
        }
        scale = scale.checked_sub(1)?;
        dropped = 0;
        for digit in product.iter_mut().rev() {
            let value = dropped << 32 | *digit;
            *digit = value / 10;
            dropped = value % 10;
        }
    }
}

impl PartialEq for Decimal {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_exact(*other) == Ordering::Equal
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_exact(*other)
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::hash::Hash for Decimal {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let n = self.normalize();
        n.mantissa.hash(state);
        n.scale.hash(state);
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.scale == 0 {
            return write!(f, "{}", self.mantissa);
        }
        let neg = self.mantissa < 0;
        let abs = self.mantissa.unsigned_abs();
        let s = abs.to_string();
        let scale = self.scale as usize;
        if neg {
            write!(f, "-")?;
        }
        if s.len() <= scale {
            write!(f, "0.{}{}", "0".repeat(scale - s.len()), s)
        } else {
            let split = s.len() - scale;
            write!(f, "{}.{}", &s[..split], &s[split..])
        }
    }
}

/// Reads a UUID with or without `-` and braces.
pub fn parse_uuid_str(s: &str) -> Result<[u8; 16]> {
    let invalid = || DovetailError::sql("22P02", format!("invalid input syntax for type uuid: \"{s}\""));
    let text = s.trim();
    let text = text.strip_prefix('{').and_then(|t| t.strip_suffix('}')).unwrap_or(text);
    let mut digits = [0u8; 32];
    let mut count = 0;
    for b in text.bytes().filter(|b| *b != b'-') {
        let digit = (b as char).to_digit(16).ok_or_else(invalid)?;
        *digits.get_mut(count).ok_or_else(invalid)? = digit as u8;
        count += 1;
    }
    if count != 32 {
        return Err(invalid());
    }
    Ok(std::array::from_fn(|i| digits[i * 2] << 4 | digits[i * 2 + 1]))
}

pub fn format_uuid(bytes: &[u8; 16]) -> String {
    let mut out = String::with_capacity(36);
    for (i, byte) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        for digit in [byte >> 4, byte & 15] {
            out.push(char::from_digit(digit as u32, 16).unwrap());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Decimal {
        Decimal::parse_str(s).unwrap()
    }

    #[test]
    fn exact_decimal_arithmetic_and_16byte_roundtrip() {
        assert_eq!(d("0.1").checked_add(d("0.2")).unwrap().to_string(), "0.3");
        let big = d("-123456789012345678901234.5678");
        let back = Decimal::from_bytes_16(&big.to_bytes_16());
        assert_eq!(back.to_string(), "-123456789012345678901234.5678");
    }

    #[test]
    fn division_has_the_digits_of_postgresql() {
        for (a, b, expected) in [
            ("1", "3", "0.33333333333333333333"),
            ("10", "3", "3.3333333333333333"),
            ("2", "3", "0.66666666666666666667"),
            ("100", "7", "14.2857142857142857"),
            ("1.5", "0.5", "3.0000000000000000"),
            ("-7", "2", "-3.5000000000000000"),
            ("0", "5", "0.00000000000000000000"),
        ] {
            assert_eq!(d(a).checked_div(d(b)).unwrap().to_string(), expected, "{a} / {b}");
        }
        assert!(d("1").checked_div(d("0")).is_err());
        assert_eq!(d("-7.5").checked_rem(d("2")).unwrap().to_string(), "-1.5");
    }

    #[test]
    fn overflow_is_an_error_and_equality_ignores_the_scale() {
        let max = "664613997892457936451903530140172287";
        assert!(d(max).checked_add(d("1")).is_err());
        assert!(d(max).checked_mul(d("10")).is_err());
        assert!(Decimal::parse_str("1e40").is_err());
        assert_eq!(d("1.50"), d("1.5"));
        assert!(d(max) > d("0.0000000000000000000000000001"));
        assert_eq!(d("1.5e3").to_string(), "1500");
        assert_eq!(d("2.5").rescale(0).unwrap().to_string(), "3");
        assert_eq!(d("-2.5").to_i64(), Some(-3));
    }

    #[test]
    fn uuids() {
        let text = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(format_uuid(&parse_uuid_str(text).unwrap()), text);
        assert_eq!(parse_uuid_str("{550E8400E29B41D4A716446655440000}").unwrap(), parse_uuid_str(text).unwrap());
        assert!(parse_uuid_str("550e8400").is_err());
        assert!(parse_uuid_str("é50e8400-e29b-41d4-a716-446655440000").is_err());
    }
}
