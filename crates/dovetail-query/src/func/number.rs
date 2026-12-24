use dovetail_common::{bignum, Decimal, DovetailError, Result, SqlType, Value};

use super::{Args, Def, SetDef};
use crate::cast::{check_float, check_int};
use crate::exact;
use crate::value::compare;

/// Functions of the C library that Rust does not have, or computes in another way than PostgreSQL.
mod c {
    use std::ffi::c_double;
    extern "C" {
        pub fn erf(x: c_double) -> c_double;
        pub fn erfc(x: c_double) -> c_double;
        pub fn tgamma(x: c_double) -> c_double;
        pub fn lgamma(x: c_double) -> c_double;
        pub fn asinh(x: c_double) -> c_double;
        pub fn acosh(x: c_double) -> c_double;
        pub fn atanh(x: c_double) -> c_double;
    }
}

/// PostgreSQL's constant, with which `degrees` and `radians` round in the same way.
const RADIANS_PER_DEGREE: f64 = 0.0174532925199432957692;

fn float(n: f64) -> Result<Value> {
    Ok(Value::Float64(n))
}

fn decimal(d: Decimal) -> Result<Value> {
    Ok(Value::Decimal(d))
}

pub fn division_by_zero() -> DovetailError {
    DovetailError::sql("22012", "division by zero")
}

fn overflow() -> DovetailError {
    DovetailError::sql("22003", "value out of range: overflow")
}

fn int_op(a: &Args, op: fn(i128, i128) -> i128) -> Result<Value> {
    check_int(op(a.int(0)? as i128, a.int(1)? as i128), a.ret)
}

fn divide(a: &Args) -> Result<Value> {
    if a.int(1)? == 0 {
        return Err(division_by_zero());
    }
    // A division of 128 bits is slow. Only `MIN / -1` needs them, which is out of range.
    match a.int(0)?.checked_div(a.int(1)?) {
        Some(result) => check_int(result as i128, a.ret),
        None => check_int(i128::MAX, a.ret),
    }
}

fn remainder(a: &Args) -> Result<Value> {
    if a.int(1)? == 0 {
        return Err(division_by_zero());
    }
    check_int(a.int(0)?.wrapping_rem(a.int(1)?) as i128, a.ret)
}

fn float_op(a: &Args, op: fn(f64, f64) -> f64) -> Result<Value> {
    let (x, y) = (a.float(0)?, a.float(1)?);
    let result = op(x, y);
    if *a.ret == SqlType::Float4 {
        // Exact in `f64` for two `f32`, then rounded once.
        return check_float(result, a.ret);
    }
    if result.is_infinite() && x.is_finite() && y.is_finite() {
        return Err(overflow());
    }
    Ok(Value::Float64(result))
}

fn float_divide(a: &Args) -> Result<Value> {
    if a.float(1)? == 0.0 && !a.float(0)?.is_nan() {
        return Err(division_by_zero());
    }
    float_op(a, |x, y| x / y)
}

/// A function of floats whose result must be finite if the argument is.
fn math(a: &Args, f: fn(f64) -> f64) -> Result<Value> {
    let x = a.float(0)?;
    let y = f(x);
    if y.is_infinite() && x.is_finite() {
        return Err(overflow());
    }
    if y.is_nan() && !x.is_nan() {
        return Err(out_of_range());
    }
    float(y)
}

fn out_of_range() -> DovetailError {
    DovetailError::sql("22003", "input is out of range")
}

fn underflow() -> DovetailError {
    DovetailError::sql("22003", "value out of range: underflow")
}

fn exp(x: f64) -> Result<Value> {
    let y = x.exp();
    match y {
        _ if !x.is_finite() => float(y),
        _ if y.is_infinite() => Err(overflow()),
        0.0 => Err(underflow()),
        _ => float(y),
    }
}

fn gamma(x: f64) -> Result<Value> {
    // SAFETY: A function of a number that touches no memory.
    let y = unsafe { c::tgamma(x) };
    match y {
        _ if x.is_nan() || x == f64::INFINITY => float(x),
        _ if !y.is_finite() => Err(overflow()),
        0.0 => Err(underflow()),
        _ => float(y),
    }
}

