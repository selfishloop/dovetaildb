use dovetail_common::datetime::{
    add_interval, check_date, check_timestamp, days_from_ymd, days_in_month, now_micros, written_zone, ymd_from_days,
    INFINITY, MICROS_PER_DAY, MICROS_PER_SECOND, NEG_INFINITY,
};
use dovetail_common::timezone::{at_time_zone, Zone};
use dovetail_common::{Decimal, DovetailError, Interval, Result, SqlType, Value};

use super::number::division_by_zero;
use super::to_char::{date_to_char, iso_week, number_to_char, parse_with_format, to_number, Moment, Number};
use super::{Args, Def, SetDef};
use crate::cast::Names;

fn is_infinite(t: i64) -> bool {
    t == INFINITY || t == NEG_INFINITY
}

/// A moment with the type of the result.
fn stamp(a: &Args, micros: i64) -> Result<Value> {
    Ok(if *a.ret == SqlType::TimestampTz(None) { Value::TimestampTz(micros) } else { Value::Timestamp(micros) })
}

fn interval(i: Interval) -> Result<Value> {
    Ok(Value::Interval(i))
}

fn text(s: String) -> Result<Value> {
    Ok(Value::Text(s))
}

fn date_plus(a: &Args, date: usize, days: i64) -> Result<Value> {
    match a.int(date)? as i32 {
        d @ (i32::MAX | i32::MIN) => Ok(Value::Date(d)),
        d => Ok(Value::Date(check_date(d as i64 + days)?)),
    }
}

/// The moment in argument `i`, which may be a date.
fn micros(a: &Args, i: usize) -> Result<i64> {
    match (a.value(i), a.int(i)?) {
        (Value::Date(i32::MAX), _) => Ok(INFINITY),
        (Value::Date(i32::MIN), _) => Ok(NEG_INFINITY),
        (Value::Date(_), days) => check_timestamp(days.saturating_mul(MICROS_PER_DAY)),
        (_, t) => Ok(t),
    }
}

/// Months and days are counted by the clocks of the zone, hours are not.
fn add_in_zone(t: i64, by: Interval, zone: &Zone) -> Result<i64> {
    if is_infinite(t) || !by.is_finite() || (by.months == 0 && by.days == 0) {
        return add_interval(t, by);
    }
    let local = add_interval(zone.to_local(t), Interval::new(by.months, by.days, 0))?;
    add_interval(check_timestamp(zone.to_utc(local))?, Interval::new(0, 0, by.micros))
}

fn plus_interval(a: &Args, at: usize, by: Interval) -> Result<Value> {
    let t = micros(a, at)?;
    stamp(a, if let Value::TimestampTz(_) = a.value(at) { add_in_zone(t, by, a.env.zone())? } else { add_interval(t, by)? })
}

/// `date_add` and `date_subtract`, whose last argument may be a zone.
fn add_to_date(a: &Args, by: Interval) -> Result<Value> {
    let t = a.int(0)?;
    stamp(a, if a.len() > 2 { add_in_zone(t, by, &named_zone(a, 2, t)?)? } else { add_in_zone(t, by, a.env.zone())? })
}

fn named_zone(a: &Args, at: usize, moment: i64) -> Result<Zone> {
    at_time_zone(a.text(at)?, a.env.zone(), moment)
}

/// The result if one of the moments is infinite.
fn infinite_difference(x: i64, y: i64) -> Option<Result<Value>> {
    match (is_infinite(x), is_infinite(y)) {
        (false, false) => None,
        (true, true) if x == y => Some(Err(DovetailError::sql("22008", "interval out of range"))),
        (true, _) => Some(interval(Interval::infinite(x < 0))),
        _ => Some(interval(Interval::infinite(y > 0))),
    }
}

fn difference(a: &Args) -> Result<Value> {
    let (x, y) = (a.int(0)?, a.int(1)?);
    if let Some(result) = infinite_difference(x, y) {
        return result;
    }
    let micros = x.checked_sub(y).ok_or_else(|| DovetailError::sql("22008", "interval out of range"))?;
    interval(Interval::new(0, (micros / MICROS_PER_DAY) as i32, micros % MICROS_PER_DAY))
}

fn time_plus(a: &Args, time: usize, by: Interval) -> Result<Value> {
    Ok(Value::Time((a.int(time)? as i128 + by.micros as i128).rem_euclid(MICROS_PER_DAY as i128) as i64))
}

struct Parts {
    year: i64,
    month: i64,
    day: i64,
    time: i64,
}

fn parts(micros: i64) -> Parts {
    let (year, month, day) = ymd_from_days(micros.div_euclid(MICROS_PER_DAY) as i32);
    Parts { year, month: month as i64, day: day as i64, time: micros.rem_euclid(MICROS_PER_DAY) }
}

