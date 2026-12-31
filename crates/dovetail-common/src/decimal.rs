use std::cmp::Ordering;
use std::fmt;
use std::sync::Arc;

use crate::bignum as big;
use crate::error::{DovetailError, Result};

/// A `numeric`: digits with a fixed number of them after the decimal point, or NaN or an infinity.
///
/// Numbers of up to 35 digits are kept in place, longer ones behind a pointer. The limits are
/// those of PostgreSQL.
#[derive(Clone)]
pub struct Decimal(Repr);

/// The tag has 8 bytes, and [`Value`](crate::Value) uses it for its own too. With one byte, the 7 behind it are
/// copied in two parts that overlap, and the processor has to wait each time a value is moved twice.
#[derive(Clone)]
#[repr(u64)]
enum Repr {
    /// Every number that fits is kept like this. The scale comes first, so that there is no gap.
    Small(u8, i128),
    Big(Arc<Big>),
    /// The sign is negative.
    Infinity(bool),
    NaN,
}

struct Big {
    negative: bool,
    scale: u16,
    digits: big::Digits,
}

/// Digits after the decimal point that a number may have.
pub const MAX_SCALE: i32 = 16383;
/// Digits before the decimal point that a number may have.
const MAX_WHOLE: usize = 131072;
/// Digits after the point that division, roots and so on give at most.
pub const MAX_RESULT_SCALE: i32 = 1000;
const SMALL_SCALE: u8 = 28;
const SMALL_MAX: u128 = (1 << 119) - 1;
/// The first of 16 bytes if the number is somewhere else.
pub const ELSEWHERE: u8 = 0xFF;
const SPECIAL: u8 = 0xFE;

fn overflow() -> DovetailError {
    DovetailError::sql("22003", "value overflows numeric format")
}

fn division_by_zero() -> DovetailError {
    DovetailError::sql("22012", "division by zero")
}

impl Decimal {
    pub const NAN: Decimal = Decimal(Repr::NaN);
    pub const INFINITY: Decimal = Decimal(Repr::Infinity(false));
    pub const NEG_INFINITY: Decimal = Decimal(Repr::Infinity(true));

    /// `mantissa / 10^scale`
    pub fn new(mantissa: i128, scale: u8) -> Self {
        if mantissa.unsigned_abs() <= SMALL_MAX && scale <= SMALL_SCALE {
            return Self(Repr::Small(scale, mantissa));
        }
        let digits = big::from_u128(mantissa.unsigned_abs());
        Self(Repr::Big(Arc::new(Big { negative: mantissa < 0, scale: scale as u16, digits })))
    }

    /// What [`Decimal::new`] makes this number from, if it is kept in place.
    #[inline]
    pub fn small(&self) -> Option<(i128, u8)> {
        if let Repr::Small(scale, n) = self.0 { Some((n, scale)) } else { None }
    }

    pub const fn from_i64(n: i64) -> Self {
        Self(Repr::Small(0, n as i128))
    }

    /// `digits / 10^scale`, rounded if there are too many digits after the point.
    pub fn from_digits(negative: bool, digits: big::Digits, scale: i32) -> Result<Self> {
        let (digits, scale) = match scale {
            ..0 => (big::shift_up(&digits, -scale as usize), 0),
            0..=MAX_SCALE => (digits, scale),
            _ => (big::round_down(&digits, (scale - MAX_SCALE) as usize), MAX_SCALE),
        };
        if scale <= SMALL_SCALE as i32 {
            if let Some(n) = big::to_u128(&digits).filter(|n| *n <= SMALL_MAX) {
                return Ok(Self(Repr::Small(scale as u8, if negative { -(n as i128) } else { n as i128 })));
            }
        }
        if big::len(&digits) > MAX_WHOLE + scale as usize {
            return Err(overflow());
        }
        let negative = negative && !digits.is_empty();
        Ok(Self(Repr::Big(Arc::new(Big { negative, scale: scale as u16, digits }))))
    }