fn lgamma(x: f64) -> Result<Value> {
    // SAFETY: Besides the result it only sets the C library's `signgam`, which nobody here reads.
    let y = unsafe { c::lgamma(x) };
    if y.is_infinite() && x.is_finite() { Err(overflow()) } else { float(y) }
}

fn log_argument(x: f64) -> Result<()> {
    match x {
        0.0 => Err(DovetailError::sql("2201E", "cannot take logarithm of zero")),
        x if x < 0.0 => Err(DovetailError::sql("2201E", "cannot take logarithm of a negative number")),
        _ => Ok(()),
    }
}

fn sqrt(x: f64) -> Result<Value> {
    if x < 0.0 {
        return Err(DovetailError::sql("2201F", "cannot take square root of a negative number"));
    }
    float(x.sqrt())
}

fn power(x: f64, y: f64) -> Result<Value> {
    if x == 0.0 && y < 0.0 {
        return Err(DovetailError::sql("2201F", "zero raised to a negative power is undefined"));
    }
    if x < 0.0 && x.is_finite() && y.is_finite() && y.fract() != 0.0 {
        let message = "a negative number raised to a non-integer power yields a complex result";
        return Err(DovetailError::sql("2201F", message));
    }
    let result = x.powf(y);
    if x.is_finite() && y.is_finite() {
        if result.is_infinite() {
            return Err(overflow());
        }
        if result == 0.0 && x != 0.0 {
            return Err(underflow());
        }
    }
    float(result)
}

/// Functions of degrees, which are exact where the result is. The calculations are PostgreSQL's, so that
/// all digits are the same.
mod degrees {
    use std::hint::black_box;

    use super::RADIANS_PER_DEGREE;

    fn sin_to_30(x: f64) -> f64 {
        let sin_30 = black_box(30.0 * RADIANS_PER_DEGREE).sin();
        ((x * RADIANS_PER_DEGREE).sin() / sin_30) / 2.0
    }

    fn cos_to_60(x: f64) -> f64 {
        let one_minus_cos_60 = 1.0 - black_box(60.0 * RADIANS_PER_DEGREE).cos();
        1.0 - ((1.0 - (x * RADIANS_PER_DEGREE).cos()) / one_minus_cos_60) / 2.0
    }

    /// From 0 to 90 degrees.
    fn sin_first(x: f64) -> f64 {
        if x <= 30.0 { sin_to_30(x) } else { cos_to_60(90.0 - x) }
    }

    fn cos_first(x: f64) -> f64 {
        if x <= 60.0 { cos_to_60(x) } else { sin_to_30(90.0 - x) }
    }

    /// The angle from 0 to 90 with the same values, and the signs of its sine and cosine.
    fn fold(x: f64) -> (f64, f64, f64) {
        let mut x = x % 360.0;
        let (mut sin, mut cos) = (1.0, 1.0);
        if x < 0.0 {
            (x, sin) = (-x, -sin);
        }
        if x > 180.0 {
            (x, sin) = (360.0 - x, -sin);
        }
        if x > 90.0 {
            (x, cos) = (180.0 - x, -cos);
        }
        (x, sin, cos)
    }

    pub fn sin(x: f64) -> f64 {
        let (x, sign, _) = fold(x);
        sign * sin_first(x)
    }

    pub fn cos(x: f64) -> f64 {
        let (x, _, sign) = fold(x);
        sign * cos_first(x)
    }

    pub fn tan(x: f64) -> f64 {
        let (x, sin, cos) = fold(x);
        let tan_45 = sin_first(45.0) / cos_first(45.0);
        // Never `-0`.
        sin * cos * ((sin_first(x) / cos_first(x)) / tan_45) + 0.0
    }

    pub fn cot(x: f64) -> f64 {
        let (x, sin, cos) = fold(x);
        let cot_45 = cos_first(45.0) / sin_first(45.0);
        sin * cos * ((cos_first(x) / sin_first(x)) / cot_45) + 0.0
    }

    fn asin_first(x: f64) -> f64 {
        if x <= 0.5 { (x.asin() / black_box(0.5f64).asin()) * 30.0 } else { 90.0 - (x.acos() / black_box(0.5f64).acos()) * 60.0 }
    }

