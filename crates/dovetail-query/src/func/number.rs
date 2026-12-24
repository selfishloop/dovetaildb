use dovetail_common::{Decimal, DovetailError, Result, SqlType, Value};

use super::{Args, Def, SetDef};
use crate::cast::{check_float, check_int};
use crate::exact;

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
    int_op(a, |x, y| x / y)
}

fn remainder(a: &Args) -> Result<Value> {
    if a.int(1)? == 0 {
        return Err(division_by_zero());
    }
    int_op(a, |x, y| x % y)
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
        return Err(DovetailError::sql("22003", "input is out of range"));
    }
    float(y)
}

fn log_argument(x: f64) -> Result<()> {
    match x {
        0.0 => Err(DovetailError::sql("2201E", "cannot take logarithm of zero")),
        x if x < 0.0 => Err(DovetailError::sql("2201E", "cannot take logarithm of a negative number")),
        _ => Ok(()),
    }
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
    if result.is_infinite() && x.is_finite() && y.is_finite() {
        return Err(overflow());
    }
    float(result)
}

/// Functions of degrees are exact where the result is.
fn degrees(a: &Args, f: fn(f64) -> f64, exact: [(f64, f64); 4]) -> Result<Value> {
    let x = a.float(0)?;
    if x.is_infinite() {
        return Err(DovetailError::sql("22003", "input is out of range"));
    }
    let x = x % 360.0;
    let turned = if x < 0.0 { x + 360.0 } else { x };
    match exact.iter().find(|(at, _)| *at == turned) {
        Some((_, y)) => float(*y),
        None => float(f(x.to_radians())),
    }
}

fn gcd(a: i128, b: i128) -> i128 {
    if b == 0 { a.abs() } else { gcd(b, a % b) }
}

fn lcm(a: i128, b: i128) -> i128 {
    if a == 0 || b == 0 { 0 } else { (a / gcd(a, b) * b).abs() }
}

fn digits_argument(a: &Args) -> Result<i64> {
    if a.len() > 1 { a.int(1) } else { Ok(0) }
}

/// Rounds to digits after the point, or before it if `digits` is negative.
fn round(a: &Args, how: fn(Decimal, u8) -> Result<Decimal>) -> Result<Value> {
    let (d, digits) = (a.decimal(0)?, digits_argument(a)?);
    if digits >= 0 {
        return decimal(how(d, digits.min(dovetail_common::decimal::MAX_DECIMAL_SCALE as i64) as u8)?);
    }
    let Some(unit) = 10i128.checked_pow(digits.unsigned_abs().min(100) as u32) else {
        return decimal(Decimal::from_i64(0));
    };
    let shifted = how(d.checked_div(Decimal::new(unit, 0))?, 0)?;
    decimal(shifted.checked_mul(Decimal::new(unit, 0))?)
}

