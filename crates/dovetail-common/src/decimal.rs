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

    pub fn from_f64(f: f64) -> Result<Self> {
        if !f.is_finite() {
            return Err(DovetailError::InvalidArgument(
                "Cannot convert non-finite float to DECIMAL".into(),
            ));
        }
        // Format cleanly without scientific notation drift when possible
        let s = format!("{}", f);
        Self::parse_str(&s)
    }

    pub fn parse_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(DovetailError::InvalidArgument("Empty DECIMAL literal".into()));
        }
        let (neg, rest) = if let Some(r) = trimmed.strip_prefix('-') {
            (true, r)
        } else if let Some(r) = trimmed.strip_prefix('+') {
            (false, r)
        } else {
            (false, trimmed)
        };

        // Optional scientific exponent e.g. `1.5e-3`
        let (num_part, exp_shift): (&str, i32) =
            if let Some(pos) = rest.find(|c| c == 'e' || c == 'E') {
                let e: i32 = rest[pos + 1..].parse().map_err(|_| {
                    DovetailError::InvalidArgument(format!("Invalid DECIMAL '{}'", s))
                })?;
                (&rest[..pos], e)
            } else {
                (rest, 0)
            };

        let mut digits = String::with_capacity(num_part.len());
        let mut frac_digits: i32 = 0;
        let mut seen_dot = false;
        for ch in num_part.chars() {
            if ch == '.' {
                if seen_dot {
                    return Err(DovetailError::InvalidArgument(format!(
                        "Invalid DECIMAL '{}'",
                        s
                    )));
                }
                seen_dot = true;
            } else if ch.is_ascii_digit() {
                digits.push(ch);
                if seen_dot {
                    frac_digits += 1;
                }
            } else if ch == '_' {
                continue;
            } else {
                return Err(DovetailError::InvalidArgument(format!(
                    "Invalid DECIMAL '{}'",
                    s
                )));
            }
        }
        if digits.is_empty() {
            return Err(DovetailError::InvalidArgument(format!(
                "Invalid DECIMAL '{}'",
                s
            )));
        }

        let mut mantissa: i128 = digits.parse().map_err(|_| {
            DovetailError::InvalidArgument(format!("DECIMAL overflow in '{}'", s))
        })?;
        let mut scale = frac_digits - exp_shift;
        if scale < 0 {
            let factor = pow10_i128((-scale) as u8).ok_or_else(|| {
                DovetailError::InvalidArgument(format!("DECIMAL overflow in '{}'", s))
            })?;
            mantissa = mantissa.checked_mul(factor).ok_or_else(|| {
                DovetailError::InvalidArgument(format!("DECIMAL overflow in '{}'", s))
            })?;
            scale = 0;
        }
        if scale > MAX_DECIMAL_SCALE as i32 {
            // Round to MAX_DECIMAL_SCALE
            let trim = (scale - MAX_DECIMAL_SCALE as i32) as u8;
            if let Some(div) = pow10_i128(trim) {
                mantissa = (mantissa + div / 2) / div;
            } else {
                mantissa = 0;
            }
            scale = MAX_DECIMAL_SCALE as i32;
        }
        if neg {
            mantissa = -mantissa;
        }
        if !(MIN_I120..=MAX_I120).contains(&mantissa) {
            return Err(DovetailError::InvalidArgument(format!(
                "DECIMAL magnitude out of 120-bit range in '{}'",
                s
            )));
        }
        Ok(Self {
            mantissa,
            scale: scale as u8,
        })
    }

    pub fn rescale(self, target_scale: u8) -> Result<Self> {
        if self.scale == target_scale {
            return Ok(self);
        }
        if target_scale > self.scale {
            let diff = target_scale - self.scale;
            let factor = pow10_i128(diff).ok_or_else(|| {
                DovetailError::InvalidArgument("DECIMAL rescale overflow".into())
            })?;
            let m = self
                .mantissa
                .checked_mul(factor)
                .ok_or_else(|| DovetailError::InvalidArgument("DECIMAL rescale overflow".into()))?;
            Ok(Self {
                mantissa: m,
                scale: target_scale,
            })
        } else {
            let diff = self.scale - target_scale;
            let div = pow10_i128(diff).ok_or_else(|| {
                DovetailError::InvalidArgument("DECIMAL rescale underflow".into())
            })?;
            let half = div / 2;
            let m = if self.mantissa >= 0 {
                (self.mantissa + half) / div
            } else {
                (self.mantissa - half) / div
            };
            Ok(Self {
                mantissa: m,
                scale: target_scale,
            })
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

    pub fn checked_add(self, rhs: Self) -> Result<Self> {
        let (a, b, s) = Self::align_pair(self, rhs)?;
        let m = a
            .checked_add(b)
            .ok_or_else(|| DovetailError::InvalidArgument("DECIMAL addition overflow".into()))?;
        Ok(Self {
            mantissa: m,
            scale: s,
        })
    }

    pub fn checked_sub(self, rhs: Self) -> Result<Self> {
        let (a, b, s) = Self::align_pair(self, rhs)?;
        let m = a
            .checked_sub(b)
            .ok_or_else(|| DovetailError::InvalidArgument("DECIMAL subtraction overflow".into()))?;
        Ok(Self {
            mantissa: m,
            scale: s,
        })
    }

    pub fn checked_mul(self, rhs: Self) -> Result<Self> {
        let total_scale = self.scale.saturating_add(rhs.scale);
        let m = self.mantissa.checked_mul(rhs.mantissa).ok_or_else(|| {
            DovetailError::InvalidArgument("DECIMAL multiplication overflow".into())
        })?;
        let d = Self {
            mantissa: m,
            scale: total_scale,
        };
        if total_scale > MAX_DECIMAL_SCALE {
            d.rescale(MAX_DECIMAL_SCALE)
        } else {
            Ok(d)
        }
    }

    pub fn checked_div(self, rhs: Self) -> Result<Self> {
        if rhs.mantissa == 0 {
            return Err(DovetailError::InvalidArgument(
                "DECIMAL division by zero".into(),
            ));
        }
        // Compute with at least 6 fractional digits (or max(a.scale, b.scale) + 4, capped at 12)
        let out_scale = self.scale.max(rhs.scale).max(6).min(12);
        let shift = (out_scale as i32) + (rhs.scale as i32) - (self.scale as i32);
        let scaled_num = if shift >= 0 {
            let f = pow10_i128(shift as u8).ok_or_else(|| {
                DovetailError::InvalidArgument("DECIMAL division overflow".into())
            })?;
            self.mantissa.checked_mul(f).ok_or_else(|| {
                DovetailError::InvalidArgument("DECIMAL division overflow".into())
            })?
        } else {
            let f = pow10_i128((-shift) as u8).unwrap_or(1);
            self.mantissa / f
        };
        Ok(Self {
            mantissa: scaled_num / rhs.mantissa,
            scale: out_scale,
        }
        .normalize())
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
        (self.mantissa as f64) / 10f64.powi(self.scale as i32)
    }

    pub fn to_i64(self) -> i64 {
        if self.scale == 0 {
            self.mantissa as i64
        } else if let Some(d) = pow10_i128(self.scale) {
            (self.mantissa / d) as i64
        } else {
            0
        }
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
        if let Ok((a, b, _)) = Self::align_pair(self, other) {
            a.cmp(&b)
        } else {
            self.to_f64()
                .partial_cmp(&other.to_f64())
                .unwrap_or(Ordering::Equal)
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

// ============================================================================
// Shared UUID, DATE, and TIME Binary Parse/Format Helpers (Zero-Dep)
// ============================================================================

/// Parses canonical `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` or 32-char hex UUID into 16 raw bytes.
pub fn parse_uuid_str(s: &str) -> Result<[u8; 16]> {
    let hex: String = s.trim().chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 {
        return Err(DovetailError::InvalidArgument(format!(
            "Invalid UUID string '{}'",
            s
        )));
    }
    let mut out = [0u8; 16];
    let bytes = hex.as_bytes();
    for i in 0..16 {
        let hi = hex_nibble(bytes[i * 2]).ok_or_else(|| {
            DovetailError::InvalidArgument(format!("Invalid hex digit in UUID '{}'", s))
        })?;
        let lo = hex_nibble(bytes[i * 2 + 1]).ok_or_else(|| {
            DovetailError::InvalidArgument(format!("Invalid hex digit in UUID '{}'", s))
        })?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn format_uuid(bytes: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// Howard Hinnant civil date -> days since `1970-01-01` (`i32`).
pub fn days_from_ymd(year: i64, month: u32, day: u32) -> i32 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146097 + (doe as i64) - 719468) as i32
}

pub fn ymd_from_days(days: i32) -> (i64, u32, u32) {
    let z = (days as i64) + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

/// Parses `YYYY-MM-DD` (or ISO timestamp prefix) into days since `1970-01-01`.
pub fn parse_date_str(s: &str) -> Result<i32> {
    let trimmed = s.trim();
    let date_part = trimmed
        .split(|c| c == 'T' || c == ' ')
        .next()
        .unwrap_or(trimmed);
    let parts: Vec<&str> = date_part.split('-').collect();
    if parts.len() != 3 {
        return Err(DovetailError::InvalidArgument(format!(
            "Invalid DATE string '{}'",
            s
        )));
    }
    let year: i64 = parts[0]
        .parse()
        .map_err(|_| DovetailError::InvalidArgument(format!("Invalid DATE year in '{}'", s)))?;
    let month: u32 = parts[1]
        .parse()
        .map_err(|_| DovetailError::InvalidArgument(format!("Invalid DATE month in '{}'", s)))?;
    let day: u32 = parts[2]
        .parse()
        .map_err(|_| DovetailError::InvalidArgument(format!("Invalid DATE day in '{}'", s)))?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(DovetailError::InvalidArgument(format!(
            "DATE out of range '{}'",
            s
        )));
    }
    Ok(days_from_ymd(year, month, day))
}

pub fn format_date_days(days: i32) -> String {
    let (y, m, d) = ymd_from_days(days);
    format!("{:04}-{:02}-{:02}", y, m, d)
}

/// Parses `HH:MM[:SS[.ffffff]]` into microseconds since midnight `00:00:00.000000`.
pub fn parse_time_str(s: &str) -> Result<i64> {
    let trimmed = s.trim();
    let (hms, frac_us) = if let Some(dot) = trimmed.find('.') {
        let frac = &trimmed[dot + 1..];
        let mut us_str = String::with_capacity(6);
        for c in frac.chars().take(6) {
            if c.is_ascii_digit() {
                us_str.push(c);
            }
        }
        while us_str.len() < 6 {
            us_str.push('0');
        }
        (&trimmed[..dot], us_str.parse::<i64>().unwrap_or(0))
    } else {
        (trimmed, 0)
    };
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return Err(DovetailError::InvalidArgument(format!(
            "Invalid TIME string '{}'",
            s
        )));
    }
    let h: i64 = parts[0]
        .parse()
        .map_err(|_| DovetailError::InvalidArgument(format!("Invalid TIME hour in '{}'", s)))?;
    let m: i64 = parts[1]
        .parse()
        .map_err(|_| DovetailError::InvalidArgument(format!("Invalid TIME minute in '{}'", s)))?;
    let sec: i64 = if parts.len() == 3 {
        parts[2].parse().map_err(|_| {
            DovetailError::InvalidArgument(format!("Invalid TIME second in '{}'", s))
        })?
    } else {
        0
    };
    if !(0..24).contains(&h) || !(0..60).contains(&m) || !(0..60).contains(&sec) {
        return Err(DovetailError::InvalidArgument(format!(
            "TIME out of range '{}'",
            s
        )));
    }
    Ok(((h * 3600 + m * 60 + sec) * 1_000_000) + frac_us)
}

pub fn format_time_micros(us: i64) -> String {
    let norm = us.rem_euclid(86_400 * 1_000_000);
    let total_secs = norm / 1_000_000;
    let rem_us = norm % 1_000_000;
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if rem_us == 0 {
        format!("{:02}:{:02}:{:02}", h, m, s)
    } else {
        let mut frac = format!("{:06}", rem_us);
        while frac.ends_with('0') {
            frac.pop();
        }
        format!("{:02}:{:02}:{:02}.{}", h, m, s, frac)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_decimal_arithmetic_and_16byte_roundtrip() {
        let a = Decimal::parse_str("0.1").unwrap();
        let b = Decimal::parse_str("0.2").unwrap();
        let c = Decimal::parse_str("0.3").unwrap();
        assert_eq!(a.checked_add(b).unwrap(), c);
        assert_eq!(a.checked_add(b).unwrap().to_string(), "0.3");

        let big = Decimal::parse_str("-123456789012345678901234.5678").unwrap();
        let wire = big.to_bytes_16();
        let back = Decimal::from_bytes_16(&wire);
        assert_eq!(back, big);
        assert_eq!(back.to_string(), "-123456789012345678901234.5678");
    }

    #[test]
    fn uuid_date_time_roundtrips() {
        let u = parse_uuid_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        assert_eq!(format_uuid(&u), "550e8400-e29b-41d4-a716-446655440000");

        let d = parse_date_str("2026-12-18").unwrap();
        assert_eq!(format_date_days(d), "2026-12-18");

        let t = parse_time_str("14:35:22.125").unwrap();
        assert_eq!(format_time_micros(t), "14:35:22.125");
    }
}