fn unknown_unit(unit: &str, ty: &SqlType) -> DovetailError {
    DovetailError::sql("22023", format!("unit \"{unit}\" not recognized for type {ty}"))
}

fn unsupported_unit(unit: &str, ty: &SqlType) -> DovetailError {
    DovetailError::sql("0A000", format!("unit \"{unit}\" not supported for type {ty}"))
}

/// The usual name of a unit, which may be written in the plural or shortened.
fn unit_name(unit: &str) -> &'static str {
    match unit.to_ascii_lowercase().as_str() {
        "microseconds" | "microsecond" | "us" | "usec" | "usecs" => "microseconds",
        "milliseconds" | "millisecond" | "ms" | "msec" | "msecs" => "milliseconds",
        "second" | "seconds" | "sec" | "secs" | "s" => "second",
        "minute" | "minutes" | "min" | "mins" | "m" => "minute",
        "hour" | "hours" | "hr" | "hrs" | "h" => "hour",
        "day" | "days" | "d" => "day",
        "week" | "weeks" | "w" => "week",
        "month" | "months" | "mon" | "mons" => "month",
        "quarter" | "qtr" => "quarter",
        "year" | "years" | "yr" | "yrs" | "y" => "year",
        "decade" | "decades" | "dec" | "decs" => "decade",
        "century" | "centuries" | "cent" | "c" => "century",
        "millennium" | "millennia" | "mil" | "mils" => "millennium",
        "dow" => "dow",
        "isodow" => "isodow",
        "doy" => "doy",
        "isoyear" => "isoyear",
        "epoch" => "epoch",
        "julian" => "julian",
        "timezone" => "timezone",
        "timezone_hour" => "timezone_hour",
        "timezone_minute" => "timezone_minute",
        _ => "",
    }
}

fn extract(a: &Args) -> Result<Value> {
    let (written, ty) = (a.text(0)?, &a.types[1]);
    let unit = unit_name(written);
    let whole = |n: i64| Decimal::from_i64(n);
    let scaled = |micros: i128, scale: u8| Decimal::new(micros, scale);
    let time_of = |time: i64| match unit {
        "microseconds" => Some(whole(time % (60 * MICROS_PER_SECOND))),
        "milliseconds" => Some(scaled((time % (60 * MICROS_PER_SECOND)) as i128, 3)),
        "second" => Some(scaled((time % (60 * MICROS_PER_SECOND)) as i128, 6)),
        "minute" => Some(whole(time / MICROS_PER_SECOND / 60 % 60)),
        "hour" => Some(whole(time / MICROS_PER_SECOND / 3600)),
        _ => None,
    };
    let year_of = |year: i64| match unit {
        "year" => Some(if year > 0 { year } else { year - 1 }),
        "decade" => Some(year.div_euclid(10)),
        "century" => Some(if year > 0 { (year + 99) / 100 } else { (year - 1 + 1) / 100 - 1 }),
        "millennium" => Some(if year > 0 { (year + 999) / 1000 } else { year / 1000 - 1 }),
        _ => None,
    };
    if unit.is_empty() {
        return Err(unknown_unit(written, ty));
    }
    let number = match ty {
        SqlType::Interval => {
            let i = a.interval(1)?;
            if !i.is_finite() {
                let grows = matches!(unit, "epoch" | "hour" | "day" | "year" | "decade" | "century" | "millennium");
                return Ok(endless(grows, i.months > 0, a.ret));
            }
            if unit == "epoch" && *a.ret == SqlType::Float8 {
                // In the same order as PostgreSQL, so that the last digit is the same too.
                let days = 86_400.0;
                let sum = i.micros as f64 / 1e6 + 365.25 * days * (i.months / 12) as f64;
                return Ok(Value::Float64(sum + 30.0 * days * (i.months % 12) as f64 + days * i.days as f64));
            }
            let (years, months) = (i.months as i64 / 12, i.months as i64 % 12);
            match unit {
                "epoch" => {
                    // A year has 365.25 days here.
                    let days = years as i128 * 1461 * 6 + (months as i128 * 30 + i.days as i128) * 24;
                    Some(scaled(days * 3600 * MICROS_PER_SECOND as i128 + i.micros as i128, 6))
                }
                "day" => Some(whole(i.days as i64)),
                "week" => Some(whole(i.days as i64 / 7)),
                "month" => Some(whole(months)),
                "quarter" => Some(whole(months / 3 + 1)),
                "year" => Some(whole(years)),
                "decade" => Some(whole(years / 10)),
                "century" => Some(whole(years / 100)),
                "millennium" => Some(whole(years / 1000)),
                _ => time_of(i.micros),
            }
        }
        SqlType::Time(_) => match unit {
            "epoch" => Some(scaled(a.int(1)? as i128, 6)),
            _ => time_of(a.int(1)?),
        },
        _ => {
            let t = micros(a, 1)?;
            if is_infinite(t) {
                let grows = matches!(unit, "epoch" | "year" | "decade" | "century" | "millennium" | "julian" | "isoyear");
                return Ok(endless(grows, t > 0, a.ret));
            }
            // `date_part` takes a date as the start of the day.
            let is_date = matches!(ty, SqlType::Date) && *a.ret != SqlType::Float8;
            let offset = if matches!(ty, SqlType::TimestampTz(_)) { a.env.zone().offset(t) } else { 0 };
            let moment = t;
            let t = t + offset * MICROS_PER_SECOND;
            let p = parts(t);
            let days = t.div_euclid(MICROS_PER_DAY) as i32;
            let weekday = (days as i64 + 4).rem_euclid(7);
            match unit {
                "epoch" if is_date => Some(whole(days as i64 * 86_400)),
                "epoch" => Some(scaled(moment as i128, 6)),
                "day" => Some(whole(p.day)),
                "month" => Some(whole(p.month)),
                "quarter" => Some(whole((p.month - 1) / 3 + 1)),
                "week" => Some(whole(iso_week(days).1)),
                "isoyear" => Some(whole(iso_week(days).0)),
                "dow" => Some(whole(weekday)),
                "isodow" => Some(whole(if weekday == 0 { 7 } else { weekday })),
                "doy" => Some(whole((days - days_from_ymd(p.year, 1, 1)) as i64 + 1)),
                "julian" if is_date || p.time == 0 => Some(whole(days as i64 + 2_440_588)),
                "julian" => {
                    let fraction = Decimal::from_i64(p.time).checked_div(&Decimal::from_i64(MICROS_PER_DAY))?;
                    Some(whole(days as i64 + 2_440_588).checked_add(&fraction)?)
                }
                "timezone" | "timezone_hour" | "timezone_minute" if matches!(ty, SqlType::TimestampTz(_)) => Some(whole(match unit {
                    "timezone" => offset,
                    "timezone_hour" => offset / 3600,
                    _ => offset / 60 % 60,
                })),
                _ if is_date => None,
                _ => time_of(p.time),
            }
            .or_else(|| year_of(p.year).map(whole))
        }
    };
    let number = number.ok_or_else(|| unsupported_unit(written, ty))?;
    Ok(match a.ret {
        SqlType::Float8 => Value::Float64(number.to_f64()),
        _ => Value::Decimal(number),
    })
}

