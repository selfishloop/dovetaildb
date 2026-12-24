//! Roots, powers and logarithms of `numeric`. They are computed with pairs of floats, which gives
//! about 31 digits, and rounded to the digits that PostgreSQL shows.

use dovetail_common::decimal::MAX_DECIMAL_SCALE;
use dovetail_common::{Decimal, DovetailError, Result};

/// The sum of a float and a much smaller one.
#[derive(Clone, Copy, Debug)]
struct Pair(f64, f64);

const LN_2: Pair = Pair(std::f64::consts::LN_2, 2.319_046_813_846_299_6e-17);

impl Pair {
    fn sum(a: f64, b: f64) -> Pair {
        let s = a + b;
        let t = s - a;
        Pair(s, (a - (s - t)) + (b - t))
    }

    fn add(self, other: Pair) -> Pair {
        let s = Pair::sum(self.0, other.0);
        Pair::sum(s.0, s.1 + self.1 + other.1)
    }

    fn neg(self) -> Pair {
        Pair(-self.0, -self.1)
    }

    fn mul(self, other: Pair) -> Pair {
        let p = self.0 * other.0;
        let error = self.0.mul_add(other.0, -p);
        Pair::sum(p, error + self.0 * other.1 + self.1 * other.0)
    }

    fn div(self, other: Pair) -> Pair {
        let mut quotient = Pair(self.0 / other.0, 0.0);
        for _ in 0..2 {
            let rest = self.add(quotient.mul(other).neg());
            quotient = quotient.add(Pair(rest.0 / other.0, 0.0));
        }
        quotient
    }

    fn scale(self, factor: f64) -> Pair {
        self.mul(Pair(factor, 0.0))
    }

    fn power_of_ten(n: u32) -> Pair {
        // Up to 10^22 a power of ten is a float.
        (0..n.div_ceil(22)).fold(Pair(1.0, 0.0), |p, i| p.scale(10f64.powi((n - i * 22).min(22) as i32)))
    }

    fn from(d: Decimal) -> Pair {
        let mut rest = d.mantissa.unsigned_abs();
        let mut parts = vec![];
        while rest > 0 {
            parts.push((rest & 0xffff_ffff) as f64);
            rest >>= 32;
        }
        let value = parts.iter().rev().fold(Pair(0.0, 0.0), |v, p| v.scale(4_294_967_296.0).add(Pair(*p, 0.0)));
        let value = value.div(Pair::power_of_ten(d.scale as u32));
        if d.mantissa < 0 { value.neg() } else { value }
    }

    fn round(self, digits: i32) -> Result<Decimal> {
        let scale = digits.clamp(0, MAX_DECIMAL_SCALE as i32) as u32;
        let mut scale = scale;
        // Fewer digits after the point if there are too many before it.
        while scale > 0 && self.0.abs() * 10f64.powi(scale as i32) > 1e34 {
            scale -= 1;
        }
        let v = self.mul(Pair::power_of_ten(scale));
        if v.0.is_nan() || v.0.abs() > 1e34 || (scale == 0 && v.0.abs() > 1e30) {
            return Err(DovetailError::sql("22003", "value overflows numeric format"));
        }
        let whole = v.0.floor();
        let rest = (v.0 - whole) + v.1;
        Ok(Decimal::new(whole as i128 + (rest + 0.5).floor() as i128, scale as u8))
    }

    fn exp(self) -> Pair {
        let k = (self.0 / LN_2.0).round();
        let r = self.add(LN_2.scale(-k)).scale(1.0 / 256.0);
        let (mut term, mut sum) = (Pair(1.0, 0.0), Pair(1.0, 0.0));
        for i in 1..=14 {
            term = term.mul(r).div(Pair(i as f64, 0.0));
            sum = sum.add(term);
        }
        for _ in 0..8 {
            sum = sum.mul(sum);
        }
        let factor = 2f64.powi(k as i32);
        Pair(sum.0 * factor, sum.1 * factor)
    }

    fn ln(self) -> Pair {
        let guess = Pair(self.0.ln(), 0.0);
        let error = self.mul(guess.neg().exp()).add(Pair(-1.0, 0.0));
        guess.add(error).add(error.mul(error).scale(-0.5))
    }
}

/// The position and the value of the first group of four digits.
fn first_group(d: Decimal) -> (i32, u32) {
    let digits = d.mantissa.unsigned_abs().to_string();
    if d.mantissa == 0 {
        return (0, 0);
    }
    let before_point = digits.len() as i32 - d.scale as i32;
    let weight = (before_point - 1).div_euclid(4);
    let in_group = (before_point - weight * 4) as usize;
    let group = digits.chars().chain(std::iter::repeat('0')).take(in_group).collect::<String>();
    (weight, group.parse().unwrap_or(0))
}

/// The power of ten of the first digit of `ln(d)`.
fn ln_weight(d: Decimal) -> i32 {
    let x = d.to_f64();
    if (0.9..=1.1).contains(&x) {
        return match d.checked_sub(Decimal::from_i64(1)) {
            Ok(rest) if rest.mantissa != 0 => {
                let (weight, group) = first_group(rest);
                weight * 4 + (group as f64).log10() as i32
            }
            _ => 0,
        };
    }
    x.ln().abs().log10() as i32
}