fn width_bucket(a: &Args) -> Result<Value> {
    let numbers = |i: usize| match a.value(i) {
        Value::Decimal(d) => Ok(d.to_f64()),
        _ => a.float(i),
    };
    let (x, low, high, count) = (numbers(0)?, numbers(1)?, numbers(2)?, a.int(3)?);
    if count <= 0 {
        return Err(DovetailError::sql("2201G", "count must be greater than zero"));
    }
    if low == high || low.is_nan() || high.is_nan() || x.is_nan() {
        return Err(DovetailError::sql("2201G", "lower bound cannot equal upper bound"));
    }
    let (x, low, high) = if low < high { (x, low, high) } else { (-x, -low, -high) };
    let bucket = match x {
        x if x < low => 0,
        x if x >= high => count + 1,
        _ => ((x - low) / (high - low) * count as f64) as i64 + 1,
    };
    check_int(bucket as i128, a.ret)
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
    ("div", "numeric,numeric", "numeric", |a| {
        let (x, y) = (a.decimal(0)?, a.decimal(1)?);
        decimal(x.checked_sub(x.checked_rem(y)?)?.checked_div(y)?.trunc(0))
    }),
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
    ("sqrt", "float8", "float8", |a| match a.float(0)? {
        x if x < 0.0 => Err(DovetailError::sql("2201F", "cannot take square root of a negative number")),
        x => float(x.sqrt()),
    }),
    ("sqrt", "numeric", "numeric", |a| decimal(exact::sqrt(a.decimal(0)?)?)),
    // PostgreSQL's own result has the same small error for some cubes.
    ("@", "int2;int4;int8", "int2;int4;int8", |a| check_int((a.int(0)? as i128).abs(), a.ret)),
    ("@", "float4;float8", "float4;float8", |a| float(a.float(0)?.abs())),
    ("@", "numeric", "numeric", |a| decimal(a.decimal(0)?.abs())),
    ("cbrt", "float8", "float8", |a| math(a, f64::cbrt)),
    ("exp", "float8", "float8", |a| math(a, f64::exp)),
    ("exp", "numeric", "numeric", |a| decimal(exact::exp(a.decimal(0)?)?)),
    ("ln", "float8", "float8", |a| {
        log_argument(a.float(0)?)?;
        math(a, f64::ln)
    }),
    ("ln", "numeric", "numeric", |a| {
        log_argument(a.decimal(0)?.to_f64())?;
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
        log_argument(a.decimal(0)?.to_f64())?;
        decimal(exact::log(Decimal::from_i64(10), a.decimal(0)?)?)
    }),
    ("log10", "numeric", "numeric", |a| {
        log_argument(a.decimal(0)?.to_f64())?;
        decimal(exact::log(Decimal::from_i64(10), a.decimal(0)?)?)
    }),
    ("log", "numeric,numeric", "numeric", |a| {
        log_argument(a.decimal(0)?.to_f64())?;
        log_argument(a.decimal(1)?.to_f64())?;
        decimal(exact::log(a.decimal(0)?, a.decimal(1)?)?)
    }),
    ("round", "float8", "float8", |a| float(a.float(0)?.round_ties_even())),
    ("round", "numeric;numeric,int4", "numeric", |a| round(a, Decimal::rescale)),
    ("trunc", "float8", "float8", |a| float(a.float(0)?.trunc())),
    ("trunc", "numeric;numeric,int4", "numeric", |a| round(a, |d, digits| d.trunc(digits).rescale(digits))),
    ("floor", "float8", "float8", |a| float(a.float(0)?.floor())),
    ("floor", "numeric", "numeric", |a| decimal(a.decimal(0)?.to_integer(false))),
    ("ceil", "float8", "float8", |a| float(a.float(0)?.ceil())),
    ("ceil", "numeric", "numeric", |a| decimal(a.decimal(0)?.to_integer(true))),
    ("ceiling", "float8", "float8", |a| float(a.float(0)?.ceil())),
    ("ceiling", "numeric", "numeric", |a| decimal(a.decimal(0)?.to_integer(true))),
    ("sign", "float8", "float8", |a| {
        let x = a.float(0)?;
        float(if x == 0.0 { 0.0 } else { x.signum() })
    }),
    ("sign", "numeric", "numeric", |a| decimal(Decimal::from_i64(a.decimal(0)?.mantissa.signum() as i64))),
    ("scale", "numeric", "int4", |a| Ok(Value::Int64(a.decimal(0)?.scale as i64))),
    ("min_scale", "numeric", "int4", |a| Ok(Value::Int64(a.decimal(0)?.normalize().scale as i64))),
    ("trim_scale", "numeric", "numeric", |a| decimal(a.decimal(0)?.normalize())),
    ("gcd", "int4,int4;int8,int8", "int4;int8", |a| int_op(a, gcd)),
    ("lcm", "int4,int4;int8,int8", "int4;int8", |a| int_op(a, lcm)),
    ("factorial", "int8", "numeric", |a| {
        let n = a.int(0)?;
        if n < 0 {
            return Err(DovetailError::sql("22003", "factorial of a negative number is undefined"));
        }
        let numbers = (2..=n as i128).try_fold(1i128, |product, i| product.checked_mul(i));
        decimal(Decimal::new(numbers.ok_or_else(|| DovetailError::sql("22003", "value overflows numeric format"))?, 0))
    }),
    ("width_bucket", "float8,float8,float8,int4;numeric,numeric,numeric,int4", "int4", width_bucket),
    ("pi", "", "float8", |_| float(std::f64::consts::PI)),
    ("degrees", "float8", "float8", |a| math(a, f64::to_degrees)),
    ("radians", "float8", "float8", |a| math(a, f64::to_radians)),
    ("sin", "float8", "float8", |a| math(a, f64::sin)),
    ("cos", "float8", "float8", |a| math(a, f64::cos)),
    ("tan", "float8", "float8", |a| math(a, f64::tan)),
    ("cot", "float8", "float8", |a| float(1.0 / a.float(0)?.tan())),
    ("asin", "float8", "float8", |a| math(a, f64::asin)),
    ("acos", "float8", "float8", |a| math(a, f64::acos)),
    ("atan", "float8", "float8", |a| math(a, f64::atan)),
    ("atan2", "float8,float8", "float8", |a| float(a.float(0)?.atan2(a.float(1)?))),
    ("sinh", "float8", "float8", |a| float(a.float(0)?.sinh())),
    ("cosh", "float8", "float8", |a| float(a.float(0)?.cosh())),
    ("tanh", "float8", "float8", |a| float(a.float(0)?.tanh())),
    ("asinh", "float8", "float8", |a| float(a.float(0)?.asinh())),
    ("acosh", "float8", "float8", |a| math(a, f64::acosh)),
    ("atanh", "float8", "float8", |a| math(a, f64::atanh)),
    ("sind", "float8", "float8", |a| degrees(a, f64::sin, [(30.0, 0.5), (150.0, 0.5), (180.0, 0.0), (330.0, -0.5)])),
    ("cosd", "float8", "float8", |a| degrees(a, f64::cos, [(60.0, 0.5), (90.0, 0.0), (270.0, 0.0), (300.0, 0.5)])),
    ("tand", "float8", "float8", |a| degrees(a, f64::tan, [(45.0, 1.0), (135.0, -1.0), (180.0, 0.0), (225.0, 1.0)])),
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
fn series<T: Copy>(
    (start, end, step): (T, T, T),
    is_zero: bool,
    past: impl Fn(T, T) -> bool,
    add: impl Fn(T, T) -> Option<T>,
    emit: &mut dyn FnMut(Vec<Value>) -> Result<bool>,
    value: impl Fn(T) -> Value,
) -> Result<()> {
    if is_zero {
        return Err(DovetailError::sql("22023", "step size cannot equal zero"));
    }
    let mut n = start;
    while !past(n, end) {
        if !emit(vec![value(n)])? {
            break;
        }
        match add(n, step) {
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
        let step = if a.len() > 2 { a.decimal(2)? } else { Decimal::from_i64(1) };
        let down = step.mantissa < 0;
        let past = move |n: Decimal, end: Decimal| if down { n < end } else { n > end };
        let add = |n: Decimal, step| n.checked_add(step).ok();
        series((a.decimal(0)?, a.decimal(1)?, step), step.mantissa == 0, past, add, emit, Value::Decimal)
    }),
];

fn int_series(a: &Args, emit: &mut dyn FnMut(Vec<Value>) -> Result<bool>) -> Result<()> {
    let step = if a.len() > 2 { a.int(2)? } else { 1 };
    let past = move |n: i64, end: i64| if step < 0 { n < end } else { n > end };
    series((a.int(0)?, a.int(1)?, step), step == 0, past, i64::checked_add, emit, Value::Int64)
}