/// A part of an infinite value: infinite too if it grows with it, or unknown.
fn endless(grows: bool, positive: bool, ret: &SqlType) -> Value {
    match (grows, ret) {
        (false, _) => Value::Null,
        (true, SqlType::Float8) => Value::Float64(if positive { f64::INFINITY } else { f64::NEG_INFINITY }),
        (true, _) => Value::Decimal(if positive { Decimal::INFINITY } else { Decimal::NEG_INFINITY }),
    }
}

/// The start of the unit by the clocks of a zone.
fn truncate_in_zone(a: &Args, zone: &Zone) -> Result<Value> {
    let t = a.int(1)?;
    if is_infinite(t) {
        // The unit must be known all the same.
        return stamp(a, truncate(a.text(0)?, t, &a.types[1])?);
    }
    let start = truncate(a.text(0)?, zone.to_local(t), &a.types[1])?;
    // Hours and shorter units do not change the offset.
    let short = matches!(unit_name(a.text(0)?), "microseconds" | "milliseconds" | "second" | "minute" | "hour");
    stamp(a, if short { start - zone.offset(t) * MICROS_PER_SECOND } else { zone.to_utc(start) })
}

fn truncate(unit: &str, t: i64, ty: &SqlType) -> Result<i64> {
    if is_infinite(t) {
        return Ok(t);
    }
    let p = parts(t);
    let first_day = |year: i64, month: i64| days_from_ymd(year, month as u32, 1) as i64 * MICROS_PER_DAY;
    let floor = |size: i64| t - t.rem_euclid(size);
    Ok(match unit_name(unit) {
        "microseconds" => t,
        "milliseconds" => floor(1000),
        "second" => floor(MICROS_PER_SECOND),
        "minute" => floor(60 * MICROS_PER_SECOND),
        "hour" => floor(3600 * MICROS_PER_SECOND),
        "day" => floor(MICROS_PER_DAY),
        "week" => {
            let days = t.div_euclid(MICROS_PER_DAY);
            (days - (days + 3).rem_euclid(7)) * MICROS_PER_DAY
        }
        "month" => first_day(p.year, p.month),
        "quarter" => first_day(p.year, (p.month - 1) / 3 * 3 + 1),
        "year" => first_day(p.year, 1),
        "decade" => first_day(p.year.div_euclid(10) * 10, 1),
        "century" => first_day((p.year - 1).div_euclid(100) * 100 + 1, 1),
        "millennium" => first_day((p.year - 1).div_euclid(1000) * 1000 + 1, 1),
        "" => return Err(unknown_unit(unit, ty)),
        _ => return Err(unsupported_unit(unit, ty)),
    })
}