pub fn sqrt(d: Decimal) -> Result<Decimal> {
    if d.mantissa < 0 {
        return Err(DovetailError::sql("2201F", "cannot take square root of a negative number"));
    }
    sqrt_to(d, (16 - ((first_group(d).0 + 1) * 2 - 1)).max(d.scale as i32))
}

/// The square root of a number that is not negative with this many digits after the point.
pub fn sqrt_to(d: Decimal, digits: i32) -> Result<Decimal> {
    if d.mantissa == 0 {
        return Decimal::from_i64(0).rescale(digits.min(MAX_DECIMAL_SCALE as i32) as u8);
    }
    let x = Pair::from(d);
    let mut root = Pair(x.0.sqrt(), 0.0);
    for _ in 0..2 {
        root = root.add(x.div(root)).scale(0.5);
    }
    root.round(digits)
}

fn exp_digits(ln: f64) -> i32 {
    16 - (ln * std::f64::consts::LOG10_E) as i32
}

pub fn exp(d: Decimal) -> Result<Decimal> {
    let x = Pair::from(d);
    if x.0 > 90.0 {
        return Err(DovetailError::sql("22003", "value overflows numeric format"));
    }
    x.exp().round(exp_digits(x.0).max(d.scale as i32))
}

pub fn ln(d: Decimal) -> Result<Decimal> {
    Pair::from(d).ln().round((16 - ln_weight(d)).max(d.scale as i32))
}

pub fn log(base: Decimal, d: Decimal) -> Result<Decimal> {
    let (x, y) = (Pair::from(d).ln(), Pair::from(base).ln());
    if y.0 == 0.0 {
        return Err(DovetailError::sql("22012", "division by zero"));
    }
    let digits = 16 - (ln_weight(d) - ln_weight(base));
    x.div(y).round(digits.max(d.scale as i32).max(base.scale as i32))
}

pub fn power(base: Decimal, exponent: Decimal) -> Result<Decimal> {
    let whole = exponent.normalize();
    let is_whole = whole.scale == 0;
    if base.mantissa == 0 {
        return match exponent.mantissa {
            n if n < 0 => Err(DovetailError::sql("2201F", "zero raised to a negative power is undefined")),
            0 => Decimal::from_i64(1).rescale(16),
            _ => Decimal::from_i64(0).rescale(16.max(base.scale)),
        };
    }
    if base.mantissa < 0 && !is_whole {
        let message = "a negative number raised to a non-integer power yields a complex result";
        return Err(DovetailError::sql("2201F", message));
    }
    let ln = Pair::from(base.abs()).ln().mul(Pair::from(exponent));
    let digits = exp_digits(ln.0).max(base.scale as i32).max(exponent.scale as i32).max(0);
    let negative = base.mantissa < 0 && whole.mantissa % 2 != 0;
    // Exact as long as the digits fit.
    if is_whole && (0..=128).contains(&whole.mantissa) {
        let (value, scale) = (base.normalize(), base.normalize().scale as u32 * whole.mantissa as u32);
        let product = (0..whole.mantissa).try_fold(1i128, |p, _| p.checked_mul(value.mantissa));
        if let Some(product) = product.filter(|p| p.unsigned_abs() < 1 << 118 && scale <= MAX_DECIMAL_SCALE as u32) {
            let exact = Decimal::new(product, scale as u8);
            let fitting = (0..=digits.min(MAX_DECIMAL_SCALE as i32) as u8).rev().find_map(|s| exact.rescale(s).ok());
            return Ok(fitting.unwrap_or(exact));
        }
    }
    if ln.0 > 90.0 {
        return Err(DovetailError::sql("22003", "value overflows numeric format"));
    }
    let result = ln.exp().round(digits)?;
    Ok(if negative { result.neg() } else { result })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answers are PostgreSQL's.
    #[test]
    fn digits_agree_with_postgresql() {
        let d = |s: &str| Decimal::parse_str(s).unwrap();
        for (result, expected) in [
            (sqrt(d("16")), "4.000000000000000"),
            (sqrt(d("2")), "1.414213562373095"),
            (sqrt(d("12345.678")), "111.1111065555555"),
            (sqrt(d("0.0004")), "0.02000000000000000"),
            (exp(d("1")), "2.7182818284590452"),
            (exp(d("10.5")), "36315.502674246638"),
            (ln(d("2")), "0.6931471805599453"),
            (ln(d("1.05")), "0.048790164169432003"),
            (ln(d("100000")), "11.512925464970228"),
            (log(d("2"), d("8")), "3.0000000000000000"),
            (log(d("10"), d("1000")), "3.0000000000000000"),
            (log(d("10"), d("2")), "0.3010299956639812"),
            (power(d("2"), d("3")), "8.0000000000000000"),
            (power(d("2"), d("0.5")), "1.4142135623730950"),
            (power(d("2"), d("-1")), "0.5000000000000000"),
            (power(d("-1.5"), d("3")), "-3.3750000000000000"),
            (power(d("1.1"), d("20")), "6.7274999493256001"),
        ] {
            assert_eq!(result.unwrap().to_string(), expected);
        }
        assert!(power(d("-2"), d("0.5")).is_err());
        assert!(exp(d("1000")).is_err());
    }
}
