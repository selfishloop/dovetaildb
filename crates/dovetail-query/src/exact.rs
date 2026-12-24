//! Roots, powers and logarithms of `numeric` to any number of digits. The number of digits after the
//! point is chosen like in PostgreSQL.

use std::f64::consts::LOG10_E;

use dovetail_common::bignum::{self as big, Digits};
use dovetail_common::decimal::MAX_RESULT_SCALE;
use dovetail_common::{Decimal, DovetailError, Result};

/// Digits that are computed but not shown.
const GUARD: usize = 20;

fn overflow() -> DovetailError {
    DovetailError::sql("22003", "value overflows numeric format")
}

fn not_a_power(message: &str) -> DovetailError {
    DovetailError::sql("2201F", message)
}

fn one() -> Decimal {
    Decimal::from_i64(1)
}

/// Numbers here are `n / 10^p`.
fn fixed_mul(a: &[u32], b: &[u32], p: usize) -> Digits {
    big::shift_down(&big::mul(a, b), p).0
}

fn fixed_div(a: &[u32], b: &[u32], p: usize) -> Digits {
    big::div(&big::shift_up(a, p), b).0
}

fn fixed_float(a: &[u32], p: usize) -> f64 {
    format!("{}e-{p}", big::to_text(a)).parse().unwrap_or(0.0)
}

fn fixed_exp(x: &[u32], p: usize) -> Digits {
    // e^x = (e^(x / 2^k))^(2^k), and the series is short for small numbers.
    let k = (fixed_float(x, p) * 128.0).log2().ceil().max(0.0) as u32;
    let r = big::div_small(x, 1 << k).0;
    let mut term = big::shift_up(&[1], p);
    let mut sum = term.clone();
    for i in 1.. {
        term = big::div_small(&fixed_mul(&term, &r, p), i).0;
        if term.is_empty() {
            break;
        }
        sum = big::add(&sum, &term);
    }
    (0..k).fold(sum, |sum, _| fixed_mul(&sum, &sum, p))
}

/// The logarithm of a number from 1 to 10.
fn fixed_ln(x: &[u32], p: usize) -> Digits {
    let guess = big::from_u128((fixed_float(x, p).ln().max(0.0) * 1e17) as u128);
    let mut y = big::shift_up(&guess, p - 17);
    let mut digits = 15;
    while digits < p {
        // Each step gives three times as many digits.
        let e = fixed_exp(&y, p);
        let sum = big::add(x, &e);
        let change = |distance: Digits| fixed_div(&big::mul_small(&distance, 2), &sum, p);
        y = if big::cmp(x, &e).is_ge() {
            big::add(&y, &change(big::sub(x, &e)))
        } else {
            let change = change(big::sub(&e, x));
            if big::cmp(&change, &y).is_ge() { vec![] } else { big::sub(&y, &change) }
        };
        digits *= 3;
    }
    y
}

/// `ln(d)` for a positive number with at least `scale` right digits after the point.
fn ln_to(d: &Decimal, scale: i32) -> Result<Decimal> {
    let p = scale.max(0) as usize + GUARD;
    let (_, digits, d_scale) = d.parts();
    let len = big::len(&digits);
    // d = x * 10^exponent, where x is from 1 to 10
    let exponent = len as i32 - 1 - d_scale;
    let x = if p >= len - 1 { big::shift_up(&digits, p + 1 - len) } else { big::shift_down(&digits, len - 1 - p).0 };
    let ln = fixed_ln(&x, p);
    if exponent == 0 {
        return Decimal::from_digits(false, ln, p as i32);
    }
    let tens = big::mul_small(&fixed_ln(&big::shift_up(&[1], p + 1), p), exponent.unsigned_abs());
    match exponent > 0 {
        true => Decimal::from_digits(false, big::add(&tens, &ln), p as i32),
        false => Decimal::from_digits(true, big::sub(&tens, &ln), p as i32),
    }
}

/// `e^d` with `scale` digits after the point. `d` is not above 6100.
fn exp_to(d: &Decimal, scale: i32) -> Result<Decimal> {
    let whole = (d.to_f64() * LOG10_E).max(0.0) as i32;
    let p = scale + whole + GUARD as i32;
    let mut result = fixed_exp(&d.rescale(p)?.parts().1, p as usize);
    if d.is_negative() {
        result = big::div(&big::shift_up(&[1], p as usize * 2), &result).0;
    }
    Decimal::from_digits(false, result, p)?.rescale(scale)
}

/// The power of ten of the first digit of `ln(d)`.
fn ln_weight(d: &Decimal) -> Result<i32> {
    let near_one = |low: Decimal, high: Decimal| *d >= low && *d <= high;
    if near_one(Decimal::new(9, 1), Decimal::new(11, 1)) {
        let rest = d.checked_sub(&one())?;
        let (weight, group) = rest.first_group();
        return Ok(if group == 0 { 0 } else { weight * 4 + (group as f64).log10() as i32 });
    }
    let (_, digits, scale) = d.parts();
    let len = big::len(&digits);
    let first = big::shift_down(&digits, len.saturating_sub(16)).0;
    let ln = fixed_float(&first, 0).ln() + (len.saturating_sub(16) as i32 - scale) as f64 * std::f64::consts::LN_10;
    Ok(ln.abs().log10() as i32)
}