    pub fn asin(x: f64) -> f64 {
        if x >= 0.0 { asin_first(x) } else { -asin_first(-x) }
    }

    pub fn acos(x: f64) -> f64 {
        if x < 0.0 {
            return 90.0 + asin_first(-x);
        }
        if x <= 0.5 { 90.0 - (x.asin() / black_box(0.5f64).asin()) * 30.0 } else { (x.acos() / black_box(0.5f64).acos()) * 60.0 }
    }

    pub fn atan(x: f64) -> f64 {
        (x.atan() / black_box(1.0f64).atan()) * 45.0
    }

    pub fn atan2(y: f64, x: f64) -> f64 {
        (y.atan2(x) / black_box(1.0f64).atan()) * 45.0
    }
}

/// A function of an angle, which cannot be infinite.
fn of_angle(a: &Args, f: fn(f64) -> f64) -> Result<Value> {
    let x = a.float(0)?;
    if x.is_infinite() { Err(out_of_range()) } else { float(f(x)) }
}

/// A function of a sine or cosine.
fn to_angle(a: &Args, f: fn(f64) -> f64) -> Result<Value> {
    let x = a.float(0)?;
    if x.abs() > 1.0 { Err(out_of_range()) } else { float(f(x)) }
}

fn gcd(a: i128, b: i128) -> i128 {
    if b == 0 { a.abs() } else { gcd(b, a % b) }
}

fn lcm(a: i128, b: i128) -> i128 {
    if a == 0 || b == 0 { 0 } else { (a / gcd(a, b) * b).abs() }
}

/// The greatest common divisor of numbers with digits after the point: `gcd(7.5, 12.345)` is `0.015`.
fn decimal_gcd(x: &Decimal, y: &Decimal) -> Result<Decimal> {
    if !x.is_finite() || !y.is_finite() {
        return Ok(Decimal::NAN);
    }
    let (mut a, mut b) = (x.abs(), y.abs());
    while !b.is_zero() {
        let rest = a.checked_rem(&b)?;
        (a, b) = (b, rest);
        dovetail_common::check_query_canceled()?;
    }
    a.rescale(x.scale().max(y.scale()))
}

fn decimal_lcm(x: &Decimal, y: &Decimal) -> Result<Decimal> {
    if !x.is_finite() || !y.is_finite() {
        return Ok(Decimal::NAN);
    }
    let scale = x.scale().max(y.scale());
    if x.is_zero() || y.is_zero() {
        return Decimal::from_i64(0).rescale(scale);
    }
    x.div_whole(&decimal_gcd(x, y)?)?.checked_mul(y)?.abs().rescale(scale)
}

fn digits_argument(a: &Args) -> Result<i64> {
    if a.len() > 1 { a.int(1) } else { Ok(0) }
}

/// Rounds to digits after the point, or before it if `digits` is negative.
fn round(a: &Args, how: fn(&Decimal, i32) -> Result<Decimal>) -> Result<Value> {
    decimal(how(a.decimal(0)?, digits_argument(a)?.clamp(-200_000, 200_000) as i32)?)
}

/// NaN and infinities have no digits after the point.
fn scale_of(d: &Decimal) -> Value {
    if d.is_finite() { Value::Int64(d.scale() as i64) } else { Value::Null }
}

fn bucket_error(message: &str) -> DovetailError {
    DovetailError::sql("2201G", message)
}

/// The number of buckets, and the bucket of `x` if it is outside of all.
fn outside<T: PartialOrd>(a: &Args, x: &T, low: &T, high: &T, count: i64) -> Result<Option<Value>> {
    let up = low < high;
    let bucket = if if up { x < low } else { x > low } {
        0
    } else if if up { x >= high } else { x <= high } {
        count + 1
    } else {
        return Ok(None);
    };
    check_int(bucket as i128, a.ret).map(Some)
}

fn bucket_count(a: &Args) -> Result<i64> {
    match a.int(3)? {
        count if count <= 0 => Err(bucket_error("count must be greater than zero")),
        count => Ok(count),
    }
}