    /// The sign, the digits and how many of them are after the point. Not for NaN and infinities.
    pub fn parts(&self) -> (bool, big::Digits, i32) {
        match &self.0 {
            Repr::Small(scale, n) => (*n < 0, big::from_u128(n.unsigned_abs()), *scale as i32),
            Repr::Big(b) => (b.negative, b.digits.clone(), b.scale as i32),
            Repr::Infinity(_) | Repr::NaN => (false, vec![], 0),
        }
    }

    pub fn is_nan(&self) -> bool {
        matches!(self.0, Repr::NaN)
    }

    pub fn is_infinite(&self) -> bool {
        matches!(self.0, Repr::Infinity(_))
    }

    pub fn is_finite(&self) -> bool {
        matches!(self.0, Repr::Small(..) | Repr::Big(_))
    }

    pub fn is_zero(&self) -> bool {
        self.signum() == 0 && self.is_finite()
    }

    /// -1, 0 or 1; 0 for NaN.
    pub fn signum(&self) -> i32 {
        match &self.0 {
            Repr::Small(_, n) => n.signum() as i32,
            Repr::Big(b) if b.digits.is_empty() => 0,
            Repr::Big(b) => if b.negative { -1 } else { 1 },
            Repr::Infinity(negative) => if *negative { -1 } else { 1 },
            Repr::NaN => 0,
        }
    }

    pub fn is_negative(&self) -> bool {
        self.signum() < 0
    }

    /// How many digits are shown after the decimal point.
    pub fn scale(&self) -> i32 {
        match &self.0 {
            Repr::Small(scale, _) => *scale as i32,
            Repr::Big(b) => b.scale as i32,
            _ => 0,
        }
    }

    /// The digits without sign and point.
    pub fn digits(&self) -> String {
        match &self.0 {
            Repr::Small(_, n) => n.unsigned_abs().to_string(),
            _ => big::to_text(&self.parts().1),
        }
    }

    /// The value of `f` at the precision that PostgreSQL uses for the conversion, 15 digits.
    pub fn from_f64(f: f64) -> Result<Self> {
        Ok(Self::parse_str(&format!("{f:.14e}"))?.normalize())
    }