pub fn sqrt(d: &Decimal) -> Result<Decimal> {
    if d.is_negative() {
        return Err(not_a_power("cannot take square root of a negative number"));
    }
    if !d.is_finite() {
        return Ok(d.clone());
    }
    sqrt_to(d, (15 - d.first_group().0 * 2).max(d.scale()).clamp(0, MAX_RESULT_SCALE))
}

/// The square root of a number that is not negative with this many digits after the point.
pub fn sqrt_to(d: &Decimal, scale: i32) -> Result<Decimal> {
    // One digit more to round it.
    let (_, digits, _) = d.trunc(scale * 2 + 2)?.parts();
    Decimal::from_digits(false, big::round_down(&big::sqrt(&digits), 1), scale)
}

/// `ln` is the logarithm of a result.
fn result_scale(ln: f64, least: i32) -> i32 {
    (16 - (ln * LOG10_E) as i32).max(least).clamp(0, MAX_RESULT_SCALE)
}

pub fn exp(d: &Decimal) -> Result<Decimal> {
    if !d.is_finite() {
        return Ok(if d.is_negative() { Decimal::from_i64(0) } else { d.clone() });
    }
    let x = d.to_f64();
    let scale = result_scale(x.clamp(-4605.0, 4605.0), d.scale());
    match x {
        6000.0.. => Err(overflow()),
        ..=-6000.0 => Decimal::from_i64(0).rescale(scale),
        _ => exp_to(d, scale),
    }
}

fn check_positive(d: &Decimal) -> Result<()> {
    match d.signum() {
        _ if d.is_nan() => Ok(()),
        0 => Err(DovetailError::sql("2201E", "cannot take logarithm of zero")),
        -1 => Err(DovetailError::sql("2201E", "cannot take logarithm of a negative number")),
        _ => Ok(()),
    }
}

pub fn ln(d: &Decimal) -> Result<Decimal> {
    check_positive(d)?;
    if !d.is_finite() {
        return Ok(d.clone());
    }
    let scale = (16 - ln_weight(d)?).max(d.scale()).clamp(0, MAX_RESULT_SCALE);
    ln_to(d, scale)?.rescale(scale)
}

pub fn log(base: &Decimal, d: &Decimal) -> Result<Decimal> {
    if base.is_nan() || d.is_nan() {
        return Ok(Decimal::NAN);
    }
    check_positive(base)?;
    check_positive(d)?;
    match (base.is_infinite(), d.is_infinite()) {
        (true, true) => return Ok(Decimal::NAN),
        (true, false) => return Ok(Decimal::from_i64(0)),
        (false, true) => return Ok(d.clone()),
        _ => {}
    }
    let (base_weight, weight) = (ln_weight(base)?, ln_weight(d)?);
    let scale = (16 - (weight - base_weight)).max(d.scale()).max(base.scale()).clamp(0, MAX_RESULT_SCALE);
    let digits = scale + weight.abs() + base_weight.abs() * 2 + 8;
    ln_to(d, digits)?.div_to(&ln_to(base, digits)?, scale)
}

pub fn power(base: &Decimal, exponent: &Decimal) -> Result<Decimal> {
    if base.is_zero() && exponent.is_negative() {
        return Err(not_a_power("zero raised to a negative power is undefined"));
    }
    let is_whole = exponent.trunc(0)? == *exponent;
    let complex = || not_a_power("a negative number raised to a non-integer power yields a complex result");
    let is_odd = || Ok::<_, DovetailError>(is_whole && !exponent.checked_rem(&Decimal::from_i64(2))?.is_zero());
    if !base.is_finite() || !exponent.is_finite() {
        return special_power(base, exponent, is_whole, is_odd()?);
    }
    let least = base.scale().max(exponent.scale());
    if let Some(n) = exponent.to_i64().filter(|n| is_whole && i32::try_from(*n).is_ok()) {
        return whole_power(base, n, least);
    }
    if base.is_zero() {
        return Decimal::from_i64(0).rescale(16);
    }
    if base.is_negative() && !is_whole {
        return Err(complex());
    }
    let negative = base.is_negative() && is_odd()?;
    let base = base.abs();
    let rough = ln_to(&base, 16)?.checked_mul(exponent)?.to_f64();
    if rough.abs() > 2000.0 * 3.01 {
        return if rough > 0.0 { Err(overflow()) } else { Decimal::from_i64(0).rescale(MAX_RESULT_SCALE) };
    }
    let scale = result_scale(rough, least);
    // An error in the logarithm grows with the exponent and with the result.
    let exponent_digits = exponent.trunc(0)?.digits().len() as i32;
    let digits = scale + (rough * LOG10_E).max(0.0) as i32 + exponent_digits + 8;
    let result = exp_to(&ln_to(&base, digits)?.checked_mul(exponent)?, scale)?;
    Ok(if negative { result.neg() } else { result })
}