fn width_bucket(a: &Args) -> Result<Value> {
    let count = bucket_count(a)?;
    let (x, low, high) = (a.float(0)?, a.float(1)?, a.float(2)?);
    if x.is_nan() || low.is_nan() || high.is_nan() {
        return Err(bucket_error("operand, lower bound, and upper bound cannot be NaN"));
    }
    if low.is_infinite() || high.is_infinite() {
        return Err(bucket_error("lower and upper bounds must be finite"));
    }
    if low == high {
        return Err(bucket_error("lower bound cannot equal upper bound"));
    }
    if let Some(found) = outside(a, &x, &low, &high, count)? {
        return Ok(found);
    }
    let width = high - low;
    // Halves if the difference is too large for a float.
    let part = if width.is_finite() { (x - low) / width } else { (x / 2.0 - low / 2.0) / (high / 2.0 - low / 2.0) };
    // Rounding must not lead into the bucket behind the last one.
    Ok(Value::Int64(((part * count as f64) as i64).min(count - 1) + 1))
}

fn exact_width_bucket(a: &Args) -> Result<Value> {
    let count = bucket_count(a)?;
    let (x, low, high) = (a.decimal(0)?, a.decimal(1)?, a.decimal(2)?);
    if x.is_nan() || low.is_nan() || high.is_nan() {
        return Err(bucket_error("operand, lower bound, and upper bound cannot be NaN"));
    }
    if !low.is_finite() || !high.is_finite() {
        return Err(bucket_error("lower and upper bounds must be finite"));
    }
    if low == high {
        return Err(bucket_error("lower bound cannot equal upper bound"));
    }
    if let Some(found) = outside(a, x, low, high, count)? {
        return Ok(found);
    }
    let before = x.checked_sub(low)?.checked_mul(&Decimal::from_i64(count))?.div_whole(&high.checked_sub(low)?)?;
    Ok(Value::Int64(before.to_i64().unwrap_or(count).min(count - 1) + 1))
}

/// How many of the sorted items are not greater than the value.
fn bucket_of(a: &Args) -> Result<Value> {
    let array = a.array(1)?;
    if array.dims.len() > 1 {
        return Err(DovetailError::sql("2202E", "thresholds must be one-dimensional array"));
    }
    if array.items.contains(&Value::Null) {
        return Err(DovetailError::sql("22004", "thresholds array must not contain NULLs"));
    }
    let (mut low, mut high) = (0, array.items.len());
    while low < high {
        let middle = (low + high) / 2;
        if compare(a.value(0), &array.items[middle]).is_lt() { high = middle } else { low = middle + 1 }
    }
    Ok(Value::Int64(low as i64))
}

/// A number between two others, with as many digits after the point as they have.
fn random_decimal(a: &Args) -> Result<Value> {
    let (low, high) = (a.decimal(0)?, a.decimal(1)?);
    for (d, what) in [(low, "lower"), (high, "upper")] {
        if !d.is_finite() {
            let kind = if d.is_nan() { "NaN" } else { "infinity" };
            return Err(DovetailError::sql("22023", format!("{what} bound cannot be {kind}")));
        }
    }
    if low > high {
        return Err(DovetailError::sql("22023", "lower bound must be less than or equal to upper bound"));
    }
    let scale = low.scale().max(high.scale());
    let step = Decimal::from_digits(false, vec![1], scale)?;
    let range = high.checked_sub(low)?.checked_add(&step)?;
    // 18 more digits than the range has, so that no number is noticeably more likely.
    let mut digits = String::from("0.");
    while digits.len() < range.digits().len() + 20 {
        digits.push_str(&format!("{:018}", a.env.random_bits() % 1_000_000_000_000_000_000));
    }
    let product = range.checked_mul(&Decimal::parse_str(&digits)?)?.trunc(scale)?;
    decimal(low.checked_add(&product)?.rescale(scale)?)
}