fn truncate_interval(unit: &str, i: Interval) -> Result<Interval> {
    let months = |size: i32| Interval::new(i.months / size * size, 0, 0);
    let time = |size: i64| Interval::new(i.months, i.days, i.micros / size * size);
    Ok(match unit_name(unit) {
        "microseconds" => i,
        "milliseconds" => time(1000),
        "second" => time(MICROS_PER_SECOND),
        "minute" => time(60 * MICROS_PER_SECOND),
        "hour" => time(3600 * MICROS_PER_SECOND),
        "day" => Interval::new(i.months, i.days, 0),
        "month" => months(1),
        "quarter" => months(3),
        "year" => months(12),
        "decade" => months(120),
        "century" => months(1200),
        "millennium" => months(12_000),
        "" => return Err(unknown_unit(unit, &SqlType::Interval)),
        _ => return Err(unsupported_unit(unit, &SqlType::Interval)),
    })
}

/// The difference in years, months, days and time, as a calendar shows it.
fn age(later: i64, earlier: i64) -> Result<Value> {
    if let Some(result) = infinite_difference(later, earlier) {
        return result;
    }
    let negative = later < earlier;
    let (x, y) = if negative { (parts(earlier), parts(later)) } else { (parts(later), parts(earlier)) };
    let mut time = x.time - y.time;
    let mut days = x.day - y.day;
    let mut months = (x.year - y.year) * 12 + x.month - y.month;
    if time < 0 {
        time += MICROS_PER_DAY;
        days -= 1;
    }
    if days < 0 {
        // The days of the month of the earlier date.
        days += days_in_month(y.year, y.month as u32) as i64;
        months -= 1;
    }
    let age = Interval::new(months as i32, days as i32, time);
    interval(if negative { age.checked_neg()? } else { age })
}

/// The time of the transaction by the clocks of the session.
fn local_now(a: &Args) -> i64 {
    a.env.zone().to_local(a.env.now())
}

/// Two arguments, or midnight of today and one argument, by the clocks of the session.
fn age_of(a: &Args) -> Result<Value> {
    let local = |i: usize| -> Result<i64> {
        let t = a.int(i)?;
        Ok(if is_infinite(t) || !matches!(a.types[i], SqlType::TimestampTz(_)) { t } else { a.env.zone().to_local(t) })
    };
    let now = local_now(a);
    if a.len() > 1 { age(local(0)?, local(1)?) } else { age(now - now.rem_euclid(MICROS_PER_DAY), local(0)?) }
}

/// A moment from its year to its seconds, by the clocks of the zone in the seventh argument.
fn make_timestamptz(a: &Args) -> Result<Value> {
    let shown = make_timestamp(a)?;
    let zone = match a.len() {
        6 => a.env.zone().clone(),
        _ if a.text(6)?.starts_with(|c: char| c.is_ascii_digit()) => {
            let message = format!("invalid input syntax for type numeric time zone: \"{}\"", a.text(6)?);
            return Err(DovetailError::sql("22023", message));
        }
        _ => written_zone(a.text(6)?, a.env.zone(), shown)?,
    };
    stamp(a, check_timestamp(zone.to_utc(shown))?)
}

fn make_date(a: &Args) -> Result<i32> {
    let (year, month, day) = (a.int(0)?, a.int(1)?, a.int(2)?);
    // Negative years are before Christ, there is no year 0.
    let real_year = if year < 0 { year + 1 } else { year };
    let valid = year != 0 && (1..=12).contains(&month) && day >= 1 && day <= days_in_month(real_year, month as u32) as i64;
    if !valid || !(-4713..=5_874_897).contains(&year) {
        return Err(DovetailError::sql("22008", format!("date field value out of range: {year}-{month:02}-{day:02}")));
    }
    Ok(days_from_ymd(real_year, month as u32, day as u32))
}

fn make_time(a: &Args, i: usize) -> Result<i64> {
    let (hour, minute, second) = (a.int(i)?, a.int(i + 1)?, a.float(i + 2)?);
    let valid = (0..24).contains(&hour) && (0..60).contains(&minute) && (0.0..=60.0).contains(&second);
    if !valid && !(hour == 24 && minute == 0 && second == 0.0) {
        return Err(DovetailError::sql("22008", format!("time field value out of range: {hour}:{minute:02}:{second:02}")));
    }
    Ok((hour * 3600 + minute * 60) * MICROS_PER_SECOND + (second * 1e6).round() as i64)
}