/// Where the base or the exponent is NaN or infinite.
fn special_power(base: &Decimal, exponent: &Decimal, is_whole: bool, is_odd: bool) -> Result<Decimal> {
    if *base == one() || exponent.is_zero() {
        return Ok(one());
    }
    if base.is_nan() || exponent.is_nan() {
        return Ok(Decimal::NAN);
    }
    let zero = Decimal::from_i64(0);
    if exponent.is_infinite() {
        let size = base.abs().cmp(&one());
        return Ok(match (size.is_eq(), size.is_gt() != exponent.is_negative()) {
            (true, _) => one(),
            (_, true) => Decimal::INFINITY,
            _ => zero,
        });
    }
    if base.is_negative() && !is_whole {
        return Err(not_a_power("a negative number raised to a non-integer power yields a complex result"));
    }
    Ok(match (exponent.is_negative(), base.is_negative() && is_odd) {
        (true, _) => zero,
        (_, true) => Decimal::NEG_INFINITY,
        _ => Decimal::INFINITY,
    })
}

fn whole_power(base: &Decimal, n: i64, least: i32) -> Result<Decimal> {
    let (negative, digits, scale) = base.parts();
    let len = big::len(&digits);
    // The power of ten of the result.
    let mut weight = 0.0;
    if len > 0 {
        let skip = len.saturating_sub(16);
        let first = fixed_float(&big::shift_down(&digits, skip).0, 0);
        weight = n as f64 * (first.log10() + (skip as i32 - scale) as f64);
    }
    if weight > 131072.0 {
        return Err(overflow());
    }
    if weight + 1.0 < -MAX_RESULT_SCALE as f64 {
        return Decimal::from_i64(0).rescale(MAX_RESULT_SCALE);
    }
    let scale_out = (16 - weight as i32).max(least).clamp(0, MAX_RESULT_SCALE);
    if n == 0 {
        return one().rescale(scale_out);
    }
    if len == 0 {
        return Decimal::from_i64(0).rescale(scale_out);
    }
    // More digits than this do not change the result.
    let most = (scale_out + weight as i32).max(0) as usize + GUARD + 5;
    let cut = |(digits, exponent): (Digits, i64)| {
        let drop = big::len(&digits).saturating_sub(most);
        (big::shift_down(&digits, drop).0, exponent + drop as i64)
    };
    let mul = |a: &(Digits, i64), b: &(Digits, i64)| cut((big::mul(&a.0, &b.0), a.1 + b.1));
    let mut square = cut((digits, -scale as i64));
    let mut result = (vec![1], 0);
    let mut rest = n.unsigned_abs();
    loop {
        if rest & 1 == 1 {
            result = mul(&result, &square);
        }
        rest >>= 1;
        if rest == 0 {
            break;
        }
        square = mul(&square, &square);
    }
    if n < 0 {
        let up = most + big::len(&result.0);
        result = (big::div(&big::shift_up(&[1], up), &result.0).0, -(up as i64) - result.1);
    }
    // Digits far behind the point are cut off first, because a number cannot hold them.
    let drop = (-result.1 - scale_out as i64 - GUARD as i64).max(0);
    let digits = big::shift_down(&result.0, drop as usize).0;
    Decimal::from_digits(negative && n % 2 != 0, digits, -(result.1 + drop) as i32)?.rescale(scale_out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answers are PostgreSQL's.
    #[test]
    fn digits_agree_with_postgresql() {
        let d = |s: &str| Decimal::parse_str(s).unwrap();
        for (result, expected) in [
            (sqrt(&d("16")), "4.000000000000000"),
            (sqrt(&d("2")), "1.414213562373095"),
            (sqrt(&d("12345.678")), "111.1111065555555"),
            (sqrt(&d("0.0004")), "0.02000000000000000"),
            (exp(&d("1")), "2.7182818284590452"),
            (exp(&d("10.5")), "36315.502674246638"),
            (ln(&d("2")), "0.6931471805599453"),
            (ln(&d("1.05")), "0.048790164169432003"),
            (ln(&d("100000")), "11.512925464970228"),
            (log(&d("2"), &d("8")), "3.0000000000000000"),
            (log(&d("10"), &d("1000")), "3.0000000000000000"),
            (log(&d("10"), &d("2")), "0.3010299956639812"),
            (power(&d("2"), &d("3")), "8.0000000000000000"),
            (power(&d("2"), &d("0.5")), "1.4142135623730950"),
            (power(&d("2"), &d("-1")), "0.5000000000000000"),
            (power(&d("-1.5"), &d("3")), "-3.3750000000000000"),
            (power(&d("1.1"), &d("20")), "6.7274999493256001"),
        ] {
            assert_eq!(result.unwrap().to_string(), expected);
        }
        assert!(power(&d("-2"), &d("0.5")).is_err());
        assert!(exp(&d("6001")).is_err());
    }
}
