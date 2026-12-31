//! Aggregates and window functions.

use std::collections::HashSet;

use dovetail_common::{Decimal, DovetailError, Interval, Result, SqlType, Value};
use dovetail_json::{build_array, build_null, push_json_string};

use super::json::{key_text, object, push_json, to_jsonb};
use crate::array::Array;
use crate::cast::{check_int, Names};
use crate::exact;
use crate::value::compare;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregate {
    CountAll,
    Count,
    Sum,
    Avg,
    Min,
    Max,
    StringAgg,
    ArrayAgg,
    /// `json_agg`, or `jsonb_agg` if `binary`. With `strict` NULL is left out.
    JsonAgg { binary: bool, strict: bool },
    /// With `unique` a key that comes twice is an error.
    JsonObjectAgg { binary: bool, strict: bool, unique: bool },
    BoolAnd,
    BoolOr,
    BitAnd,
    BitOr,
    BitXor,
    Variance { sample: bool, root: bool },
    Regression(Regression),
    AnyValue,
    // The next three get their rows in the order of the last argument.
    PercentileCont,
    PercentileDisc,
    Mode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Regression {
    Corr,
    CovarPop,
    CovarSamp,
    Slope,
    Intercept,
    R2,
    Count,
    AvgX,
    AvgY,
    Sxx,
    Syy,
    Sxy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFunction {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile,
    Lag,
    Lead,
    FirstValue,
    LastValue,
    NthValue,
}

type AggregateDef = (&'static str, &'static str, &'static str, Aggregate);
type WindowDef = (&'static str, &'static str, &'static str, WindowFunction);

const SUMS: &str = "int2;int4;int8;numeric;float4;float8;interval";
const ORDERED: &str = "int2;int4;int8;numeric;float4;float8;text;char;bytea;date;time;timestamp;timestamptz;interval;oid;anyarray;anyenum";
const INTS: &str = "int2;int4;int8";
const NUMBERS: &str = "int2;int4;int8;numeric;float4;float8";
const VARIANCES: &str = "numeric;numeric;numeric;numeric;float8;float8";

const fn variance(sample: bool, root: bool) -> Aggregate {
    Aggregate::Variance { sample, root }
}

const fn object_agg(binary: bool, strict: bool, unique: bool) -> Aggregate {
    Aggregate::JsonObjectAgg { binary, strict, unique }
}

pub const AGGREGATES: &[AggregateDef] = &[
    ("count", "", "int8", Aggregate::CountAll),
    ("count", "any", "int8", Aggregate::Count),
    ("sum", SUMS, "int8;int8;numeric;numeric;float4;float8;interval", Aggregate::Sum),
    ("avg", SUMS, "numeric;numeric;numeric;numeric;float8;float8;interval", Aggregate::Avg),
    ("min", ORDERED, ORDERED, Aggregate::Min),
    ("max", ORDERED, ORDERED, Aggregate::Max),
    ("string_agg", "text,text;bytea,bytea", "text;bytea", Aggregate::StringAgg),
    ("array_agg", "anynonarray", "anyarray", Aggregate::ArrayAgg),
    ("array_agg", "anyarray", "anyarray", Aggregate::ArrayAgg),
    ("json_agg", "anyelement", "json", Aggregate::JsonAgg { binary: false, strict: false }),
    ("json_agg_strict", "anyelement", "json", Aggregate::JsonAgg { binary: false, strict: true }),
    ("jsonb_agg", "anyelement", "jsonb", Aggregate::JsonAgg { binary: true, strict: false }),
    ("jsonb_agg_strict", "anyelement", "jsonb", Aggregate::JsonAgg { binary: true, strict: true }),
    ("json_object_agg", "any,any", "json", object_agg(false, false, false)),
    ("json_object_agg_strict", "any,any", "json", object_agg(false, true, false)),
    ("json_object_agg_unique", "any,any", "json", object_agg(false, false, true)),
    ("json_object_agg_unique_strict", "any,any", "json", object_agg(false, true, true)),
    ("jsonb_object_agg", "any,any", "jsonb", object_agg(true, false, false)),
    ("jsonb_object_agg_strict", "any,any", "jsonb", object_agg(true, true, false)),
    ("jsonb_object_agg_unique", "any,any", "jsonb", object_agg(true, false, true)),
    ("jsonb_object_agg_unique_strict", "any,any", "jsonb", object_agg(true, true, true)),
    ("bool_and", "bool", "bool", Aggregate::BoolAnd),
    ("every", "bool", "bool", Aggregate::BoolAnd),
    ("bool_or", "bool", "bool", Aggregate::BoolOr),
    ("bit_and", INTS, INTS, Aggregate::BitAnd),
    ("bit_or", INTS, INTS, Aggregate::BitOr),
    ("bit_xor", INTS, INTS, Aggregate::BitXor),
    ("variance", NUMBERS, VARIANCES, variance(true, false)),
    ("var_samp", NUMBERS, VARIANCES, variance(true, false)),
    ("var_pop", NUMBERS, VARIANCES, variance(false, false)),
    ("stddev", NUMBERS, VARIANCES, variance(true, true)),
    ("stddev_samp", NUMBERS, VARIANCES, variance(true, true)),
    ("stddev_pop", NUMBERS, VARIANCES, variance(false, true)),
    ("corr", "float8,float8", "float8", Aggregate::Regression(Regression::Corr)),
    ("covar_pop", "float8,float8", "float8", Aggregate::Regression(Regression::CovarPop)),
    ("covar_samp", "float8,float8", "float8", Aggregate::Regression(Regression::CovarSamp)),
    ("regr_slope", "float8,float8", "float8", Aggregate::Regression(Regression::Slope)),
    ("regr_intercept", "float8,float8", "float8", Aggregate::Regression(Regression::Intercept)),
    ("regr_r2", "float8,float8", "float8", Aggregate::Regression(Regression::R2)),
    ("regr_count", "float8,float8", "int8", Aggregate::Regression(Regression::Count)),
    ("regr_avgx", "float8,float8", "float8", Aggregate::Regression(Regression::AvgX)),
    ("regr_avgy", "float8,float8", "float8", Aggregate::Regression(Regression::AvgY)),
    ("regr_sxx", "float8,float8", "float8", Aggregate::Regression(Regression::Sxx)),
    ("regr_syy", "float8,float8", "float8", Aggregate::Regression(Regression::Syy)),
    ("regr_sxy", "float8,float8", "float8", Aggregate::Regression(Regression::Sxy)),
    ("any_value", "anyelement", "anyelement", Aggregate::AnyValue),
    ("percentile_cont", "float8,float8;float8,interval", "float8;interval", Aggregate::PercentileCont),
    ("percentile_cont", "float8[],float8;float8[],interval", "float8[];interval[]", Aggregate::PercentileCont),
    ("percentile_disc", "float8,anyelement", "anyelement", Aggregate::PercentileDisc),
    ("percentile_disc", "float8[],anyelement", "anyarray", Aggregate::PercentileDisc),
    ("mode", "anyelement", "anyelement", Aggregate::Mode),
];

pub const WINDOW_FUNCTIONS: &[WindowDef] = &[
    ("row_number", "", "int8", WindowFunction::RowNumber),
    ("rank", "", "int8", WindowFunction::Rank),
    ("dense_rank", "", "int8", WindowFunction::DenseRank),
    ("percent_rank", "", "float8", WindowFunction::PercentRank),
    ("cume_dist", "", "float8", WindowFunction::CumeDist),
    ("ntile", "int4", "int4", WindowFunction::Ntile),
    ("lag", "anyelement;anyelement,int4;anyelement,int4,anyelement", "anyelement", WindowFunction::Lag),
    ("lead", "anyelement;anyelement,int4;anyelement,int4,anyelement", "anyelement", WindowFunction::Lead),
    ("first_value", "anyelement", "anyelement", WindowFunction::FirstValue),
    ("last_value", "anyelement", "anyelement", WindowFunction::LastValue),
    ("nth_value", "anyelement,int4", "anyelement", WindowFunction::NthValue),
];

impl Aggregate {
    /// If the aggregate needs `WITHIN GROUP (ORDER BY ..)`.
    pub fn is_ordered_set(self) -> bool {
        matches!(self, Aggregate::PercentileCont | Aggregate::PercentileDisc | Aggregate::Mode)
    }

    /// If the result can depend on the order of the rows, for floats in the last digit.
    pub fn uses_order(self) -> bool {
        use Aggregate::*;
        matches!(self, Sum | Avg | Variance { .. } | Regression(_) | StringAgg | ArrayAgg | JsonAgg { .. } | JsonObjectAgg { .. } | AnyValue) || self.is_ordered_set()
    }

    /// If two equal values count like one, so that DISTINCT changes nothing.
    pub fn ignores_repetition(self) -> bool {
        use Aggregate::*;
        matches!(self, Min | Max | BoolAnd | BoolOr | BitAnd | BitOr)
    }

    /// If the results of two parts of the rows can become the result of all of them.
    pub fn can_merge(self) -> bool {
        use Aggregate::*;
        matches!(self, CountAll | Count | Sum | Avg | Min | Max | BoolAnd | BoolOr | BitAnd | BitOr | BitXor | AnyValue)
    }

    /// If adding a row needs nothing from the database.
    pub fn is_pure(self) -> bool {
        !matches!(self, Aggregate::JsonAgg { .. } | Aggregate::JsonObjectAgg { .. })
    }

    /// If rows with NULL are part of the result.
    fn keeps_nulls(self) -> bool {
        matches!(self, Aggregate::CountAll | Aggregate::ArrayAgg | Aggregate::JsonAgg { .. } | Aggregate::JsonObjectAgg { .. })
    }
}

/// Sums for variance and regression by the method of Youngs and Cramer, as PostgreSQL has them.
#[derive(Debug, Clone, Default)]
pub struct Moments {
    n: f64,
    sum_x: f64,
    sum_xx: f64,
    sum_y: f64,
    sum_yy: f64,
    sum_xy: f64,
}

impl Moments {
    fn add(&mut self, x: f64, y: f64) {
        self.n += 1.0;
        self.sum_x += x;
        self.sum_y += y;
        if self.n > 1.0 {
            let (dx, dy) = (x * self.n - self.sum_x, y * self.n - self.sum_y);
            let scale = 1.0 / (self.n * (self.n - 1.0));
            self.sum_xx += dx * dx * scale;
            self.sum_yy += dy * dy * scale;
            self.sum_xy += dx * dy * scale;
        } else if !x.is_finite() || !y.is_finite() {
            (self.sum_xx, self.sum_yy, self.sum_xy) = (f64::NAN, f64::NAN, f64::NAN);
        }
    }
}

/// An `i128` that can stand at every eighth byte. With one that needs 16 the states would be larger by a half.
#[derive(Debug, Clone, Copy)]
#[repr(C, packed(8))]
pub struct Wide(pub i128);

/// What an aggregate keeps for one group.
#[derive(Debug, Clone)]
pub enum State {
    /// No row has counted yet.
    Empty,
    Count(i64),
    Int { sum: Wide, count: i64 },
    /// The sum has the scale `rows % 256`, and `rows / 256` is the number of rows.
    Decimal { sum: Wide, rows: u64 },
    /// Sums that need more digits, NaN and infinities.
    Large(Box<(Decimal, i64)>),
    Float { sum: f64, count: i64 },
    Interval { sum: Interval, count: i64 },
    /// The one value of `min` and others.
    One(Value),
    Text(String),
    Bytes(Vec<u8>),
    Items(Vec<Value>),
    Fields(Vec<(String, Vec<u8>)>),
    /// The text of an object and its keys, of which none may come twice.
    Unique(Box<(String, HashSet<String>)>),
    Exact(Box<Exact>),
    Moments(Box<Moments>),
    /// The argument in front of the order and the values.
    Sorted(Box<(Value, Vec<Value>)>),
}

/// The sums of the values and of their squares.
#[derive(Debug, Clone)]
pub struct Exact {
    sum: Decimal,
    squares: Decimal,
    count: i64,
}

// A query can have millions of groups, so large and rare states lie elsewhere.
const _: () = assert!(std::mem::size_of::<State>() == 32);

/// The definition of one aggregate in a query.
pub struct Call<'a> {
    pub kind: Aggregate,
    pub args: &'a [SqlType],
    pub ret: &'a SqlType,
    pub names: &'a dyn Names,
}

fn duplicate_key(key: &str) -> DovetailError {
    DovetailError::sql("22030", format!("duplicate JSON object key value: \"{key}\""))
}

fn sum_float(sum: f64, x: f64, ty: &SqlType) -> Result<f64> {
    let next = if *ty == SqlType::Float4 { (sum as f32 + x as f32) as f64 } else { sum + x };
    if next.is_infinite() && sum.is_finite() && x.is_finite() {
        return Err(DovetailError::sql("22003", "value out of range: overflow"));
    }
    Ok(next)
}

fn to_decimal(value: &Value) -> Option<Decimal> {
    match value {
        Value::Int64(n) => Some(Decimal::from_i64(*n)),
        Value::Decimal(d) => Some(d.clone()),
        _ => None,
    }
}

impl State {
    fn decimal(sum: Decimal, count: i64) -> State {
        match sum.small() {
            Some((sum, scale)) => State::Decimal { sum: Wide(sum), rows: (count as u64) << 8 | scale as u64 },
            None => State::Large(Box::new((sum, count))),
        }
    }

    /// Adds a sum of `count` rows to a state with decimal numbers.
    #[inline]
    fn add_decimal(&mut self, more: &Decimal, count: i64) -> Result<()> {
        if let (State::Decimal { sum, rows }, Some((n, scale))) = (&mut *self, more.small()) {
            if *rows as u8 == scale {
                // The result is in place too, or too large for it.
                let next = { sum.0 }.checked_add(n).and_then(|next| Decimal::new(next, scale).small());
                if let Some((next, _)) = next {
                    (*sum, *rows) = (Wide(next), *rows + ((count as u64) << 8));
                    return Ok(());
                }
            }
        }
        let (sum, rows) = match self {
            State::Decimal { sum, rows } => (Decimal::new(sum.0, *rows as u8), (*rows >> 8) as i64),
            State::Large(all) => (std::mem::replace(&mut all.0, Decimal::NAN), all.1),
            _ => return Err(DovetailError::sql("XX000", "internal error: not a sum of decimal numbers")),
        };
        *self = State::decimal(sum.checked_add(more)?, rows + count);
        Ok(())
    }

    pub fn new(kind: Aggregate) -> State {
        match kind {
            Aggregate::CountAll | Aggregate::Count => State::Count(0),
            Aggregate::Regression(Regression::Count) => State::Moments(Box::default()),
            _ => State::Empty,
        }
    }

    /// [`State::add`] without an argument.
    #[inline]
    pub fn add_row(&mut self, call: &Call) -> Result<()> {
        if let State::Count(n) = self {
            *n += 1;
            return Ok(());
        }
        self.add(call, &[])
    }

    /// [`State::add`] with one argument, of which the most frequent are done here.
    #[inline]
    pub fn add_value(&mut self, call: &Call, value: &Value) -> Result<()> {
        if let (State::Int { sum, count }, Value::Int64(n)) = (&mut *self, value) {
            if let Some(next) = { sum.0 }.checked_add(*n as i128) {
                (*sum, *count) = (Wide(next), *count + 1);
                return Ok(());
            }
        }
        self.add(call, std::slice::from_ref(value))
    }

    pub fn add(&mut self, call: &Call, args: &[Value]) -> Result<()> {
        let nulls = args.iter().any(|v| matches!(v, Value::Null));
        if nulls && !call.kind.keeps_nulls() && (call.kind != Aggregate::StringAgg || args[0] == Value::Null) {
            return Ok(());
        }
        if let State::Count(n) = self {
            *n += 1;
            return Ok(());
        }
        match call.kind {
            Aggregate::Sum | Aggregate::Avg => self.add_number(call, &args[0])?,
            Aggregate::Min | Aggregate::Max => {
                let order = |best: &Value| match (&args[0], best, call.args.first()) {
                    (Value::Text(a), Value::Text(b), Some(SqlType::Char(_))) => a.trim_end_matches(' ').cmp(b.trim_end_matches(' ')),
                    (a, b, _) => compare(a, b),
                };
                let better = match self {
                    State::One(best) if call.kind == Aggregate::Min => order(best).is_lt(),
                    State::One(best) => order(best).is_gt(),
                    _ => true,
                };
                if better {
                    *self = State::One(args[0].clone());
                }
            }
            Aggregate::AnyValue => {
                if matches!(self, State::Empty) {
                    *self = State::One(args[0].clone());
                }
            }
            Aggregate::BoolAnd | Aggregate::BoolOr | Aggregate::BitAnd | Aggregate::BitOr | Aggregate::BitXor => {
                let next = match (&*self, &args[0], call.kind) {
                    (State::One(Value::Bool(a)), Value::Bool(b), Aggregate::BoolAnd) => Value::Bool(*a && *b),
                    (State::One(Value::Bool(a)), Value::Bool(b), _) => Value::Bool(*a || *b),
                    (State::One(Value::Int64(a)), Value::Int64(b), Aggregate::BitAnd) => Value::Int64(a & b),
                    (State::One(Value::Int64(a)), Value::Int64(b), Aggregate::BitOr) => Value::Int64(a | b),
                    (State::One(Value::Int64(a)), Value::Int64(b), _) => Value::Int64(a ^ b),
                    (_, first, _) => first.clone(),
                };
                *self = State::One(next);
            }
            Aggregate::StringAgg => match (&mut *self, &args[0], &args[1]) {
                (State::Text(all), Value::Text(s), separator) => {
                    if let Value::Text(separator) = separator {
                        all.push_str(separator);
                    }
                    all.push_str(s);
                }
                (State::Bytes(all), Value::Blob(b), separator) => {
                    if let Value::Blob(separator) = separator {
                        all.extend(separator);
                    }
                    all.extend(b);
                }
                (_, Value::Blob(b), _) => *self = State::Bytes(b.clone()),
                (_, Value::Text(s), _) => *self = State::Text(s.clone()),
                _ => {}
            },
            Aggregate::ArrayAgg => {
                if let SqlType::Array(item) = &call.args[0] {
                    self.check_shape(&args[0], item)?;
                }
                self.push(args[0].clone());
            }
            Aggregate::JsonAgg { binary: true, strict } => {
                if strict && nulls {
                    if matches!(self, State::Empty) {
                        *self = State::Items(vec![]);
                    }
                    return Ok(());
                }
                self.push(Value::Jsonb(to_jsonb(&args[0], &call.args[0], call.names)?));
            }
            Aggregate::JsonAgg { binary: false, strict } => {
                let all = self.text_or(|| "[".into());
                if strict && nulls {
                    return Ok(());
                }
                if all.len() > 1 {
                    // Rows and arrays get lines of their own.
                    let lines = !nulls && (call.args[0].is_record() || call.args[0].item().is_some());
                    all.push_str(if lines { ", \n " } else { ", " });
                }
                push_json(&args[0], &call.args[0], call.names, all);
            }
            Aggregate::JsonObjectAgg { binary, strict, unique } => {
                if args[0] == Value::Null {
                    return Err(DovetailError::sql(if binary { "22023" } else { "22004" }, "field name must not be null"));
                }
                let key = key_text(&args[0], &call.args[0], call.names)?;
                if binary {
                    if matches!(self, State::Empty) {
                        *self = State::Fields(vec![]);
                    }
                    let State::Fields(all) = self else { unreachable!() };
                    if !strict || unique || args[1] != Value::Null {
                        all.push((key, to_jsonb(&args[1], &call.args[1], call.names)?));
                    }
                    return Ok(());
                }
                if matches!(self, State::Empty) {
                    *self = State::Unique(Box::new(("{ ".into(), HashSet::new())));
                }
                let State::Unique(unique_keys) = self else { unreachable!() };
                let (all, keys) = &mut **unique_keys;
                if unique && !keys.insert(key.clone()) {
                    return Err(duplicate_key(&key));
                }
                if strict && args[1] == Value::Null {
                    return Ok(());
                }
                if all.len() > 2 {
                    all.push_str(", ");
                }
                push_json_string(&key, all);
                all.push_str(" : ");
                push_json(&args[1], &call.args[1], call.names, all);
            }
            Aggregate::Variance { .. } => match (&mut *self, to_decimal(&args[0]), &args[0]) {
                (State::Exact(all), Some(d), _) => {
                    all.sum = all.sum.checked_add(&d)?;
                    all.squares = all.squares.checked_add(&d.checked_mul(&d)?)?;
                    all.count += 1;
                }
                (_, Some(d), _) => *self = State::Exact(Box::new(Exact { squares: d.checked_mul(&d)?, sum: d, count: 1 })),
                (State::Moments(m), _, Value::Float64(x)) => m.add(*x, 0.0),
                (_, _, Value::Float64(x)) => {
                    let mut m = Moments::default();
                    m.add(*x, 0.0);
                    *self = State::Moments(Box::new(m));
                }
                _ => {}
            },
            Aggregate::Regression(_) => {
                if matches!(self, State::Empty) {
                    *self = State::Moments(Box::default());
                }
                // The first argument is Y.
                if let (State::Moments(m), [Value::Float64(y), Value::Float64(x)]) = (&mut *self, args) {
                    m.add(*x, *y);
                }
            }
            Aggregate::PercentileCont | Aggregate::PercentileDisc | Aggregate::Mode => {
                let value = args[args.len() - 1].clone();
                match self {
                    State::Sorted(all) => all.1.push(value),
                    _ => *self = State::Sorted(Box::new((args[0].clone(), vec![value]))),
                }
            }
            Aggregate::CountAll | Aggregate::Count => {}
        }
        Ok(())
    }

    fn text_or(&mut self, new: fn() -> String) -> &mut String {
        if !matches!(self, State::Text(_)) {
            *self = State::Text(new());
        }
        match self {
            State::Text(s) => s,
            _ => unreachable!(),
        }
    }

    /// Arrays can only be collected if all have the same shape.
    fn check_shape(&self, value: &Value, item: &SqlType) -> Result<()> {
        let Value::Array(bytes) = value else {
            return Err(DovetailError::sql("22004", "cannot accumulate null arrays"));
        };
        let dims = Array::read(bytes, item)?.dims;
        if dims.is_empty() {
            return Err(DovetailError::sql("2202E", "cannot accumulate empty arrays"));
        }
        if let State::Items(all) = self {
            if let Some(Value::Array(first)) = all.first() {
                if Array::read(first, item)?.dims != dims {
                    return Err(DovetailError::sql("2202E", "cannot accumulate arrays of different dimensionality"));
                }
            }
        }
        Ok(())
    }

    fn push(&mut self, value: Value) {
        match self {
            State::Items(all) => all.push(value),
            _ => *self = State::Items(vec![value]),
        }
    }

    /// Adds what was found in later rows, see [`Aggregate::can_merge`].
    pub fn merge(&mut self, call: &Call, later: State) -> Result<()> {
        match (&mut *self, later) {
            (_, State::Empty) => {}
            (State::Empty, later) => *self = later,
            (State::Count(a), State::Count(b)) => *a += b,
            (State::Int { sum, count }, State::Int { sum: more, count: n }) => {
                *sum = Wide({ sum.0 }.checked_add(more.0).ok_or_else(|| DovetailError::sql("22003", "bigint out of range"))?);
                *count += n;
            }
            (State::Decimal { .. } | State::Large(_), State::Decimal { sum, rows }) => {
                self.add_decimal(&Decimal::new(sum.0, rows as u8), (rows >> 8) as i64)?;
            }
            (State::Decimal { .. } | State::Large(_), State::Large(more)) => self.add_decimal(&more.0, more.1)?,
            (State::Float { sum, count }, State::Float { sum: more, count: n }) => {
                *sum = sum_float(*sum, more, call.ret)?;
                *count += n;
            }
            (State::Interval { sum, count }, State::Interval { sum: more, count: n }) => {
                *sum = sum.checked_add(more)?;
                *count += n;
            }
            (State::One(_), State::One(value)) => self.add(call, &[value])?,
            _ => return Err(DovetailError::sql("XX000", "internal error: parts of an aggregate do not fit")),
        }
        Ok(())
    }

    fn add_number(&mut self, call: &Call, value: &Value) -> Result<()> {
        let bigint = || DovetailError::sql("22003", "bigint out of range");
        match (&mut *self, value) {
            (State::Int { sum, count }, Value::Int64(n)) => {
                *sum = Wide({ sum.0 }.checked_add(*n as i128).ok_or_else(bigint)?);
                *count += 1;
            }
            (State::Decimal { .. } | State::Large(_), Value::Decimal(d)) => self.add_decimal(d, 1)?,
            (State::Float { sum, count }, Value::Float64(x)) => {
                *sum = sum_float(*sum, *x, call.ret)?;
                *count += 1;
            }
            (State::Interval { sum, count }, Value::Interval(i)) => {
                *sum = sum.checked_add(*i)?;
                *count += 1;
            }
            (_, Value::Int64(n)) => *self = State::Int { sum: Wide(*n as i128), count: 1 },
            (_, Value::Decimal(d)) => *self = State::decimal(d.clone(), 1),
            (_, Value::Float64(x)) => *self = State::Float { sum: *x, count: 1 },
            (_, Value::Interval(i)) => *self = State::Interval { sum: *i, count: 1 },
            _ => {}
        }
        Ok(())
    }

    /// The result so far. More rows can be added after that.
    pub fn result(&self, call: &Call) -> Result<Value> {
        Ok(match (self, call.kind) {
            (State::Empty, _) => Value::Null,
            (State::Count(n), _) => Value::Int64(*n),
            (State::Int { sum, .. }, Aggregate::Sum) => match call.ret {
                SqlType::Int8 => check_int(sum.0, call.ret)?,
                _ => Value::Decimal(Decimal::new(sum.0, 0)),
            },
            (State::Int { sum, count }, _) => {
                Value::Decimal(Decimal::new(sum.0, 0).checked_div(&Decimal::from_i64(*count))?)
            }
            (State::Decimal { sum, rows }, Aggregate::Sum) => Value::Decimal(Decimal::new(sum.0, *rows as u8)),
            (State::Decimal { sum, rows }, _) => {
                Value::Decimal(Decimal::new(sum.0, *rows as u8).checked_div(&Decimal::from_i64((*rows >> 8) as i64))?)
            }
            (State::Large(all), Aggregate::Sum) => Value::Decimal(all.0.clone()),
            (State::Large(all), _) => Value::Decimal(all.0.checked_div(&Decimal::from_i64(all.1))?),
            (State::Float { sum, .. }, Aggregate::Sum) => Value::Float64(*sum),
            (State::Float { sum, count }, _) => Value::Float64(sum / *count as f64),
            (State::Interval { sum, .. }, Aggregate::Sum) => Value::Interval(*sum),
            (State::Interval { sum, count }, _) => Value::Interval(sum.checked_mul(1.0 / *count as f64)?),
            (State::One(value), _) => value.clone(),
            (State::Text(s), Aggregate::JsonAgg { .. }) => Value::Text(format!("{s}]")),
            (State::Unique(all), _) => Value::Text(format!("{} }}", all.0)),
            (State::Text(s), _) => Value::Text(s.clone()),
            (State::Bytes(b), _) => Value::Blob(b.clone()),
            (State::Items(items), Aggregate::ArrayAgg) => match &call.args[0] {
                SqlType::Array(item) => {
                    let read = |v: &Value| match v {
                        Value::Array(b) => Array::read(b, item),
                        _ => Ok(Array::default()),
                    };
                    let arrays = items.iter().map(read).collect::<Result<Vec<_>>>()?;
                    let same = |_| DovetailError::sql("2202E", "cannot accumulate arrays of different dimensionality");
                    Array::nest(arrays).map_err(same)?.into_value()
                }
                _ => Array::from_items(items.clone()).into_value(),
            },
            (State::Items(items), _) => {
                Value::Jsonb(build_array(items.iter().filter_map(|v| if let Value::Jsonb(b) = v { Some(&b[..]) } else { None })))
            }
            (State::Fields(fields), kind) => {
                let mut fields = fields.clone();
                if let Aggregate::JsonObjectAgg { strict, unique, .. } = kind {
                    let mut keys = HashSet::new();
                    if let Some((key, _)) = fields.iter().find(|(key, _)| unique && !keys.insert(key.as_str())) {
                        return Err(duplicate_key(key));
                    }
                    let null = build_null();
                    fields.retain(|(_, value)| !strict || *value != null);
                }
                Value::Jsonb(object(fields, call.names.dict()))
            }
            (State::Exact(all), Aggregate::Variance { sample, root }) => {
                let Exact { sum, squares, count: n } = &**all;
                let n = *n;
                if sample && n <= 1 {
                    return Ok(Value::Null);
                }
                if !squares.is_finite() {
                    return Ok(Value::Decimal(Decimal::NAN));
                }
                if n <= 1 {
                    return Ok(Value::Decimal(Decimal::from_i64(0)));
                }
                let count = Decimal::from_i64(n);
                let numerator = count.checked_mul(squares)?.checked_sub(&sum.checked_mul(sum)?)?;
                if numerator.signum() <= 0 {
                    return Ok(Value::Decimal(Decimal::from_i64(0)));
                }
                let divisor = count.checked_mul(&Decimal::from_i64(if sample { n - 1 } else { n }))?;
                let variance = numerator.checked_div(&divisor)?;
                Value::Decimal(if root { exact::sqrt_to(&variance, variance.scale())? } else { variance })
            }
            (State::Moments(m), Aggregate::Variance { sample, root }) => {
                let divisor = if sample { m.n - 1.0 } else { m.n };
                if divisor <= 0.0 {
                    return Ok(Value::Null);
                }
                let variance = m.sum_xx / divisor;
                Value::Float64(if root { variance.sqrt() } else { variance })
            }
            (State::Moments(m), Aggregate::Regression(kind)) => regression(m, kind),
            (State::Sorted(all), Aggregate::Mode) => mode(&all.0, &all.1),
            (State::Sorted(all), _) => percentile(call, &all.0, &all.1)?,
            _ => Value::Null,
        })
    }
}

fn regression(m: &Moments, kind: Regression) -> Value {
    if kind == Regression::Count {
        return Value::Int64(m.n as i64);
    }
    if m.n < 1.0 || (kind == Regression::CovarSamp && m.n < 2.0) {
        return Value::Null;
    }
    let result = match kind {
        Regression::CovarPop => m.sum_xy / m.n,
        Regression::CovarSamp => m.sum_xy / (m.n - 1.0),
        Regression::AvgX => m.sum_x / m.n,
        Regression::AvgY => m.sum_y / m.n,
        Regression::Sxx => m.sum_xx,
        Regression::Syy => m.sum_yy,
        Regression::Sxy => m.sum_xy,
        Regression::Corr if m.sum_xx == 0.0 || m.sum_yy == 0.0 => return Value::Null,
        Regression::Corr => m.sum_xy / (m.sum_xx * m.sum_yy).sqrt(),
        _ if m.sum_xx == 0.0 => return Value::Null,
        Regression::Slope => m.sum_xy / m.sum_xx,
        Regression::Intercept => (m.sum_y - m.sum_x * m.sum_xy / m.sum_xx) / m.n,
        // All points are on a horizontal line.
        _ if m.sum_yy == 0.0 => 1.0,
        _ => (m.sum_xy * m.sum_xy) / (m.sum_xx * m.sum_yy),
    };
    Value::Float64(result)
}

/// The most frequent value, the first one of several. `items` are sorted.
fn mode(first: &Value, items: &[Value]) -> Value {
    let (mut best, mut best_count) = (first, 0);
    let mut start = 0;
    for i in 1..=items.len() {
        if i == items.len() || compare(&items[i], &items[start]).is_ne() {
            if i - start > best_count {
                (best, best_count) = (&items[start], i - start);
            }
            start = i;
        }
    }
    best.clone()
}

fn percentile(call: &Call, fraction: &Value, items: &[Value]) -> Result<Value> {
    let one = |fraction: &Value| -> Result<Value> {
        let Value::Float64(p) = fraction else { return Ok(Value::Null) };
        if !(0.0..=1.0).contains(p) {
            let message = format!("percentile value {} is not between 0 and 1", crate::text::float8(*p));
            return Err(DovetailError::sql("22003", message));
        }
        if call.kind == Aggregate::PercentileDisc {
            let row = (p * items.len() as f64).ceil().max(1.0) as usize;
            return Ok(items[row - 1].clone());
        }
        let at = p * (items.len() - 1) as f64;
        let (low, high) = (&items[at.floor() as usize], &items[at.ceil() as usize]);
        let part = at - at.floor();
        Ok(match (low, high) {
            _ if part == 0.0 => low.clone(),
            (Value::Float64(a), Value::Float64(b)) => Value::Float64(a + part * (b - a)),
            (Value::Interval(a), Value::Interval(b)) => {
                Value::Interval(a.checked_add(b.checked_add(a.checked_neg()?)?.checked_mul(part)?)?)
            }
            _ => Value::Null,
        })
    };
    match (fraction, &call.args[0]) {
        (Value::Array(bytes), SqlType::Array(item)) => {
            let mut array = Array::read(bytes, item)?;
            for item in &mut array.items {
                *item = one(item)?;
            }
            Ok(array.into_value())
        }
        _ => one(fraction),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cast::tests::NoNames;
    use crate::cast::{cast, value_text};
    use crate::func::{resolve, Kind};

    /// The answers are PostgreSQL's.
    #[test]
    fn results_agree_with_postgresql() {
        use SqlType::*;
        let names = NoNames::default();
        let list = |t: SqlType| Array(Box::new(t));
        let numeric = [Some("1.5"), Some("2.25"), None, Some("10")];
        let ints = [Some("1"), Some("2"), Some("4"), None];
        let floats = [Some("1.5"), Some("2.5"), Some("4.25"), None];
        let intervals = [Some("1 day"), Some("2 days 03:00"), None, Some("1 mon")];
        let texts = [Some("a"), Some("b"), None, Some("c")];
        type Column<'a> = (SqlType, [Option<&'a str>; 4]);
        let all = |s: &'static str| [Some(s); 4];
        let cases: Vec<(&str, Vec<Column>, &str)> = vec![
            ("var_pop", vec![(Int4, ints)], "1.5555555555555556"),
            ("var_samp", vec![(Int4, ints)], "2.3333333333333333"),
            ("stddev", vec![(Int4, ints)], "1.5275252316519467"),
            ("stddev_pop", vec![(Int4, ints)], "1.2472191289246471"),
            ("variance", vec![(Numeric(None), numeric)], "22.1458333333333333"),
            ("stddev", vec![(Numeric(None), numeric)], "4.7059359678318333"),
            ("avg", vec![(Numeric(None), numeric)], "4.5833333333333333"),
            ("avg", vec![(Int4, ints)], "2.3333333333333333"),
            ("sum", vec![(Numeric(None), numeric)], "13.75"),
            ("var_pop", vec![(Float8, floats)], "1.2916666666666667"),
            ("stddev", vec![(Float8, floats)], "1.3919410907075054"),
            ("avg", vec![(Float8, floats)], "2.75"),
            ("avg", vec![(Interval, intervals)], "11 days 01:00:00"),
            ("sum", vec![(Interval, intervals)], "1 mon 3 days 03:00:00"),
            ("corr", vec![(Int4, ints), (Float8, floats)], "0.9994237971287663"),
            ("covar_samp", vec![(Int4, ints), (Float8, floats)], "2.125"),
            ("regr_slope", vec![(Float8, floats), (Int4, ints)], "0.9107142857142858"),
            ("regr_intercept", vec![(Float8, floats), (Int4, ints)], "0.6249999999999997"),
            ("regr_r2", vec![(Float8, floats), (Int4, ints)], "0.9988479262672811"),
            ("regr_sxx", vec![(Float8, floats), (Int4, ints)], "4.666666666666666"),
            ("percentile_cont", vec![(Float8, all("0.5")), (Int4, ints)], "2"),
            ("percentile_disc", vec![(list(Float8), all("{0.25,0.5}")), (Int4, ints)], "{1,2}"),
            ("percentile_cont", vec![(list(Float8), all("{0,0.3}")), (Float8, floats)], "{1.5,2.1}"),
            ("mode", vec![(Text, texts)], "a"),
            ("string_agg", vec![(Text, texts), (Unknown, [None; 4])], "abc"),
            ("bit_xor", vec![(Int4, ints)], "7"),
            ("json_agg", vec![(Text, texts)], r#"["a", "b", null, "c"]"#),
            ("json_object_agg", vec![(Text, all("k")), (Int4, ints)], r#"{ "k" : 1, "k" : 2, "k" : 4, "k" : null }"#),
            ("count", vec![(Text, texts)], "3"),
            ("max", vec![(Text, texts)], "c"),
        ];
        for (name, columns, expected) in cases {
            let types: Vec<SqlType> = columns.iter().map(|c| c.0.clone()).collect();
            let resolved = resolve(name, &types).unwrap();
            let Kind::Aggregate(kind) = resolved.function.kind else { panic!("{name}") };
            let call = Call { kind, args: &resolved.args, ret: &resolved.ret, names: &names };
            let mut state = State::new(kind);
            for row in 0..4 {
                let arg = |(i, column): (usize, &Column)| match column.1[row] {
                    None => Value::Null,
                    Some(s) => cast(Value::Text(s.into()), &Text, &resolved.args[i], true, &names).unwrap(),
                };
                let args: Vec<Value> = columns.iter().enumerate().map(arg).collect();
                state.add(&call, &args).unwrap();
            }
            assert_eq!(value_text(&state.result(&call).unwrap(), &resolved.ret, &names), expected, "{name}");
        }
    }
}