fn make_timestamp(a: &Args) -> Result<i64> {
    check_timestamp(make_date(a)? as i64 * MICROS_PER_DAY + make_time(a, 3)?)
}

fn date_bin(a: &Args) -> Result<Value> {
    let (stride, t, origin) = (a.interval(0)?, a.int(1)?, a.int(2)?);
    if is_infinite(t) {
        return stamp(a, t);
    }
    if is_infinite(origin) {
        return Err(DovetailError::sql("22008", "origin out of range"));
    }
    if !stride.is_finite() {
        return Err(DovetailError::sql("22008", "timestamps cannot be binned into infinite intervals"));
    }
    if stride.months != 0 {
        return Err(DovetailError::sql("0A000", "timestamps cannot be binned into intervals containing months or years"));
    }
    let size = stride.days as i64 * MICROS_PER_DAY + stride.micros;
    if size <= 0 {
        return Err(DovetailError::sql("22008", "stride must be greater than zero"));
    }
    let distance = t.checked_sub(origin).ok_or_else(|| DovetailError::sql("22008", "interval out of range"))?;
    stamp(a, check_timestamp(origin + distance.div_euclid(size) * size)?)
}

/// The time of the transaction with this many digits after the seconds.
fn rounded_now(a: &Args) -> Result<i64> {
    let digits = a.int(0)?.clamp(0, 6) as u32;
    let unit = 10i64.pow(6 - digits);
    Ok((a.env.now() + unit / 2).div_euclid(unit) * unit)
}

/// If two periods have a moment in common. The end of a period is not part of it, and a NULL end is
/// unknown.
fn overlaps(a: &Args) -> Result<Value> {
    let end = |i: usize| match (&a.types[i], a.is_null(i), a.is_null(i - 1)) {
        (_, true, _) => Ok(None),
        (SqlType::Interval, _, true) => Ok(None),
        (SqlType::Interval, ..) => match plus_interval(a, i - 1, a.interval(i)?)? {
            Value::Timestamp(t) | Value::TimestampTz(t) => Ok(Some(t)),
            _ => Ok(None),
        },
        _ => a.int(i).map(Some),
    };
    let start = |i: usize| if a.is_null(i) { Ok(None) } else { a.int(i).map(Some) };
    // The earlier end is the start; NULL counts as the later one.
    let ordered = |x: Option<i64>, y: Option<i64>| match (x, y) {
        (Some(x), Some(y)) => Some((x.min(y), Some(x.max(y)))),
        (Some(x), None) | (None, Some(x)) => Some((x, None)),
        _ => None,
    };
    let (Some(first), Some(second)) = (ordered(start(0)?, end(1)?), ordered(start(2)?, end(3)?)) else {
        return Ok(Value::Null);
    };
    let (first, second) = if first.0 <= second.0 { (first, second) } else { (second, first) };
    if first.0 == second.0 {
        // They share their start, unless an end is not known.
        return Ok(if first.1.is_some() && second.1.is_some() { Value::Bool(true) } else { Value::Null });
    }
    Ok(match first.1 {
        Some(end) if second.0 < end => Value::Bool(true),
        Some(_) if second.1.is_some() => Value::Bool(false),
        _ => Value::Null,
    })
}

/// `x AT TIME ZONE zone`: from the time there to the moment, or from the moment to the time there.
fn at_zone(a: &Args) -> Result<Value> {
    let t = a.int(a.len() - 1)?;
    if is_infinite(t) {
        return stamp(a, t);
    }
    let zone = match a.value(0) {
        _ if a.len() == 1 => a.env.zone().clone(),
        Value::Interval(i) if i.months != 0 || i.days != 0 => {
            let message = format!("interval time zone \"{i}\" must not include months or days");
            return Err(DovetailError::sql("22023", message));
        }
        Value::Interval(i) => Zone::fixed(i.micros / MICROS_PER_SECOND),
        _ => named_zone(a, 0, t)?,
    };
    let to_zone = matches!(a.ret, SqlType::Timestamp(_));
    stamp(a, check_timestamp(if to_zone { zone.to_local(t) } else { zone.to_utc(t) })?)
}