    pub fn parse_str(s: &str) -> Result<Self> {
        let invalid = || DovetailError::sql("22P02", format!("invalid input syntax for type numeric: \"{s}\""));
        let trimmed = s.trim();
        let (negative, rest) = match trimmed.as_bytes().first() {
            Some(b'-') => (true, &trimmed[1..]),
            Some(b'+') => (false, &trimmed[1..]),
            _ => (false, trimmed),
        };
        if !rest.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
            return match rest.to_ascii_lowercase().as_str() {
                "nan" if rest.len() == trimmed.len() => Ok(Self::NAN),
                "inf" | "infinity" => Ok(Self(Repr::Infinity(negative))),
                _ => Err(invalid()),
            };
        }
        for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
            if let Some(digits) = rest.get(..2).filter(|p| p.eq_ignore_ascii_case(prefix)).map(|_| &rest[2..]) {
                // Here an underscore may also come first.
                let text = without_underscores(&format!("0{digits}"), radix).filter(|t| t.len() > 1).ok_or_else(invalid)?;
                let add = |all: big::Digits, d: u8| {
                    big::add(&big::mul_small(&all, radix), &big::from_u128((d as char).to_digit(radix).unwrap() as u128))
                };
                return Self::from_digits(negative, text.into_iter().fold(vec![], add), 0);
            }
        }
        let (number, exponent) = match rest.find(['e', 'E']) {
            Some(at) => {
                let (sign, digits) = match rest[at + 1..].strip_prefix('-') {
                    Some(digits) => (-1, digits),
                    None => (1, rest[at + 1..].strip_prefix('+').unwrap_or(&rest[at + 1..])),
                };
                let digits = without_underscores(digits, 10).filter(|d| !d.is_empty()).ok_or_else(invalid)?;
                let value = digits.iter().fold(0i32, |n, d| n.saturating_mul(10).saturating_add((d - b'0') as i32));
                if value >= i32::MAX / 2 {
                    return Err(invalid());
                }
                (&rest[..at], sign * value)
            }
            None => (rest, 0),
        };
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        let mut digits = without_underscores(whole, 10).ok_or_else(invalid)?;
        let fraction = without_underscores(fraction, 10).ok_or_else(invalid)?;
        if digits.is_empty() && fraction.is_empty() {
            return Err(invalid());
        }
        digits.extend(&fraction);
        let scale = fraction.len() as i64 - exponent as i64;
        let zeros = digits.iter().take_while(|d| **d == b'0').count();
        // The number of digits before the point.
        if scale > MAX_SCALE as i64 || (zeros < digits.len() && (digits.len() - zeros) as i64 - scale > MAX_WHOLE as i64) {
            return Err(overflow());
        }
        if digits.len() <= 35 && (0..=SMALL_SCALE as i64).contains(&scale) {
            let n = digits.iter().fold(0i128, |n, d| n * 10 + (d - b'0') as i128);
            if n as u128 <= SMALL_MAX {
                return Ok(Self(Repr::Small(scale as u8, if negative { -n } else { n })));
            }
        }
        let digits = big::from_text(&digits);
        let scale = if digits.is_empty() { scale.max(0) } else { scale };
        Self::from_digits(negative, digits, scale as i32)
    }

    /// Rounds to this many digits after the point, or if negative, before it. A half is rounded
    /// away from zero.
    pub fn rescale(&self, scale: i32) -> Result<Self> {
        self.change_scale(scale, big::round_down)
    }

    pub fn trunc(&self, scale: i32) -> Result<Self> {
        self.change_scale(scale, |digits, n| big::shift_down(digits, n).0)
    }

    fn change_scale(&self, scale: i32, drop: fn(&[u32], usize) -> big::Digits) -> Result<Self> {
        let scale = scale.clamp(-(MAX_WHOLE as i32) - 1, MAX_SCALE);
        if self.scale() == scale || !self.is_finite() {
            return Ok(self.clone());
        }
        if let (Repr::Small(old, n), true) = (&self.0, (0..=SMALL_SCALE as i32).contains(&scale)) {
            if scale > *old as i32 {
                let power = 10i128.pow((scale - *old as i32) as u32);
                if let Some(n) = n.checked_mul(power).filter(|n| n.unsigned_abs() <= SMALL_MAX) {
                    return Ok(Self(Repr::Small(scale as u8, n)));
                }
            }
        }
        let (negative, digits, old) = self.parts();
        if scale > old {
            return Self::from_digits(negative, big::shift_up(&digits, (scale - old) as usize), scale);
        }
        Self::from_digits(negative, drop(&digits, (old - scale) as usize), scale)
    }

    /// The greatest integer that is not above the value, or the smallest that is not below it.
    pub fn to_integer(&self, up: bool) -> Result<Self> {
        let whole = self.trunc(0)?;
        match self.cmp(&whole) {
            Ordering::Greater if up => whole.checked_add(&Self::from_i64(1)),
            Ordering::Less if !up => whole.checked_sub(&Self::from_i64(1)),
            _ => Ok(whole),
        }
    }

    /// Without zeros at the end of the digits after the point.
    pub fn normalize(&self) -> Self {
        match &self.0 {
            Repr::Small(_, 0) => Self::from_i64(0),
            Repr::Small(scale, n) => {
                let (mut n, mut scale) = (*n, *scale);
                while scale > 0 && n % 10 == 0 {
                    n /= 10;
                    scale -= 1;
                }
                Self(Repr::Small(scale, n))
            }
            Repr::Big(b) => {
                let text = big::to_text(&b.digits);
                let zeros = text.len() - text.trim_end_matches('0').len();
                let drop = if b.digits.is_empty() { b.scale as usize } else { zeros.min(b.scale as usize) };
                let digits = big::shift_down(&b.digits, drop).0;
                Self::from_digits(b.negative, digits, b.scale as i32 - drop as i32).unwrap_or_else(|_| self.clone())
            }
            _ => self.clone(),
        }
    }

    pub fn checked_add(&self, rhs: &Self) -> Result<Self> {
        if let (Repr::Small(scale1, a), Repr::Small(scale2, b)) = (&self.0, &rhs.0) {
            let scale = *scale1.max(scale2);
            let same = |n: &i128, old: u8| if old == scale { Some(*n) } else { n.checked_mul(10i128.pow((scale - old) as u32)) };
            if let Some(sum) = same(a, *scale1).zip(same(b, *scale2)).and_then(|(a, b)| a.checked_add(b)) {
                return Ok(Self::new(sum, scale));
            }
        }
        match (&self.0, &rhs.0) {
            (Repr::NaN, _) | (_, Repr::NaN) => return Ok(Self::NAN),
            (Repr::Infinity(a), Repr::Infinity(b)) => return Ok(if a == b { self.clone() } else { Self::NAN }),
            (Repr::Infinity(_), _) => return Ok(self.clone()),
            (_, Repr::Infinity(_)) => return Ok(rhs.clone()),
            _ => {}
        }
        let ((negative1, a, scale1), (negative2, b, scale2)) = (self.parts(), rhs.parts());
        let scale = scale1.max(scale2);
        let (a, b) = (big::shift_up(&a, (scale - scale1) as usize), big::shift_up(&b, (scale - scale2) as usize));
        match (negative1 == negative2, big::cmp(&a, &b)) {
            (true, _) => Self::from_digits(negative1, big::add(&a, &b), scale),
            (_, Ordering::Less) => Self::from_digits(negative2, big::sub(&b, &a), scale),
            _ => Self::from_digits(negative1, big::sub(&a, &b), scale),
        }
    }

    pub fn checked_sub(&self, rhs: &Self) -> Result<Self> {
        self.checked_add(&rhs.neg())
    }

    pub fn checked_mul(&self, rhs: &Self) -> Result<Self> {
        if let (Repr::Small(scale1, a), Repr::Small(scale2, b)) = (&self.0, &rhs.0) {
            if let Some(product) = a.checked_mul(*b) {
                return Ok(Self::new(product, scale1 + scale2));
            }
        }
        if self.is_nan() || rhs.is_nan() {
            return Ok(Self::NAN);
        }
        if self.is_infinite() || rhs.is_infinite() {
            return Ok(match self.signum() * rhs.signum() {
                0 => Self::NAN,
                sign => Self(Repr::Infinity(sign < 0)),
            });
        }
        let ((negative1, a, scale1), (negative2, b, scale2)) = (self.parts(), rhs.parts());
        Self::from_digits(negative1 != negative2, big::mul(&a, &b), scale1 + scale2)
    }

    /// The position and the value of the first group of four digits, as PostgreSQL keeps them.
    pub fn first_group(&self) -> (i32, u32) {
        let digits = self.digits();
        if self.signum() == 0 {
            return (0, 0);
        }
        let before_point = digits.len() as i32 - self.scale();
        let weight = (before_point - 1).div_euclid(4);
        let in_group = (before_point - weight * 4) as usize;
        let group = digits.bytes().chain(std::iter::repeat(b'0')).take(in_group);
        (weight, group.fold(0, |n, d| n * 10 + (d - b'0') as u32))
    }

    /// The digits after the point that PostgreSQL gives a quotient: at least 16 significant ones.
    fn quotient_scale(&self, rhs: &Self) -> i32 {
        let ((weight1, first1), (weight2, first2)) = (self.first_group(), rhs.first_group());
        let weight = weight1 - weight2 - (first1 <= first2) as i32;
        (16 - weight * 4).max(self.scale()).max(rhs.scale()).clamp(0, MAX_RESULT_SCALE)
    }

    pub fn checked_div(&self, rhs: &Self) -> Result<Self> {
        if self.is_nan() || rhs.is_nan() {
            return Ok(Self::NAN);
        }
        if rhs.is_zero() {
            return Err(division_by_zero());
        }
        match (self.is_infinite(), rhs.is_infinite()) {
            (true, true) => Ok(Self::NAN),
            (true, false) => Ok(Self(Repr::Infinity(self.is_negative() != rhs.is_negative()))),
            (false, true) => Ok(Self::from_i64(0)),
            _ => self.div_to(rhs, self.quotient_scale(rhs)),
        }
    }

    /// The quotient of two finite numbers, rounded to `scale` digits after the point.
    pub fn div_to(&self, rhs: &Self, scale: i32) -> Result<Self> {
        if rhs.is_zero() {
            return Err(division_by_zero());
        }
        if let (Repr::Small(scale1, a), Repr::Small(scale2, b)) = (&self.0, &rhs.0) {
            let power = 10u128.checked_pow((scale + *scale2 as i32 - *scale1 as i32).max(-1) as u32);
            if let Some(a10) = power.and_then(|p| a.unsigned_abs().checked_mul(p)) {
                let b10 = b.unsigned_abs();
                let quotient = a10 / b10 + (a10 % b10 * 2 >= b10) as u128;
                if quotient <= SMALL_MAX && scale <= SMALL_SCALE as i32 {
                    let quotient = quotient as i128;
                    return Ok(Self(Repr::Small(scale as u8, if (*a < 0) != (*b < 0) { -quotient } else { quotient })));
                }
            }
        }
        let ((negative1, mut a, scale1), (negative2, mut b, scale2)) = (self.parts(), rhs.parts());
        match scale + scale2 - scale1 {
            up @ 0.. => a = big::shift_up(&a, up as usize),
            down => b = big::shift_up(&b, -down as usize),
        }
        let (mut quotient, rest) = big::div(&a, &b);
        if big::cmp(&big::mul_small(&rest, 2), &b).is_ge() {
            quotient = big::add(&quotient, &[1]);
        }
        Self::from_digits(negative1 != negative2, quotient, scale)
    }

    /// The quotient without the digits after the point.
    pub fn div_whole(&self, rhs: &Self) -> Result<Self> {
        if !self.is_finite() || !rhs.is_finite() || rhs.is_zero() {
            return self.checked_div(rhs);
        }
        self.checked_sub(&self.checked_rem(rhs)?)?.div_to(rhs, 0)
    }

    /// The remainder of the division that truncates, so it has the sign of `self`.
    pub fn checked_rem(&self, rhs: &Self) -> Result<Self> {
        if self.is_nan() || rhs.is_nan() {
            return Ok(Self::NAN);
        }
        if rhs.is_zero() {
            return Err(division_by_zero());
        }
        if self.is_infinite() {
            return Ok(Self::NAN);
        }
        if rhs.is_infinite() {
            return Ok(self.clone());
        }
        if let (Repr::Small(scale1, a), Repr::Small(scale2, b)) = (&self.0, &rhs.0) {
            if scale1 == scale2 {
                return Ok(Self(Repr::Small(*scale1, a % b)));
            }
        }
        let ((negative, a, scale1), (_, b, scale2)) = (self.parts(), rhs.parts());
        let scale = scale1.max(scale2);
        let (a, b) = (big::shift_up(&a, (scale - scale1) as usize), big::shift_up(&b, (scale - scale2) as usize));
        Self::from_digits(negative, big::div(&a, &b).1, scale)
    }

    pub fn neg(&self) -> Self {
        Self(match &self.0 {
            Repr::Small(scale, n) => Repr::Small(*scale, -n),
            Repr::Big(b) => {
                let negative = !b.negative && !b.digits.is_empty();
                Repr::Big(Arc::new(Big { negative, scale: b.scale, digits: b.digits.clone() }))
            }
            Repr::Infinity(negative) => Repr::Infinity(!negative),
            Repr::NaN => Repr::NaN,
        })
    }

    pub fn abs(&self) -> Self {
        if self.is_negative() { self.neg() } else { self.clone() }
    }

    pub fn to_f64(&self) -> f64 {
        match &self.0 {
            Repr::Small(scale, n) if Self::is_exact(*n, *scale) => *n as f64 / 10f64.powi(*scale as i32),
            Repr::NaN => f64::NAN,
            Repr::Infinity(negative) => if *negative { f64::NEG_INFINITY } else { f64::INFINITY },
            _ => self.to_string().parse().expect("a decimal is a valid float"),
        }
    }

    /// If a float holds the digits and the power of ten exactly, so that their quotient is the nearest float.
    #[inline]
    fn is_exact(digits: i128, scale: u8) -> bool {
        digits.unsigned_abs() < 1 << 53 && scale <= 22
    }

    /// The product as a float, without the number in between. `None` if that needs more care.
    #[inline]
    pub fn mul_to_f64(&self, rhs: &Self) -> Option<f64> {
        let (Repr::Small(scale1, a), Repr::Small(scale2, b)) = (&self.0, &rhs.0) else { return None };
        let (a, b) = (i64::try_from(*a).ok()?, i64::try_from(*b).ok()?);
        let (product, scale) = (a.checked_mul(b)? as i128, scale1.checked_add(*scale2)?);
        Self::is_exact(product, scale).then(|| product as i64 as f64 / 10f64.powi(scale as i32))
    }

    /// The nearest integer, a half is rounded away from zero. `None` if it is out of range.
    pub fn to_i64(&self) -> Option<i64> {
        match self.rescale(0).ok()?.0 {
            Repr::Small(_, n) => i64::try_from(n).ok(),
            _ => None,
        }
    }

    /// The form in rows if it has at most 16 bytes: the scale and 120 bits.
    pub fn to_bytes_16(&self) -> Option<[u8; 16]> {
        let mut out = [0u8; 16];
        match &self.0 {
            Repr::Small(scale, n) => {
                out[0] = *scale;
                out[1..16].copy_from_slice(&n.to_le_bytes()[..15]);
            }
            Repr::Big(_) => return None,
            Repr::NaN => out[0] = SPECIAL,
            Repr::Infinity(negative) => (out[0], out[1]) = (SPECIAL, 1 + *negative as u8),
        }
        Some(out)
    }

    /// If the form with 16 bytes holds digits, not NaN or infinity.
    pub fn is_number_16(bytes: &[u8; 16]) -> bool {
        bytes[0] != SPECIAL
    }

    pub fn from_bytes_16(bytes: &[u8; 16]) -> Self {
        if bytes[0] == SPECIAL {
            return match bytes[1] {
                0 => Self::NAN,
                kind => Self(Repr::Infinity(kind == 2)),
            };
        }
        let mut raw = [if bytes[15] & 0x80 != 0 { 0xFF } else { 0 }; 16];
        raw[..15].copy_from_slice(&bytes[1..]);
        Self::new(i128::from_le_bytes(raw), bytes[0])
    }

    /// The form of numbers that need more than 16 bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let (negative, digits, scale) = self.parts();
        let mut out = vec![negative as u8];
        out.extend((scale as u16).to_le_bytes());
        digits.iter().for_each(|d| out.extend(d.to_le_bytes()));
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let corrupt = || DovetailError::Corruption("A numeric value cannot be read".into());
        let [negative, low, high, digits @ ..] = bytes else { return Err(corrupt()) };
        let digits = digits.chunks_exact(4).map(|d| u32::from_le_bytes(d.try_into().unwrap())).collect();
        Self::from_digits(*negative != 0, digits, u16::from_le_bytes([*low, *high]) as i32).map_err(|_| corrupt())
    }

    fn cmp_exact(&self, other: &Self) -> Ordering {
        if let (Repr::Small(scale1, a), Repr::Small(scale2, b)) = (&self.0, &other.0) {
            if scale1 == scale2 {
                return a.cmp(b);
            }
            let scale = scale1.max(scale2);
            let same = |n: &i128, old: &u8| n.checked_mul(10i128.pow((scale - old) as u32));
            if let (Some(a), Some(b)) = (same(a, scale1), same(b, scale2)) {
                return a.cmp(&b);
            }
        }
        // NaN is above everything.
        let rank = |d: &Self| match d.0 {
            Repr::NaN => 4,
            Repr::Infinity(negative) => if negative { 0 } else { 3 },
            _ => 1 + (d.signum() >= 0) as i32,
        };
        match rank(self).cmp(&rank(other)) {
            Ordering::Equal if self.is_finite() => {}
            different => return different,
        }
        let ((negative, a, scale1), (_, b, scale2)) = (self.parts(), other.parts());
        let scale = scale1.max(scale2);
        let (a, b) = (big::shift_up(&a, (scale - scale1) as usize), big::shift_up(&b, (scale - scale2) as usize));
        if negative { big::cmp(&b, &a) } else { big::cmp(&a, &b) }
    }
}