/// A number of the normal distribution (Box and Muller).
fn random_normal(a: &Args) -> Result<Value> {
    let (mean, deviation) = (if a.len() > 0 { a.float(0)? } else { 0.0 }, if a.len() > 1 { a.float(1)? } else { 1.0 });
    let uniform = || ((a.env.random_bits() >> 11) + 1) as f64 / (1u64 << 53) as f64;
    let (x, y) = (uniform(), uniform());
    float(mean + deviation * (-2.0 * x.ln()).sqrt() * (2.0 * std::f64::consts::PI * y).cos())
}

fn random_between(a: &Args) -> Result<Value> {
    let (low, high) = (a.int(0)?, a.int(1)?);
    if low > high {
        return Err(DovetailError::sql("22023", "lower bound must be less than or equal to upper bound"));
    }
    let range = (high as i128 - low as i128 + 1) as u128;
    Ok(Value::Int64((low as i128 + (a.env.random_bits() as u128 % range) as i128) as i64))
}

fn shift(a: &Args, left: bool) -> Result<Value> {
    // The processor uses only the lowest bits of the distance.
    let (n, by) = (a.int(0)?, a.int(1)?);
    Ok(Value::Int64(match (a.ret, left) {
        (SqlType::Int8, true) => n.wrapping_shl(by as u32),
        (SqlType::Int8, false) => n.wrapping_shr(by as u32),
        (SqlType::Int4, true) => (n as i32).wrapping_shl(by as u32) as i64,
        (SqlType::Int4, false) => (n as i32).wrapping_shr(by as u32) as i64,
        (_, true) => (n as i32).wrapping_shl(by as u32) as i16 as i64,
        (_, false) => (n as i32).wrapping_shr(by as u32) as i16 as i64,
    }))
}

const INTS: &str = "int2,int2;int4,int4;int8,int8";
const INT: &str = "int2;int4;int8";
const FLOATS: &str = "float4,float4;float8,float8;float4,float8;float8,float4";
const FLOAT: &str = "float4;float8;float8;float8";