fn justify(i: Interval, hours: bool, days: bool) -> Result<Value> {
    if !i.is_finite() {
        return interval(i);
    }
    let (mut months, mut day, mut micros) = (i.months as i64, i.days as i64, i.micros);
    if hours {
        day += micros / MICROS_PER_DAY;
        micros %= MICROS_PER_DAY;
    }
    if days {
        months += day / 30;
        day %= 30;
    }
    // All parts get the same sign.
    if days {
        let rest = if hours { micros } else { 0 };
        if months > 0 && (day < 0 || (day == 0 && rest < 0)) {
            (months, day) = (months - 1, day + 30);
        } else if months < 0 && (day > 0 || (day == 0 && rest > 0)) {
            (months, day) = (months + 1, day - 30);
        }
    }
    if hours {
        if day > 0 && micros < 0 {
            (day, micros) = (day - 1, micros + MICROS_PER_DAY);
        } else if day < 0 && micros > 0 {
            (day, micros) = (day + 1, micros - MICROS_PER_DAY);
        }
    }
    interval(Interval::new(months as i32, day as i32, micros))
}

fn moment_to_char(a: &Args) -> Result<Value> {
    match a.int(0)? {
        t if is_infinite(t) => Ok(Value::Null),
        micros => text(date_to_char(&shown(a, micros, matches!(a.types[0], SqlType::TimestampTz(_))), a.text(1)?)?),
    }
}

/// A moment for `to_char`, by the clocks of the session if it has a time zone.
fn shown(a: &Args, micros: i64, with_zone: bool) -> Moment {
    let clock = with_zone.then(|| a.env.zone().at(micros.div_euclid(MICROS_PER_SECOND)));
    Moment::Timestamp { micros: micros + clock.as_ref().map_or(0, |c| c.offset) * MICROS_PER_SECOND, clock }
}

const STAMPS: &str = "timestamp;timestamptz";