/// The digits of a text in which an underscore may be between two digits.
fn without_underscores(text: &str, radix: u32) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    let mut last = b'_';
    for b in text.bytes() {
        if b != b'_' && !(b as char).is_digit(radix) || b == b'_' && last == b'_' {
            return None;
        }
        if b != b'_' {
            out.push(b);
        }
        last = b;
    }
    (text.is_empty() || last != b'_').then_some(out)
}

impl PartialEq for Decimal {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_exact(other) == Ordering::Equal
    }
}

impl Eq for Decimal {}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_exact(other)
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::hash::Hash for Decimal {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let d = self.normalize();
        match d.to_bytes_16() {
            Some(bytes) => bytes.hash(state),
            None => d.to_bytes().hash(state),
        }
    }
}

impl fmt::Debug for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Decimal({self})")
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Repr::NaN => return write!(f, "NaN"),
            Repr::Infinity(negative) => return write!(f, "{}Infinity", if negative { "-" } else { "" }),
            Repr::Small(0, n) => return write!(f, "{n}"),
            _ => {}
        }
        if self.is_negative() {
            write!(f, "-")?;
        }
        let digits = self.digits();
        let scale = self.scale() as usize;
        match digits.len().checked_sub(scale) {
            Some(whole) if scale == 0 => write!(f, "{}", &digits[..whole]),
            Some(whole @ 1..) => write!(f, "{}.{}", &digits[..whole], &digits[whole..]),
            _ => write!(f, "0.{}{}", "0".repeat(scale - digits.len()), digits),
        }
    }
}