pub const FUNCTIONS: &[Def] = &[
    ("+", INTS, INT, |a| int_op(a, |x, y| x + y)),
    ("-", INTS, INT, |a| int_op(a, |x, y| x - y)),
    ("*", INTS, INT, |a| int_op(a, |x, y| x * y)),
    ("/", INTS, INT, divide),
    ("%", INTS, INT, remainder),
    ("mod", INTS, INT, remainder),
    ("+", FLOATS, FLOAT, |a| float_op(a, |x, y| x + y)),
    ("-", FLOATS, FLOAT, |a| float_op(a, |x, y| x - y)),
    ("*", FLOATS, FLOAT, |a| float_op(a, |x, y| x * y)),
    ("/", FLOATS, FLOAT, float_divide),
    ("+", "numeric,numeric", "numeric", |a| decimal(a.decimal(0)?.checked_add(a.decimal(1)?)?)),
    ("-", "numeric,numeric", "numeric", |a| decimal(a.decimal(0)?.checked_sub(a.decimal(1)?)?)),
    ("*", "numeric,numeric", "numeric", |a| decimal(a.decimal(0)?.checked_mul(a.decimal(1)?)?)),
    ("/", "numeric,numeric", "numeric", |a| decimal(a.decimal(0)?.checked_div(a.decimal(1)?)?)),
    ("%", "numeric,numeric", "numeric", |a| decimal(a.decimal(0)?.checked_rem(a.decimal(1)?)?)),
    ("mod", "numeric,numeric", "numeric", |a| decimal(a.decimal(0)?.checked_rem(a.decimal(1)?)?)),
    ("div", "numeric,numeric", "numeric", |a| decimal(a.decimal(0)?.div_whole(a.decimal(1)?)?)),
    ("+", "int2;int4;int8;float4;float8;numeric", "int2;int4;int8;float4;float8;numeric", |a| Ok(a.value(0).clone())),
    ("-", "int2;int4;int8", "int2;int4;int8", |a| check_int(-(a.int(0)? as i128), a.ret)),
    ("-", "float4;float8", "float4;float8", |a| float(-a.float(0)?)),
    ("-", "numeric", "numeric", |a| decimal(a.decimal(0)?.neg())),
    ("abs", "int2;int4;int8", "int2;int4;int8", |a| check_int((a.int(0)? as i128).abs(), a.ret)),
    ("abs", "float4;float8", "float4;float8", |a| float(a.float(0)?.abs())),
    ("abs", "numeric", "numeric", |a| decimal(a.decimal(0)?.abs())),
    ("&", INTS, INT, |a| Ok(Value::Int64(a.int(0)? & a.int(1)?))),
    ("|", INTS, INT, |a| Ok(Value::Int64(a.int(0)? | a.int(1)?))),
    ("#", INTS, INT, |a| Ok(Value::Int64(a.int(0)? ^ a.int(1)?))),
    ("~", "int2;int4;int8", "int2;int4;int8", |a| Ok(Value::Int64(!a.int(0)?))),
    ("<<", "int2,int4;int4,int4;int8,int4", INT, |a| shift(a, true)),
    (">>", "int2,int4;int4,int4;int8,int4", INT, |a| shift(a, false)),
    ("^", "float8,float8", "float8", |a| power(a.float(0)?, a.float(1)?)),
    ("^", "numeric,numeric", "numeric", |a| decimal(exact::power(a.decimal(0)?, a.decimal(1)?)?)),
    ("power", "float8,float8", "float8", |a| power(a.float(0)?, a.float(1)?)),
    ("power", "numeric,numeric", "numeric", |a| decimal(exact::power(a.decimal(0)?, a.decimal(1)?)?)),
    ("pow", "float8,float8", "float8", |a| power(a.float(0)?, a.float(1)?)),
    ("pow", "numeric,numeric", "numeric", |a| decimal(exact::power(a.decimal(0)?, a.decimal(1)?)?)),
    ("sqrt", "float8", "float8", |a| sqrt(a.float(0)?)),
    ("|/", "float8", "float8", |a| sqrt(a.float(0)?)),
    ("||/", "float8", "float8", |a| math(a, f64::cbrt)),
    ("sqrt", "numeric", "numeric", |a| decimal(exact::sqrt(a.decimal(0)?)?)),
    ("@", "int2;int4;int8", "int2;int4;int8", |a| check_int((a.int(0)? as i128).abs(), a.ret)),
    ("@", "float4;float8", "float4;float8", |a| float(a.float(0)?.abs())),
    ("@", "numeric", "numeric", |a| decimal(a.decimal(0)?.abs())),
    // The last digit depends on the C library; PostgreSQL uses the same function.
    ("cbrt", "float8", "float8", |a| math(a, f64::cbrt)),
    ("exp", "float8", "float8", |a| exp(a.float(0)?)),
    ("exp", "numeric", "numeric", |a| decimal(exact::exp(a.decimal(0)?)?)),
    ("ln", "float8", "float8", |a| {
        log_argument(a.float(0)?)?;
        math(a, f64::ln)
    }),
    ("ln", "numeric", "numeric", |a| {
        decimal(exact::ln(a.decimal(0)?)?)
    }),
    ("log", "float8", "float8", |a| {
        log_argument(a.float(0)?)?;
        math(a, f64::log10)
    }),
    ("log10", "float8", "float8", |a| {
        log_argument(a.float(0)?)?;
        math(a, f64::log10)
    }),
    ("log", "numeric", "numeric", |a| {
        decimal(exact::log(&Decimal::from_i64(10), a.decimal(0)?)?)
    }),
    ("log10", "numeric", "numeric", |a| {
        decimal(exact::log(&Decimal::from_i64(10), a.decimal(0)?)?)
    }),
    ("log", "numeric,numeric", "numeric", |a| {
        decimal(exact::log(a.decimal(0)?, a.decimal(1)?)?)
    }),
    ("round", "float8", "float8", |a| float(a.float(0)?.round_ties_even())),
    ("round", "numeric;numeric,int4", "numeric", |a| round(a, Decimal::rescale)),
    ("trunc", "float8", "float8", |a| float(a.float(0)?.trunc())),
    ("trunc", "numeric;numeric,int4", "numeric", |a| round(a, Decimal::trunc)),
    ("floor", "float8", "float8", |a| float(a.float(0)?.floor())),
    ("floor", "numeric", "numeric", |a| decimal(a.decimal(0)?.to_integer(false)?)),
    ("ceil", "float8", "float8", |a| float(a.float(0)?.ceil())),
    ("ceil", "numeric", "numeric", |a| decimal(a.decimal(0)?.to_integer(true)?)),
    ("ceiling", "float8", "float8", |a| float(a.float(0)?.ceil())),
    ("ceiling", "numeric", "numeric", |a| decimal(a.decimal(0)?.to_integer(true)?)),
    ("sign", "float8", "float8", |a| {
        let x = a.float(0)?;
        float(if x > 0.0 { 1.0 } else if x < 0.0 { -1.0 } else { 0.0 })
    }),
    ("sign", "numeric", "numeric", |a| {
        let d = a.decimal(0)?;
        decimal(if d.is_nan() { d.clone() } else { Decimal::from_i64(d.signum() as i64) })
    }),
    ("scale", "numeric", "int4", |a| Ok(scale_of(a.decimal(0)?))),
    ("min_scale", "numeric", "int4", |a| Ok(scale_of(&a.decimal(0)?.normalize()))),
    ("trim_scale", "numeric", "numeric", |a| decimal(a.decimal(0)?.normalize())),
    ("gcd", "int4,int4;int8,int8", "int4;int8", |a| int_op(a, gcd)),
    ("lcm", "int4,int4;int8,int8", "int4;int8", |a| int_op(a, lcm)),
    ("gcd", "numeric,numeric", "numeric", |a| decimal(decimal_gcd(a.decimal(0)?, a.decimal(1)?)?)),
    ("lcm", "numeric,numeric", "numeric", |a| decimal(decimal_lcm(a.decimal(0)?, a.decimal(1)?)?)),
    ("factorial", "int8", "numeric", |a| {
        let n = a.int(0)?;
        if n < 0 {
            return Err(DovetailError::sql("22003", "factorial of a negative number is undefined"));
        }
        if n > 32177 {
            return Err(DovetailError::sql("22003", "value overflows numeric format"));
        }
        let product = (2..=n as u32).fold(vec![1], |product, i| bignum::mul_small(&product, i));
        decimal(Decimal::from_digits(false, product, 0)?)
    }),
    ("width_bucket", "float8,float8,float8,int4", "int4", width_bucket),
    ("width_bucket", "numeric,numeric,numeric,int4", "int4", exact_width_bucket),
    ("width_bucket", "anyelement,anyarray", "int4", bucket_of),
    ("pi", "", "float8", |_| float(std::f64::consts::PI)),
    ("degrees", "float8", "float8", |a| math(a, |x| x / RADIANS_PER_DEGREE)),
    ("radians", "float8", "float8", |a| math(a, |x| x * RADIANS_PER_DEGREE)),
    ("sin", "float8", "float8", |a| math(a, f64::sin)),
    ("cos", "float8", "float8", |a| math(a, f64::cos)),
    ("tan", "float8", "float8", |a| math(a, f64::tan)),
    ("cot", "float8", "float8", |a| of_angle(a, |x| 1.0 / x.tan())),
    ("asin", "float8", "float8", |a| math(a, f64::asin)),
    ("acos", "float8", "float8", |a| math(a, f64::acos)),
    ("atan", "float8", "float8", |a| math(a, f64::atan)),
    ("atan2", "float8,float8", "float8", |a| float(a.float(0)?.atan2(a.float(1)?))),
    ("sinh", "float8", "float8", |a| float(a.float(0)?.sinh())),
    ("cosh", "float8", "float8", |a| float(a.float(0)?.cosh())),
    ("tanh", "float8", "float8", |a| float(a.float(0)?.tanh())),
    ("asinh", "float8", "float8", |a| float(unsafe { c::asinh(a.float(0)?) })),
    ("acosh", "float8", "float8", |a| math(a, |x| unsafe { c::acosh(x) })),
    ("atanh", "float8", "float8", |a| to_angle(a, |x| unsafe { c::atanh(x) })),
    ("sind", "float8", "float8", |a| of_angle(a, degrees::sin)),
    ("cosd", "float8", "float8", |a| of_angle(a, degrees::cos)),
    ("tand", "float8", "float8", |a| of_angle(a, degrees::tan)),
    ("cotd", "float8", "float8", |a| of_angle(a, degrees::cot)),
    ("asind", "float8", "float8", |a| to_angle(a, degrees::asin)),
    ("acosd", "float8", "float8", |a| to_angle(a, degrees::acos)),
    ("atand", "float8", "float8", |a| float(degrees::atan(a.float(0)?))),
    ("atan2d", "float8,float8", "float8", |a| float(degrees::atan2(a.float(0)?, a.float(1)?))),
    // SAFETY of these: functions of numbers that touch no memory.
    ("erf", "float8", "float8", |a| a.float(0).and_then(|x| float(unsafe { c::erf(x) }))),
    ("erfc", "float8", "float8", |a| a.float(0).and_then(|x| float(unsafe { c::erfc(x) }))),
    ("gamma", "float8", "float8", |a| gamma(a.float(0)?)),
    ("lgamma", "float8", "float8", |a| lgamma(a.float(0)?)),
    ("!random_normal", ";float8;float8,float8", "float8", random_normal),
    ("!random", "numeric,numeric", "numeric", random_decimal),
    ("!random", "", "float8", |a| float((a.env.random_bits() >> 11) as f64 / (1u64 << 53) as f64)),
    ("!random", "int4,int4;int8,int8", "int4;int8", random_between),
    ("!setseed", "float8", "void", |a| {
        if !(-1.0..=1.0).contains(&a.float(0)?) {
            return Err(DovetailError::sql("22023", "setseed parameter is out of allowed range [-1,1]"));
        }
        a.env.set_seed(a.float(0)?.to_bits());
        Ok(Value::Text(String::new()))
    }),
    ("isnan", "float8", "bool", |a| Ok(Value::Bool(a.float(0)?.is_nan()))),
];