pub const FUNCTIONS: &[Def] = &[
    ("+", "date,int4", "date", |a| date_plus(a, 0, a.int(1)?)),
    ("+", "int4,date", "date", |a| date_plus(a, 1, a.int(0)?)),
    ("-", "date,int4", "date", |a| date_plus(a, 0, -a.int(1)?)),
    ("-", "date,date", "int4", |a| match (a.int(0)? as i32, a.int(1)? as i32) {
        (i32::MAX | i32::MIN, _) | (_, i32::MAX | i32::MIN) => {
            Err(DovetailError::sql("22008", "cannot subtract infinite dates"))
        }
        (x, y) => Ok(Value::Int64(x as i64 - y as i64)),
    }),
    ("+", "date,interval;timestamp,interval;timestamptz,interval", "timestamp;timestamp;timestamptz", |a| {
        plus_interval(a, 0, a.interval(1)?)
    }),
    ("+", "interval,date;interval,timestamp;interval,timestamptz", "timestamp;timestamp;timestamptz", |a| {
        plus_interval(a, 1, a.interval(0)?)
    }),
    ("-", "date,interval;timestamp,interval;timestamptz,interval", "timestamp;timestamp;timestamptz", |a| {
        plus_interval(a, 0, a.interval(1)?.checked_neg()?)
    }),
    ("+", "date,time", "timestamp", |a| stamp(a, check_timestamp(micros(a, 0)?.saturating_add(a.int(1)?))?)),
    ("+", "time,date", "timestamp", |a| stamp(a, check_timestamp(micros(a, 1)?.saturating_add(a.int(0)?))?)),
    ("-", "timestamp,timestamp;timestamptz,timestamptz", "interval", difference),
    ("-", "time,time", "interval", |a| interval(Interval::new(0, 0, a.int(0)? - a.int(1)?))),
    ("+", "time,interval", "time", |a| time_plus(a, 0, a.interval(1)?)),
    ("+", "interval,time", "time", |a| time_plus(a, 1, a.interval(0)?)),
    ("-", "time,interval", "time", |a| time_plus(a, 0, a.interval(1)?.checked_neg()?)),
    ("+", "interval,interval", "interval", |a| interval(a.interval(0)?.checked_add(a.interval(1)?)?)),
    ("-", "interval,interval", "interval", |a| interval(a.interval(0)?.checked_add(a.interval(1)?.checked_neg()?)?)),
    ("-", "interval", "interval", |a| interval(a.interval(0)?.checked_neg()?)),
    ("+", "interval", "interval", |a| interval(a.interval(0)?)),
    ("*", "interval,float8", "interval", |a| interval(a.interval(0)?.checked_mul(a.float(1)?)?)),
    ("*", "float8,interval", "interval", |a| interval(a.interval(1)?.checked_mul(a.float(0)?)?)),
    ("/", "interval,float8", "interval", |a| match a.float(1)? {
        0.0 => Err(division_by_zero()),
        n => interval(a.interval(0)?.checked_mul(1.0 / n)?),
    }),
    ("~now", "", "timestamptz", |a| Ok(Value::TimestampTz(a.env.now()))),
    ("~transaction_timestamp", "", "timestamptz", |a| Ok(Value::TimestampTz(a.env.now()))),
    ("~statement_timestamp", "", "timestamptz", |a| Ok(Value::TimestampTz(a.env.statement_time()))),
    ("!clock_timestamp", "", "timestamptz", |_| Ok(Value::TimestampTz(now_micros()))),
    ("!timeofday", "", "text", |a| {
        text(date_to_char(&shown(a, now_micros(), true), "Dy Mon DD HH24:MI:SS.US YYYY TZ")?)
    }),
    ("~current_date", "", "date", |a| Ok(Value::Date(local_now(a).div_euclid(MICROS_PER_DAY) as i32))),
    ("~localtimestamp", "", "timestamp", |a| Ok(Value::Timestamp(local_now(a)))),
    ("~localtime", "", "time", |a| Ok(Value::Time(local_now(a).rem_euclid(MICROS_PER_DAY)))),
    ("~current_time", "", "time", |a| Ok(Value::Time(local_now(a).rem_euclid(MICROS_PER_DAY)))),
    ("~now", "int4", "timestamptz", |a| Ok(Value::TimestampTz(rounded_now(a)?))),
    ("~localtimestamp", "int4", "timestamp", |a| Ok(Value::Timestamp(a.env.zone().to_local(rounded_now(a)?)))),
    ("~localtime", "int4", "time", |a| Ok(Value::Time(a.env.zone().to_local(rounded_now(a)?).rem_euclid(MICROS_PER_DAY)))),
    ("~current_time", "int4", "time", |a| Ok(Value::Time(a.env.zone().to_local(rounded_now(a)?).rem_euclid(MICROS_PER_DAY)))),
    (
        "?overlaps",
        "timestamp,timestamp,timestamp,timestamp;timestamp,interval,timestamp,interval;timestamp,interval,timestamp,timestamp;\
         timestamp,timestamp,timestamp,interval;timestamptz,timestamptz,timestamptz,timestamptz;\
         timestamptz,interval,timestamptz,interval;timestamptz,interval,timestamptz,timestamptz;\
         timestamptz,timestamptz,timestamptz,interval;time,time,time,time",
        "bool",
        overlaps,
    ),
    ("extract", "text,date;text,time;text,timestamp;text,timestamptz;text,interval", "numeric", extract),
    ("date_part", "text,date;text,time;text,timestamp;text,timestamptz;text,interval", "float8", extract),
    ("date_trunc", "text,timestamp", "timestamp", |a| stamp(a, truncate(a.text(0)?, a.int(1)?, &a.types[1])?)),
    ("~date_trunc", "text,timestamptz", "timestamptz", |a| truncate_in_zone(a, a.env.zone())),
    ("~date_trunc", "text,timestamptz,text", "timestamptz", |a| truncate_in_zone(a, &named_zone(a, 2, a.int(1)?)?)),
    ("date_trunc", "text,interval", "interval", |a| interval(truncate_interval(a.text(0)?, a.interval(1)?)?)),
    ("date_bin", "interval,timestamp,timestamp;interval,timestamptz,timestamptz", STAMPS, date_bin),
    ("age", "timestamp,timestamp;timestamptz,timestamptz", "interval", age_of),
    ("~age", STAMPS, "interval", age_of),
    ("~date_add", "timestamptz,interval;timestamptz,interval,text", "timestamptz", |a| add_to_date(a, a.interval(1)?)),
    ("~date_subtract", "timestamptz,interval;timestamptz,interval,text", "timestamptz", |a| {
        add_to_date(a, a.interval(1)?.checked_neg()?)
    }),
    ("timezone", "text,timestamptz;interval,timestamptz", "timestamp", at_zone),
    ("timezone", "text,timestamp;interval,timestamp", "timestamptz", at_zone),
    ("~timezone", "timestamptz;timestamp", "timestamp;timestamptz", at_zone),
    ("isfinite", "date", "bool", |a| Ok(Value::Bool(!matches!(a.int(0)? as i32, i32::MAX | i32::MIN)))),
    ("isfinite", STAMPS, "bool", |a| Ok(Value::Bool(!is_infinite(a.int(0)?)))),
    ("isfinite", "interval", "bool", |a| Ok(Value::Bool(a.interval(0)?.is_finite()))),
    ("justify_days", "interval", "interval", |a| justify(a.interval(0)?, false, true)),
    ("justify_hours", "interval", "interval", |a| justify(a.interval(0)?, true, false)),
    ("justify_interval", "interval", "interval", |a| justify(a.interval(0)?, true, true)),
    ("make_date", "int4,int4,int4", "date", |a| Ok(Value::Date(make_date(a)?))),
    ("make_time", "int4,int4,float8", "time", |a| Ok(Value::Time(make_time(a, 0)?))),
    ("make_timestamp", "int4,int4,int4,int4,int4,float8", "timestamp", |a| stamp(a, make_timestamp(a)?)),
    (
        "~make_timestamptz",
        "int4,int4,int4,int4,int4,float8;int4,int4,int4,int4,int4,float8,text",
        "timestamptz",
        make_timestamptz,
    ),
    ("make_interval", "int4,int4,int4,int4,int4,int4,float8", "interval", |a| {
        let error = || DovetailError::sql("22008", "interval out of range");
        let months = a.int(0)? * 12 + a.int(1)?;
        let days = a.int(2)? * 7 + a.int(3)?;
        let seconds = (a.int(4)? * 3600 + a.int(5)? * 60) as f64 + a.float(6)?;
        let micros = Some((seconds * 1e6).round()).filter(|m| m.abs() < 9.2e18).ok_or_else(error)?;
        let small = |n: i64| i32::try_from(n).map_err(|_| error());
        interval(Interval::new(small(months)?, small(days)?, micros as i64))
    }),
    ("to_timestamp", "float8", "timestamptz", |a| match a.float(0)? {
        n if n == f64::INFINITY => stamp(a, INFINITY),
        n if n == f64::NEG_INFINITY => stamp(a, NEG_INFINITY),
        n if n.abs() < 9.2e12 => stamp(a, check_timestamp((n * 1e6).round_ties_even() as i64)?),
        n => Err(DovetailError::sql("22008", format!("timestamp out of range: \"{n}\""))),
    }),
    ("~to_timestamp", "text,text", "timestamptz", |a| {
        let session = a.env.zone();
        let (shown, zone) = parse_with_format(a.text(0)?, a.text(1)?, session)?;
        stamp(a, check_timestamp(zone.as_ref().unwrap_or(session).to_utc(shown))?)
    }),
    ("to_date", "text,text", "date", |a| {
        Ok(Value::Date(parse_with_format(a.text(0)?, a.text(1)?, a.env.zone())?.0.div_euclid(MICROS_PER_DAY) as i32))
    }),
    ("to_char", "timestamp,text;timestamptz,text", "text", moment_to_char),
    ("to_char", "interval,text", "text", |a| text(date_to_char(&Moment::Interval(a.interval(0)?), a.text(1)?)?)),
    ("to_char", "int4,text;int8,text", "text", |a| {
        text(number_to_char(Number::Decimal(Decimal::from_i64(a.int(0)?)), a.text(1)?)?)
    }),
    ("to_char", "numeric,text", "text", |a| text(number_to_char(Number::Decimal(a.decimal(0)?.clone()), a.text(1)?)?)),
    ("to_char", "float4,text", "text", |a| text(number_to_char(Number::Float(a.float(0)?, 6), a.text(1)?)?)),
    ("to_char", "float8,text", "text", |a| text(number_to_char(Number::Float(a.float(0)?, 15), a.text(1)?)?)),
    ("to_number", "text,text", "numeric", |a| Ok(Value::Decimal(to_number(a.text(0)?, a.text(1)?)?))),
    ("!pg_sleep", "float8", "void", |a| {
        a.env.sleep(a.float(0)?)?;
        text(String::new())
    }),
];