/// Reads a UUID with or without `-` and braces.
pub fn parse_uuid_str(s: &str) -> Result<[u8; 16]> {
    let invalid = || DovetailError::sql("22P02", format!("invalid input syntax for type uuid: \"{s}\""));
    let text = s.strip_prefix('{').and_then(|t| t.strip_suffix('}')).unwrap_or(s);
    let mut digits = [0u8; 32];
    let mut count = 0;
    let mut last = b'-';
    for b in text.bytes() {
        // A hyphen may follow every group of four digits but the last one.
        let is_hyphen = b == b'-' && last != b'-' && count % 4 == 0 && count < 32;
        last = b;
        if is_hyphen {
            continue;
        }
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
    fn products_as_floats_are_the_nearest_ones() {
        let numbers = [
            "0", "0.0", "-0.5", "0.5", "1", "-1", "3", "0.1", "0.3", "-0.07", "1.005", "99.99", "1e-15", "0.000000000001", "123456789.123", "94906265.62",
            "9007199254740991", "9007199254740992", "9007199254740993", "-9007199254740993", "9223372036854775807", "99999999999999999999999999999999999",
            "123456789012345678901234567890123456789012.5", "NaN", "Infinity", "-Infinity",
        ];
        let mut quick = 0;
        for a in numbers {
            for b in numbers {
                let (x, y) = (Decimal::parse_str(a).unwrap(), Decimal::parse_str(b).unwrap());
                let Some(n) = x.mul_to_f64(&y) else { continue };
                let product = x.checked_mul(&y).unwrap();
                assert_eq!(n.to_bits(), product.to_string().parse::<f64>().unwrap().to_bits(), "{a} * {b}");
                assert_eq!(n.to_bits(), product.to_f64().to_bits(), "{a} * {b}");
                quick += 1;
            }
        }
        assert!(quick > 150, "{quick}");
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
            ("12.345", "99999999999999999999.99", "0.000000000000000000123450000000000000"),
        ] {
            assert_eq!(d(a).checked_div(&d(b)).unwrap().to_string(), expected, "{a} / {b}");
        }
        assert!(d("1").checked_div(&d("0")).is_err());
        assert_eq!(d("-7.5").checked_rem(&d("2")).unwrap().to_string(), "-1.5");
        assert_eq!(d("-7.5").div_whole(&d("2")).unwrap().to_string(), "-3");
    }

    #[test]
    fn no_digit_is_lost() {
        let sum = d("123456789012345678901234567890.123456789").checked_add(&d("0.000000000000000000001")).unwrap();
        assert_eq!(sum.to_string(), "123456789012345678901234567890.123456789000000000001");
        assert_eq!(sum.checked_sub(&d("123456789012345678901234567890.123456789")).unwrap(), d("1e-21"));
        let max = "664613997892457936451903530140172287";
        assert_eq!(d(max).checked_add(&d("1")).unwrap().to_string(), "664613997892457936451903530140172288");
        assert_eq!(d(max).checked_mul(&d(max)).unwrap().checked_div(&d(max)).unwrap(), d(max));
        assert_eq!(d("0.1").checked_add(&d("0.2")).unwrap().to_string(), "0.3");
        assert!(Decimal::parse_str("1e131072").is_err());
        assert_eq!(d("1e131071").to_string().len(), 131072);
        assert!(d("9e131071").checked_add(&d("9e131071")).is_err());
    }

    /// The identities `(a / b) * b + a % b = a` and so on for numbers of many lengths.
    #[test]
    fn long_numbers_keep_the_laws_of_arithmetic() {
        let mut seed = 7u64;
        let mut number = |most: u64| {
            let mut next = || {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                seed >> 33
            };
            let len = next() % most + 1;
            // Many zeros and nines find mistakes in the division.
            let digits: String = (0..len).map(|_| ["0", "9", "5", "1", "0", "9"][next() as usize % 6]).collect();
            d(&format!("{}{digits}e-{}", ["", "-"][next() as usize % 2], next() % 30))
        };
        for _ in 0..3000 {
            let (a, b, c) = (number(90), number(50), number(40));
            assert_eq!(a.checked_add(&b).unwrap().checked_sub(&b).unwrap(), a);
            let left = a.checked_add(&b).unwrap().checked_mul(&c).unwrap();
            assert_eq!(left, a.checked_mul(&c).unwrap().checked_add(&b.checked_mul(&c).unwrap()).unwrap());
            if !b.is_zero() {
                let rest = a.checked_rem(&b).unwrap();
                assert!(rest.abs() < b.abs());
                let whole = a.div_whole(&b).unwrap();
                assert_eq!(whole.checked_mul(&b).unwrap().checked_add(&rest).unwrap(), a);
            }
            for n in [&a, &c, &a.checked_mul(&b).unwrap()] {
                assert_eq!(d(&n.to_string()), *n);
                assert_eq!(n.to_bytes_16().map_or_else(|| Decimal::from_bytes(&n.to_bytes()).unwrap(), |b| Decimal::from_bytes_16(&b)), *n);
                let square = n.checked_mul(n).unwrap();
                let (_, digits, scale) = square.parts();
                assert_eq!(Decimal::from_digits(false, big::sqrt(&digits), scale / 2).unwrap(), n.abs());
            }
        }
    }

    #[test]
    fn input_and_rounding() {
        for (text, expected) in [
            ("1.5e3", "1500"), ("1e-3", "0.001"), (" -7.50 ", "-7.50"), ("1_000.2_5", "1000.25"), ("0x1F", "31"), ("-0b101", "-5"),
            (".5", "0.5"), ("5.", "5"), ("nan", "NaN"), ("-inf", "-Infinity"), ("+Infinity", "Infinity"), ("0e5", "0"), ("-0", "0"),
            ("1e40", "10000000000000000000000000000000000000000"),
        ] {
            assert_eq!(d(text).to_string(), expected, "{text}");
        }
        for text in ["", "-", ".", "1__0", "_1", "1_", "1e", "e5", "1.5x", "-nan", "0x", "1 2", "0xG"] {
            assert!(Decimal::parse_str(text).is_err(), "{text}");
        }
        assert_eq!(d("1.50"), d("1.5"));
        assert_eq!(d("2.5").rescale(0).unwrap().to_string(), "3");
        assert_eq!(d("-1250").rescale(-2).unwrap().to_string(), "-1300");
        assert_eq!(d("50").rescale(-3).unwrap().to_string(), "0");
        assert_eq!(d("-2.5").to_i64(), Some(-3));
        assert_eq!(d("-2.5").to_integer(false).unwrap().to_string(), "-3");
        assert_eq!(d("-2.5").to_integer(true).unwrap().to_string(), "-2");
        assert_eq!(d("1e30").to_i64(), None);
        let order = ["-inf", "-1e50", "-1", "0", "1e-50", "1e-20", "1", "1e50", "inf", "nan"].map(d);
        assert!(order.windows(2).all(|w| w[0] < w[1]));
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