/// `generate_series` over any numbers that can be added and compared.
fn series<T: Clone>(
    (start, end, step): (T, T, T),
    is_zero: bool,
    past: impl Fn(&T, &T) -> bool,
    add: impl Fn(&T, &T) -> Option<T>,
    emit: &mut dyn FnMut(Vec<Value>) -> Result<bool>,
    value: impl Fn(T) -> Value,
) -> Result<()> {
    if is_zero {
        return Err(DovetailError::sql("22023", "step size cannot equal zero"));
    }
    let mut n = start;
    while !past(&n, &end) {
        if !emit(vec![value(n.clone())])? {
            break;
        }
        match add(&n, &step) {
            Some(next) => n = next,
            None => break,
        }
    }
    Ok(())
}

pub const SETS: &[SetDef] = &[
    ("generate_series", "int4,int4;int4,int4,int4", "generate_series int4", int_series),
    ("generate_series", "int8,int8;int8,int8,int8", "generate_series int8", int_series),
    ("generate_series", "numeric,numeric;numeric,numeric,numeric", "generate_series numeric", |a, emit| {
        let step = if a.len() > 2 { a.decimal(2)?.clone() } else { Decimal::from_i64(1) };
        for (d, what) in [(a.decimal(0)?, "start value"), (a.decimal(1)?, "stop value"), (&step, "step size")] {
            if !d.is_finite() {
                let kind = if d.is_nan() { "NaN" } else { "infinity" };
                return Err(DovetailError::sql("22023", format!("{what} cannot be {kind}")));
            }
        }
        let (down, zero) = (step.is_negative(), step.is_zero());
        let past = move |n: &Decimal, end: &Decimal| if down { n < end } else { n > end };
        let add = |n: &Decimal, step: &Decimal| n.checked_add(step).ok();
        series((a.decimal(0)?.clone(), a.decimal(1)?.clone(), step), zero, past, add, emit, Value::Decimal)
    }),
];

fn int_series(a: &Args, emit: &mut dyn FnMut(Vec<Value>) -> Result<bool>) -> Result<()> {
    let step = if a.len() > 2 { a.int(2)? } else { 1 };
    let past = move |n: &i64, end: &i64| if step < 0 { n < end } else { n > end };
    series((a.int(0)?, a.int(1)?, step), step == 0, past, |n: &i64, step: &i64| n.checked_add(*step), emit, Value::Int64)
}