pub const SETS: &[SetDef] = &[
    ("generate_series", "timestamp,timestamp,interval", "generate_series timestamp", series),
    ("generate_series", "timestamptz,timestamptz,interval", "generate_series timestamptz", series),
    ("generate_series", "timestamptz,timestamptz,interval,text", "generate_series timestamptz", series),
];

fn series(a: &Args, emit: &mut dyn FnMut(Vec<Value>) -> Result<bool>) -> Result<()> {
    let (mut t, end, step) = (a.int(0)?, a.int(1)?, a.interval(2)?);
    let size = step.total_micros();
    if size == 0 {
        return Err(DovetailError::sql("22023", "step size cannot equal zero"));
    }
    if is_infinite(t) || is_infinite(end) {
        return Err(DovetailError::sql("22023", "series bounds must be finite"));
    }
    let with_zone = matches!(a.types[0], SqlType::TimestampTz(_));
    let named = if a.len() > 3 { Some(named_zone(a, 3, t)?) } else { None };
    let zone = named.as_ref().unwrap_or(a.env.zone());
    while if size > 0 { t <= end } else { t >= end } {
        let value = if with_zone { Value::TimestampTz(t) } else { Value::Timestamp(t) };
        if !emit(vec![value])? {
            break;
        }
        t = if with_zone { add_in_zone(t, step, zone)? } else { add_interval(t, step)? };
    }
    Ok(())
}
