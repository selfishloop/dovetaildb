//! Dates, times and intervals as PostgreSQL reads and writes them (`DateStyle` ISO, MDY).

use std::cmp::Ordering;
use std::fmt::{self, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{DovetailError, Result};
use crate::timezone::{self, Zone};

pub const MICROS_PER_SECOND: i64 = 1_000_000;
pub const MICROS_PER_DAY: i64 = 86_400 * MICROS_PER_SECOND;

/// From 4714-11-24 BC as in PostgreSQL to the year 294247, the last one that fits; PostgreSQL has 30 more.
const TIMESTAMP_RANGE: std::ops::Range<i64> = -210_866_803_200 * MICROS_PER_SECOND..INFINITY;
/// 4714-11-24 BC and 5874898-01-01.
const DATE_RANGE: std::ops::Range<i64> = -2_440_588..2_145_042_541;

/// The values of `infinity` and `-infinity`.
pub const INFINITY: i64 = i64::MAX;
pub const NEG_INFINITY: i64 = i64::MIN;

/// A length of time. Months and days are kept apart, as they do not have a fixed length.
#[derive(Debug, Clone, Copy, Default)]
pub struct Interval {
    pub months: i32,
    pub days: i32,
    pub micros: i64,
}

fn out_of_range(what: &str) -> DovetailError {
    DovetailError::sql("22008", format!("{what} out of range"))
}

impl Interval {
    pub const fn new(months: i32, days: i32, micros: i64) -> Self {
        Interval { months, days, micros }
    }

    /// Longer than every other interval.
    pub const INFINITY: Interval = Interval::new(i32::MAX, i32::MAX, i64::MAX);
    pub const NEG_INFINITY: Interval = Interval::new(i32::MIN, i32::MIN, i64::MIN);

    pub fn is_finite(self) -> bool {
        let same = |other: Interval| (self.months, self.days, self.micros) == (other.months, other.days, other.micros);
        !same(Self::INFINITY) && !same(Self::NEG_INFINITY)
    }

    /// The infinite interval with the sign of a number.
    pub fn infinite(negative: bool) -> Interval {
        if negative { Self::NEG_INFINITY } else { Self::INFINITY }
    }

    /// The length with 30 days per month, by which intervals are compared.
    pub fn total_micros(self) -> i128 {
        (self.months as i128 * 30 + self.days as i128) * MICROS_PER_DAY as i128 + self.micros as i128
    }

    pub fn checked_add(self, other: Interval) -> Result<Interval> {
        match (self.is_finite(), other.is_finite()) {
            (true, true) => {}
            (false, false) if self != other => return Err(out_of_range("interval")),
            (false, _) => return Ok(self),
            _ => return Ok(other),
        }
        let add = || {
            Some(Interval {
                months: self.months.checked_add(other.months)?,
                days: self.days.checked_add(other.days)?,
                micros: self.micros.checked_add(other.micros)?,
            })
        };
        add().ok_or_else(|| out_of_range("interval"))
    }

    pub fn checked_neg(self) -> Result<Interval> {
        if !self.is_finite() {
            return Ok(Self::infinite(self.months > 0));
        }
        let neg = || {
            Some(Interval {
                months: self.months.checked_neg()?,
                days: self.days.checked_neg()?,
                micros: self.micros.checked_neg()?,
            })
        };
        neg().ok_or_else(|| out_of_range("interval"))
    }

    /// Parts of a month become days and parts of a day become hours.
    pub fn checked_mul(self, factor: f64) -> Result<Interval> {
        if !self.is_finite() || !factor.is_finite() {
            let sign = self.total_micros().signum() as f64 * factor;
            // Nothing times infinity and NaN are no lengths.
            return if sign == 0.0 || sign.is_nan() { Err(out_of_range("interval")) } else { Ok(Self::infinite(sign < 0.0)) };
        }
        let round = |x: f64| (x * 1e6).round_ties_even() / 1e6;
        let months = self.months as f64 * factor;
        let days = self.days as f64 * factor;
        let whole_months = months.trunc();
        let month_days = round((months - whole_months) * 30.0);
        let mut seconds = round((days - days.trunc() + month_days - month_days.trunc()) * 86_400.0);
        let mut whole_days = days.trunc() + month_days.trunc();
        if seconds.abs() >= 86_400.0 {
            whole_days += (seconds / 86_400.0).trunc();
            seconds %= 86_400.0;
        }
        let micros = (self.micros as f64 * factor + seconds * 1e6).round_ties_even();
        let fits = |x: f64, max: f64| x.abs() <= max;
        if !fits(whole_months, i32::MAX as f64) || !fits(whole_days, i32::MAX as f64) || !fits(micros, 9.2e18) {
            return Err(out_of_range("interval"));
        }
        Ok(Interval { months: whole_months as i32, days: whole_days as i32, micros: micros as i64 })
    }

    /// 16 bytes, the parts one after the other.
    pub fn to_bytes(self) -> [u8; 16] {
        let mut out = [0; 16];
        out[..8].copy_from_slice(&self.micros.to_le_bytes());
        out[8..12].copy_from_slice(&self.days.to_le_bytes());
        out[12..].copy_from_slice(&self.months.to_le_bytes());
        out
    }

    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Interval {
            micros: i64::from_le_bytes(bytes[..8].try_into().unwrap()),
            days: i32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            months: i32::from_le_bytes(bytes[12..].try_into().unwrap()),
        }
    }

    pub fn parse(s: &str) -> Result<Interval> {
        let invalid = || DovetailError::sql("22007", format!("invalid input syntax for type interval: \"{s}\""));
        let text = s.trim().to_ascii_lowercase();
        match text.as_str() {
            "infinity" | "+infinity" => return Ok(Self::INFINITY),
            "-infinity" => return Ok(Self::NEG_INFINITY),
            _ => {}
        }
        let mut sum = Parts::default();
        if let Some(iso) = text.strip_prefix('p') {
            sum.add_iso(iso).ok_or_else(invalid)?;
        } else {
            sum.add_words(&text).ok_or_else(invalid)?;
        }
        sum.finish().ok_or_else(|| DovetailError::sql("22015", format!("interval field value out of range: \"{s}\"")))
    }
}

/// The sum of the parts of an interval while it is read.
#[derive(Default)]
struct Parts {
    months: f64,
    days: f64,
    micros: f64,
}

impl Parts {
    /// Adds `amount` of a unit. Parts of months become days, parts of days become hours.
    fn add(&mut self, amount: f64, unit: &str) -> Option<()> {
        let months_per_unit = match unit {
            "millennium" | "millennia" | "mil" | "mils" => 12_000.0,
            "century" | "centuries" | "cent" | "c" => 1200.0,
            "decade" | "decades" | "dec" | "decs" => 120.0,
            "year" | "years" | "yr" | "yrs" | "y" => 12.0,
            "month" | "months" | "mon" | "mons" => 1.0,
            _ => 0.0,
        };
        if months_per_unit > 0.0 {
            let months = amount * months_per_unit;
            if months_per_unit > 1.0 {
                self.months += (months * 1e6).round() / 1e6;
                self.months = self.months.round();
            } else {
                self.months += months.trunc();
                self.add_days((months.fract() * 30.0 * 1e9).round() / 1e9);
            }
            return Some(());
        }
        let seconds = match unit {
            "week" | "weeks" | "w" => {
                self.add_days(amount * 7.0);
                return Some(());
            }
            "day" | "days" | "d" => {
                self.add_days(amount);
                return Some(());
            }
            "hour" | "hours" | "hr" | "hrs" | "h" => 3600.0,
            "minute" | "minutes" | "min" | "mins" | "m" => 60.0,
            "second" | "seconds" | "sec" | "secs" | "s" => 1.0,
            "millisecond" | "milliseconds" | "msec" | "msecs" | "ms" | "msecond" | "mseconds" => 1e-3,
            "microsecond" | "microseconds" | "usec" | "usecs" | "us" | "usecond" | "useconds" => 1e-6,
            _ => return None,
        };
        self.micros += (amount * seconds * 1e6).round();
        Some(())
    }

    fn add_days(&mut self, days: f64) {
        self.days += days.trunc();
        self.micros += (days.fract() * MICROS_PER_DAY as f64).round();
    }

    fn finish(self) -> Option<Interval> {
        let fits = |x: f64| x.abs() <= i32::MAX as f64;
        (fits(self.months) && fits(self.days) && self.micros.abs() < 9.2e18).then_some(Interval {
            months: self.months as i32,
            days: self.days as i32,
            micros: self.micros as i64,
        })
    }

    /// `1y2m3dt4h5m6s` after the `P`
    fn add_iso(&mut self, text: &str) -> Option<()> {
        let mut time = false;
        let mut rest = text;
        if rest.is_empty() {
            return None;
        }
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix('t') {
                time = true;
                rest = after;
                continue;
            }
            let end = rest.find(|c: char| c.is_ascii_alphabetic())?;
            let amount: f64 = rest[..end].parse().ok()?;
            let unit = match (&rest[end..=end], time) {
                ("y", false) => "year",
                ("m", false) => "month",
                ("w", false) => "week",
                ("d", false) => "day",
                ("h", true) => "hour",
                ("m", true) => "minute",
                ("s", true) => "second",
                _ => return None,
            };
            self.add(amount, unit)?;
            rest = &rest[end + 1..];
        }
        Some(())
    }

    /// `1 year 2 mons -3 days 04:05:06.7 ago`
    fn add_words(&mut self, text: &str) -> Option<()> {
        let mut words = vec![];
        let mut rest = text;
        while let Some(first) = rest.chars().next() {
            if first.is_whitespace() || first == '@' {
                rest = &rest[first.len_utf8()..];
                continue;
            }
            let letters = first.is_ascii_alphabetic();
            let end = rest.find(|c: char| c.is_whitespace() || c.is_ascii_alphabetic() != letters).unwrap_or(rest.len());
            words.push(&rest[..end]);
            rest = &rest[end..];
        }
        let ago = words.last() == Some(&"ago");
        if ago {
            words.pop();
        }
        if words.is_empty() {
            return None;
        }
        let mut i = 0;
        while i < words.len() {
            let word = words[i];
            let (negative, plain) = match word.strip_prefix('-') {
                Some(plain) => (true, plain),
                None => (false, word.strip_prefix('+').unwrap_or(word)),
            };
            let sign = if negative { -1.0 } else { 1.0 };
            if plain.contains(':') {
                self.micros += sign * parse_clock(plain)? as f64;
                i += 1;
            } else if let Some((years, months)) = plain.split_once('-') {
                self.months += sign * (years.parse::<u32>().ok()? as f64 * 12.0 + months.parse::<u32>().ok()? as f64);
                i += 1;
            } else {
                let amount = sign * plain.parse::<f64>().ok().filter(|_| !plain.starts_with(['i', 'n', '-', '+']))?;
                match words.get(i + 1) {
                    Some(unit) if unit.starts_with(|c: char| c.is_ascii_alphabetic()) => {
                        self.add(amount, unit)?;
                        i += 2;
                    }
                    // `1 04:05` is a day and a time.
                    Some(next) if next.contains(':') => {
                        self.add(amount, "day")?;
                        i += 1;
                    }
                    None => {
                        self.add(amount, "second")?;
                        i += 1;
                    }
                    _ => return None,
                }
            }
        }
        if ago {
            (self.months, self.days, self.micros) = (-self.months, -self.days, -self.micros);
        }
        Some(())
    }
}

/// `hh:mm[:ss[.ffffff]]` of an interval, whose hours have no limit.
fn parse_clock(s: &str) -> Option<i64> {
    let mut parts = s.split(':');
    let hours: i64 = parts.next()?.parse().ok()?;
    let minutes: i64 = parts.next()?.parse().ok().filter(|m| (0..60).contains(m))?;
    let seconds = match parts.next() {
        Some(s) => parse_seconds(s).filter(|s| *s <= 60 * MICROS_PER_SECOND)?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    hours.checked_mul(3_600 * MICROS_PER_SECOND)?.checked_add(minutes * 60 * MICROS_PER_SECOND + seconds)
}

/// `ss[.ffffff]` in microseconds, more digits are rounded.
fn parse_seconds(s: &str) -> Option<i64> {
    let (whole, fraction) = s.split_once('.').unwrap_or((s, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() || whole.len() > 2 || !digits(whole) || !digits(fraction) {
        return None;
    }
    let mut micros = 0;
    for i in 0..6 {
        micros = micros * 10 + fraction.as_bytes().get(i).map_or(0, |b| (b - b'0') as i64);
    }
    micros += (fraction.as_bytes().get(6) >= Some(&b'5')) as i64;
    Some(whole.parse::<i64>().ok()? * MICROS_PER_SECOND + micros)
}

impl PartialEq for Interval {
    fn eq(&self, other: &Self) -> bool {
        self.total_micros() == other.total_micros()
    }
}

impl Eq for Interval {}

impl Ord for Interval {
    fn cmp(&self, other: &Self) -> Ordering {
        self.total_micros().cmp(&other.total_micros())
    }
}

impl PartialOrd for Interval {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::hash::Hash for Interval {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.total_micros().hash(state);
    }
}

impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.is_finite() {
            return f.pad(if self.months > 0 { "infinity" } else { "-infinity" });
        }
        let mut out = String::new();
        let mut negative = false;
        let years = self.months / 12;
        for (amount, unit) in [(years, "year"), (self.months % 12, "mon"), (self.days, "day")] {
            if amount != 0 {
                let space = if out.is_empty() { "" } else { " " };
                let plus = if negative && amount > 0 { "+" } else { "" };
                let plural = if amount == 1 { "" } else { "s" };
                write!(out, "{space}{plus}{amount} {unit}{plural}")?;
                negative = amount < 0;
            }
        }
        if self.micros != 0 || out.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(if self.micros < 0 {
                "-"
            } else if negative {
                "+"
            } else {
                ""
            });
            let micros = self.micros.unsigned_abs();
            let seconds = micros / 1_000_000;
            write!(out, "{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)?;
            push_fraction(&mut out, micros % 1_000_000);
        }
        f.pad(&out)
    }
}

/// Appends microseconds as `.ffffff` without zeros at the end.
fn push_fraction(out: &mut String, micros: u64) {
    if micros != 0 {
        let digits = format!(".{micros:06}");
        out.push_str(digits.trim_end_matches('0'));
    }
}

/// Days since 1970-01-01 of a date in the Gregorian calendar. The year 0 is 1 BC.
pub fn days_from_ymd(year: i64, month: u32, day: u32) -> i32 {
    let y = year - (month <= 2) as i64;
    let era = y.div_euclid(400);
    let year_of_era = y.rem_euclid(400);
    let month = (month as i64 + 9) % 12;
    let day_of_year = (153 * month + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    (era * 146_097 + day_of_era - 719_468) as i32
}

pub fn ymd_from_days(days: i32) -> (i64, u32, u32) {
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (month <= 2) as i64, month as u32, day as u32)
}

pub const fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Microseconds since 1970-01-01 00:00:00 UTC.
pub fn now_micros() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_micros() as i64,
        Err(before) => -(before.duration().as_micros() as i64),
    }
}

pub fn check_timestamp(micros: i64) -> Result<i64> {
    let valid = TIMESTAMP_RANGE.contains(&micros) || micros == INFINITY || micros == NEG_INFINITY;
    valid.then_some(micros).ok_or_else(|| out_of_range("timestamp"))
}

pub fn check_date(days: i64) -> Result<i32> {
    let infinite = days == i32::MAX as i64 || days == i32::MIN as i64;
    (DATE_RANGE.contains(&days) || infinite).then_some(days as i32).ok_or_else(|| out_of_range("date"))
}

pub fn add_interval(micros: i64, interval: Interval) -> Result<i64> {
    let infinite = micros == INFINITY || micros == NEG_INFINITY;
    if !interval.is_finite() {
        let sum = if interval.months > 0 { INFINITY } else { NEG_INFINITY };
        return if infinite && micros != sum { Err(out_of_range("timestamp")) } else { Ok(sum) };
    }
    if infinite {
        return Ok(micros);
    }
    let mut days = micros.div_euclid(MICROS_PER_DAY);
    if interval.months != 0 {
        let (year, month, day) = ymd_from_days(days as i32);
        let months = year * 12 + month as i64 - 1 + interval.months as i64;
        let (year, month) = (months.div_euclid(12), months.rem_euclid(12) as u32 + 1);
        if !(-4714..=294_277).contains(&year) {
            return Err(out_of_range("timestamp"));
        }
        days = days_from_ymd(year, month, day.min(days_in_month(year, month))) as i64;
    }
    (days + interval.days as i64)
        .checked_mul(MICROS_PER_DAY)
        .and_then(|t| t.checked_add(micros.rem_euclid(MICROS_PER_DAY)))
        .and_then(|t| t.checked_add(interval.micros))
        .ok_or_else(|| out_of_range("timestamp"))
        .and_then(check_timestamp)
}

/// Rounds to `digits` after the decimal point of the seconds.
pub fn round_micros(micros: i64, digits: u8) -> i64 {
    let unit = 10i64.pow(6 - digits.min(6) as u32);
    if unit == 1 || micros == INFINITY || micros == NEG_INFINITY {
        return micros;
    }
    let half = if micros < 0 { -unit / 2 } else { unit / 2 };
    micros.saturating_add(half) / unit * unit
}

fn push_date(out: &mut String, days: i32) -> bool {
    let (year, month, day) = ymd_from_days(days);
    let before_christ = year <= 0;
    let year = if before_christ { 1 - year } else { year };
    let _ = write!(out, "{year:04}-{month:02}-{day:02}");
    before_christ
}

pub fn format_date(days: i32) -> String {
    match days {
        i32::MAX => "infinity".into(),
        i32::MIN => "-infinity".into(),
        _ => {
            let mut out = String::with_capacity(10);
            if push_date(&mut out, days) {
                out.push_str(" BC");
            }
            out
        }
    }
}

pub fn format_time(micros: i64) -> String {
    let mut out = String::with_capacity(15);
    push_time(&mut out, micros);
    out
}

fn push_time(out: &mut String, micros: i64) {
    let seconds = micros / MICROS_PER_SECOND;
    let _ = write!(out, "{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60);
    push_fraction(out, (micros % MICROS_PER_SECOND) as u64);
}

fn format_moment(micros: i64, separator: char, zone: &str) -> String {
    match micros {
        INFINITY => "infinity".into(),
        NEG_INFINITY => "-infinity".into(),
        _ => {
            let mut out = String::with_capacity(32);
            let before_christ = push_date(&mut out, micros.div_euclid(MICROS_PER_DAY) as i32);
            out.push(separator);
            push_time(&mut out, micros.rem_euclid(MICROS_PER_DAY));
            out.push_str(zone);
            if before_christ {
                out.push_str(" BC");
            }
            out
        }
    }
}

pub fn format_timestamp(micros: i64) -> String {
    format_moment(micros, ' ', "")
}

/// The clock of the zone at a moment, with its offset from UTC: `+03`, `-03:30`.
pub fn format_timestamptz(micros: i64, zone: &Zone) -> String {
    let offset = zone.offset(micros);
    format_moment(zone.to_local(micros), ' ', &format_offset(offset, false))
}

fn format_offset(seconds: i64, with_minutes: bool) -> String {
    let (sign, size) = (if seconds < 0 { '-' } else { '+' }, seconds.abs());
    let mut out = format!("{sign}{:02}", size / 3600);
    if with_minutes || size % 3600 != 0 {
        let _ = write!(out, ":{:02}", size / 60 % 60);
    }
    if size % 60 != 0 {
        let _ = write!(out, ":{:02}", size % 60);
    }
    out
}

/// `2024-01-31T10:00:00` as in JSON, with `+00:00` for a timestamp with time zone.
pub fn format_timestamp_json(micros: i64, zone: Option<&Zone>) -> String {
    match zone {
        Some(zone) => format_moment(zone.to_local(micros), 'T', &format_offset(zone.offset(micros), true)),
        None => format_moment(micros, 'T', ""),
    }
}

/// What dates are read with: the time zone of the session and the time that `now` means.
#[derive(Debug, Clone, Copy)]
pub struct Local<'a> {
    pub zone: &'a Zone,
    pub now: i64,
}

/// A moment as written: the wall clock and its zone, if it has one.
struct Moment {
    days: i64,
    time: Option<i64>,
    zone: Option<Zone>,
}

enum Parsed {
    Moment(Moment),
    /// Microseconds since 1970 in UTC.
    At(i64),
    Infinity,
    NegInfinity,
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// Whether `word` is one of the names, which may be shortened to three letters.
fn name_index(names: &[&str], full: &[&str], word: &str) -> Option<usize> {
    names.iter().position(|n| word == *n).or_else(|| full.iter().position(|n| word == *n))
}

/// The offset from UTC in seconds, written as `+03`, `-0330` or `+05:30`.
pub fn parse_offset(zone: &str) -> Result<i64> {
    let unknown = || DovetailError::sql("22023", format!("time zone \"{zone}\" not recognized"));
    let text = zone.trim();
    let (sign, rest) = match text.as_bytes().first() {
        Some(b'+') => (1, &text[1..]),
        Some(b'-') => (-1, &text[1..]),
        _ => return Err(unknown()),
    };
    let parts: Vec<&str> = match rest.contains(':') {
        true => rest.split(':').collect(),
        false if rest.is_ascii() && rest.len() > 2 && rest.len() <= 4 => {
            vec![&rest[..rest.len() - 2], &rest[rest.len() - 2..]]
        }
        false => vec![rest],
    };
    let mut seconds = 0;
    for (part, (unit, max)) in parts.iter().zip([(3600, 15), (60, 59), (1, 59)]) {
        let valid = !part.is_empty() && part.len() <= 2 && part.bytes().all(|b| b.is_ascii_digit());
        let value: i64 = if valid { part.parse().unwrap() } else { return Err(unknown()) };
        if value > max {
            return Err(DovetailError::sql("22009", format!("time zone displacement out of range: \"{zone}\"")));
        }
        seconds += value * unit;
    }
    if parts.len() > 3 {
        return Err(unknown());
    }
    Ok(sign * seconds)
}

/// Reads a date with an optional time and zone.
fn parse_moment(s: &str, type_name: &str, local: &Local) -> Result<Parsed> {
    const FULL_MONTHS: [&str; 12] = [
        "january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november",
        "december",
    ];
    const FULL_WEEKDAYS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
    let invalid = || DovetailError::sql("22007", format!("invalid input syntax for type {type_name}: \"{s}\""));
    let range = || DovetailError::sql("22008", format!("date/time field value out of range: \"{s}\""));
    let text = s.trim().to_ascii_lowercase();
    let today = local.zone.to_local(local.now).div_euclid(MICROS_PER_DAY);
    let midnight = |days| Ok(Parsed::Moment(Moment { days, time: Some(0), zone: None }));
    match text.as_str() {
        "infinity" | "+infinity" => return Ok(Parsed::Infinity),
        "-infinity" => return Ok(Parsed::NegInfinity),
        "epoch" => return Ok(Parsed::Moment(Moment { days: 0, time: Some(0), zone: Some(Zone::utc().clone()) })),
        "now" => return Ok(Parsed::At(local.now)),
        "today" => return midnight(today),
        "tomorrow" => return midnight(today + 1),
        "yesterday" => return midnight(today - 1),
        _ => {}
    }

    // Separate the date from the time: `2024-01-31t10:00`, but not the letters of a month.
    let bytes = text.as_bytes();
    let t = (1..bytes.len().saturating_sub(1))
        .find(|&i| bytes[i] == b't' && bytes[i - 1].is_ascii_digit() && bytes[i + 1].is_ascii_digit());
    let mut spaced = text.clone();
    if let Some(t) = t {
        spaced.replace_range(t..=t, " ");
    }

    let mut numbers: Vec<(String, bool)> = vec![];
    let (mut month, mut time, mut zone) = (None, None, None);
    let (mut before_christ, mut pm, mut iso) = (false, None, false);
    for word in spaced.split(|c: char| c.is_whitespace() || c == ',').filter(|w| !w.is_empty()) {
        if word.contains(':') && time.is_none() {
            // The zone may follow directly.
            let end = word.find(|c: char| !c.is_ascii_digit() && c != ':' && c != '.').unwrap_or(word.len());
            let (clock, rest) = word.split_at(end);
            time = Some(clock.to_owned());
            match rest {
                "" => {}
                "am" | "pm" => pm = Some(rest == "pm"),
                written => zone = Some(written.to_owned()),
            }
        } else if word == "am" || word == "pm" {
            pm = Some(word == "pm");
        } else if matches!(word, "bc" | "ad") {
            before_christ = word == "bc";
        } else if let Some(m) = name_index(&MONTHS, &FULL_MONTHS, word) {
            month = Some(m as u32 + 1);
        } else if name_index(&WEEKDAYS, &FULL_WEEKDAYS, word).is_some() {
            // The date says which day of the week it is.
        } else if word.bytes().all(|b| b.is_ascii_digit()) {
            numbers.push((word.to_owned(), false));
        } else if numbers.is_empty() && month.is_none() && word.starts_with(|c: char| c.is_ascii_digit()) {
            let separator = word.chars().find(|c| !c.is_ascii_digit()).unwrap();
            // The zone may follow directly: `2024-01-31+03`, `2024-01-31z`.
            let digits_and = |c: char| c.is_ascii_digit() || c == separator;
            let zone_at = word.find(|c: char| !digits_and(c)).filter(|at| {
                let date = &word[..*at];
                date.matches(separator).count() == 2 && date.ends_with(|c: char| c.is_ascii_digit())
            });
            let word = match zone_at {
                Some(at) => {
                    zone = Some(word[at..].to_owned());
                    &word[..at]
                }
                None => word,
            };
            iso = separator == '-';
            for part in word.split(separator) {
                match name_index(&MONTHS, &FULL_MONTHS, part) {
                    Some(m) => month = Some(m as u32 + 1),
                    None if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) => {
                        numbers.push((part.to_owned(), true));
                    }
                    None => return Err(invalid()),
                }
            }
        } else if zone.is_none() && (time.is_some() || iso) {
            zone = Some(word.to_owned());
        } else {
            return Err(invalid());
        }
    }

    // Which number is the year, the month and the day.
    let number = |i: usize| numbers[i].0.parse::<i64>().map_err(|_| range());
    let long = |i: usize| numbers[i].0.len() >= 3;
    let (year_at, month, day) = match (numbers.len(), month) {
        (1, None) if matches!(numbers[0].0.len(), 6 | 8) => {
            // `20240131` or `240131`
            let digits = numbers[0].0.clone();
            let split = digits.len() - 4;
            let part = |r: std::ops::Range<usize>| digits[r].parse::<i64>().unwrap();
            let (month, day) = (part(split..split + 2), part(split + 2..split + 4));
            numbers = vec![(digits[..split].to_owned(), true)];
            (0, month, day)
        }
        (3, None) if long(0) => (0, number(1)?, number(2)?),
        // `DateStyle` MDY
        (3, None) if !iso || numbers[2].0.len() >= 3 => (2, number(0)?, number(1)?),
        (3, None) => (2, number(0)?, number(1)?),
        (2, Some(month)) if long(0) => (0, month as i64, number(1)?),
        (2, Some(month)) => (1, month as i64, number(0)?),
        _ => return Err(invalid()),
    };
    let year_text = &numbers[year_at].0;
    let mut year = year_text.parse::<i64>().map_err(|_| range())?;
    if year_text.len() <= 2 {
        year += if year < 70 { 2000 } else { 1900 };
    }
    if year == 0 || year > 5_874_897 {
        return Err(range());
    }
    if before_christ {
        year = 1 - year;
    }
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month as u32) as i64 {
        return Err(range());
    }
    let time = match time {
        Some(clock) => Some(parse_day_time(&clock, pm).ok_or_else(invalid)?.ok_or_else(range)?),
        None => None,
    };
    let days = days_from_ymd(year, month as u32, day as u32) as i64;
    let zone = match zone {
        Some(zone) => {
            let shown = days.saturating_mul(MICROS_PER_DAY).saturating_add(time.unwrap_or(0));
            Some(written_zone(&zone, local.zone, shown).map_err(|e| zone_error(e, invalid()))?)
        }
        None => None,
    };
    Ok(Parsed::Moment(Moment { days, time, zone }))
}

/// The zone after a time, which counts to the east if it is a number.
pub fn written_zone(zone: &str, session: &Zone, shown: i64) -> Result<Zone> {
    match zone.starts_with(['+', '-']) {
        true => parse_offset(zone).map(Zone::fixed),
        false => timezone::at_time_zone(zone, session, shown),
    }
}

fn zone_error(error: DovetailError, invalid: DovetailError) -> DovetailError {
    // An unknown word is bad syntax; an offset that is too large is not.
    match &error {
        DovetailError::Sql { code: "22009", .. } => error,
        DovetailError::Sql { message, .. } if message.contains('/') => error,
        _ => invalid,
    }
}

/// `hh:mm[:ss[.ffffff]]` within a day. The outer `None` is bad syntax, the inner one a value out of range.
fn parse_day_time(clock: &str, pm: Option<bool>) -> Option<Option<i64>> {
    let parts: Vec<&str> = clock.split(':').collect();
    let number = |s: &str| (matches!(s.len(), 1 | 2)).then(|| s.parse::<i64>().ok()).flatten();
    let mut hours = number(parts[0])?;
    let minutes = number(parts.get(1)?)?;
    let seconds = match parts.get(2) {
        Some(s) => parse_seconds(s)?,
        None => 0,
    };
    if parts.len() > 3 {
        return None;
    }
    if let Some(pm) = pm {
        if !(1..=12).contains(&hours) {
            return Some(None);
        }
        hours = hours % 12 + if pm { 12 } else { 0 };
    }
    let micros = (hours * 60 + minutes) * 60 * MICROS_PER_SECOND + seconds;
    let valid = minutes < 60 && seconds <= 60 * MICROS_PER_SECOND && micros <= MICROS_PER_DAY;
    Some(valid.then_some(micros))
}

impl Local<'_> {
    pub fn utc() -> Local<'static> {
        Local { zone: Zone::utc(), now: now_micros() }
    }

    /// The wall clock of a timestamp; a time zone is read but ignored.
    pub fn timestamp(&self, s: &str) -> Result<i64> {
        match parse_moment(s, "timestamp", self)? {
            Parsed::At(t) => Ok(self.zone.to_local(t)),
            parsed => Ok(wall_clock(s, parsed)?.0),
        }
    }

    /// The moment in UTC. Without a time zone, the text is in that of the session.
    pub fn timestamptz(&self, s: &str) -> Result<i64> {
        let parsed = parse_moment(s, "timestamp with time zone", self)?;
        if let Parsed::At(t) = parsed {
            return Ok(t);
        }
        match wall_clock(s, parsed)? {
            (t @ (INFINITY | NEG_INFINITY), _) => Ok(t),
            (shown, zone) => check_timestamp(zone.as_ref().unwrap_or(self.zone).to_utc(shown)),
        }
    }

    pub fn date(&self, s: &str) -> Result<i32> {
        match parse_moment(s, "date", self)? {
            Parsed::Infinity => Ok(i32::MAX),
            Parsed::NegInfinity => Ok(i32::MIN),
            Parsed::At(t) => Ok(self.zone.to_local(t).div_euclid(MICROS_PER_DAY) as i32),
            Parsed::Moment(m) => check_date(m.days),
        }
    }

    /// Microseconds since midnight. A date before the time and a zone after it are ignored.
    pub fn time(&self, s: &str) -> Result<i64> {
        let invalid = || DovetailError::sql("22007", format!("invalid input syntax for type time: \"{s}\""));
        let text = s.trim().to_ascii_lowercase();
        if text.contains('-') && !text.starts_with(|c: char| !c.is_ascii_digit()) && text.find('-') < text.find(':') {
            return match parse_moment(s, "time", self)? {
                Parsed::Moment(Moment { time: Some(time), .. }) => Ok(time),
                _ => Err(invalid()),
            };
        }
        if text == "now" {
            return Ok(self.zone.to_local(self.now).rem_euclid(MICROS_PER_DAY));
        }
        if text == "allballs" {
            return Ok(0);
        }
        let end = text.find(|c: char| !c.is_ascii_digit() && c != ':' && c != '.').unwrap_or(text.len());
        let pm = match text[end..].trim() {
            "" => None,
            "am" => Some(false),
            "pm" => Some(true),
            zone => {
                written_zone(zone, self.zone, self.now).map_err(|_| invalid())?;
                None
            }
        };
        let clock = match &text[..end] {
            // `040506`
            digits if !digits.contains(':') && matches!(digits.len(), 4 | 6) && !digits.contains('.') => {
                format!("{}:{}:{}", &digits[..2], &digits[2..4], if digits.len() == 6 { &digits[4..] } else { "00" })
            }
            clock if clock.contains(':') => clock.to_owned(),
            _ => return Err(invalid()),
        };
        let range = || DovetailError::sql("22008", format!("date/time field value out of range: \"{s}\""));
        parse_day_time(&clock, pm).ok_or_else(invalid)?.ok_or_else(range)
    }
}

/// Date and time as written, and the zone.
fn wall_clock(s: &str, parsed: Parsed) -> Result<(i64, Option<Zone>)> {
    match parsed {
        Parsed::Infinity => Ok((INFINITY, None)),
        Parsed::NegInfinity => Ok((NEG_INFINITY, None)),
        Parsed::At(t) => Ok((t, None)),
        Parsed::Moment(m) => {
            let micros = m.days.checked_mul(MICROS_PER_DAY).and_then(|d| d.checked_add(m.time.unwrap_or(0)));
            let valid = micros.filter(|t| TIMESTAMP_RANGE.contains(t));
            Ok((valid.ok_or_else(|| DovetailError::sql("22008", format!("timestamp out of range: \"{s}\"")))?, m.zone))
        }
    }
}

/// [`Local::timestamp`] in UTC.
pub fn parse_timestamp(s: &str) -> Result<i64> {
    Local::utc().timestamp(s)
}

/// [`Local::timestamptz`] in UTC.
pub fn parse_timestamptz(s: &str) -> Result<i64> {
    Local::utc().timestamptz(s)
}

/// [`Local::date`] in UTC.
pub fn parse_date(s: &str) -> Result<i32> {
    Local::utc().date(s)
}

/// [`Local::time`] in UTC.
pub fn parse_time(s: &str) -> Result<i64> {
    Local::utc().time(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_keep_fractions_and_apply_zones() {
        for (input, plain, zoned) in [
            ("2024-01-31 10:20:30.123456", "2024-01-31 10:20:30.123456", "2024-01-31 10:20:30.123456+00"),
            ("2024-01-31T10:20:30.5Z", "2024-01-31 10:20:30.5", "2024-01-31 10:20:30.5+00"),
            ("2024-01-31 01:00+03", "2024-01-31 01:00:00", "2024-01-30 22:00:00+00"),
            ("2024-01-31 01:00:00 -05:30", "2024-01-31 01:00:00", "2024-01-31 06:30:00+00"),
            ("Jan 31 2024 11:00 PM", "2024-01-31 23:00:00", "2024-01-31 23:00:00+00"),
            ("1/31/2024", "2024-01-31 00:00:00", "2024-01-31 00:00:00+00"),
            ("20240131 24:00", "2024-02-01 00:00:00", "2024-02-01 00:00:00+00"),
            ("0044-03-15 BC", "0044-03-15 00:00:00 BC", "0044-03-15 00:00:00+00 BC"),
            ("1969-12-31 23:59:59.9999996", "1970-01-01 00:00:00", "1970-01-01 00:00:00+00"),
            ("-infinity", "-infinity", "-infinity"),
        ] {
            assert_eq!(format_timestamp(parse_timestamp(input).unwrap()), plain, "{input}");
            assert_eq!(format_timestamptz(parse_timestamptz(input).unwrap(), Zone::utc()), zoned, "{input}");
        }
        let zone = Zone::named("Europe/Berlin").unwrap();
        let berlin = Local { zone: &zone, now: 0 };
        for (input, shown) in [
            ("2024-07-01 12:00", "2024-07-01 12:00:00+02"),
            ("2024-01-01 12:00 UTC", "2024-01-01 13:00:00+01"),
            ("2024-07-01 12:00 America/New_York", "2024-07-01 18:00:00+02"),
            ("2024-07-01 12:00:00 EST", "2024-07-01 19:00:00+02"),
            ("now", "1970-01-01 01:00:00+01"),
            ("today", "1970-01-01 00:00:00+01"),
        ] {
            assert_eq!(format_timestamptz(berlin.timestamptz(input).unwrap(), &zone), shown, "{input}");
        }
        for (input, expected) in [
            ("2024-02-30", "22008"),
            ("2024-13-01", "22008"),
            ("2024-01-01 25:00", "22008"),
            ("abc", "22007"),
            ("", "22007"),
            ("2024-01-01 10:00 foo", "22007"),
            ("999999-01-01", "22008"),
            ("99999999999999999999-01-01", "22008"),
        ] {
            let error = parse_timestamp(input).unwrap_err();
            assert!(matches!(error, DovetailError::Sql { code, .. } if code == expected), "{input}: {error:?}");
        }
    }

    #[test]
    fn intervals_are_read_and_written_as_in_postgresql() {
        for (input, expected) in [
            ("1 year 2 months 3 days 04:05:06.7", "1 year 2 mons 3 days 04:05:06.7"),
            ("1.5 days", "1 day 12:00:00"),
            ("1.5 months", "1 mon 15 days"),
            ("1.5 years", "1 year 6 mons"),
            ("P1Y2M3DT4H5M6S", "1 year 2 mons 3 days 04:05:06"),
            ("1-2", "1 year 2 mons"),
            ("3 04:05", "3 days 04:05:00"),
            ("-1 month +2 days", "-1 mons +2 days"),
            ("1 day -2 hours", "1 day -02:00:00"),
            ("-1 day 02:00", "-1 days +02:00:00"),
            ("2 weeks ago", "-14 days"),
            ("90 minutes", "01:30:00"),
            ("100 hours", "100:00:00"),
            ("1500 ms", "00:00:01.5"),
            ("90", "00:01:30"),
            ("0", "00:00:00"),
            ("2h30m", "02:30:00"),
        ] {
            assert_eq!(Interval::parse(input).unwrap().to_string(), expected, "{input}");
        }
        for input in ["", "abc", "1 foo", "1 2 days", "inf days"] {
            assert!(Interval::parse(input).is_err(), "{input}");
        }
        assert_eq!(Interval::parse("1 month").unwrap(), Interval::parse("30 days").unwrap());
        assert_eq!(Interval::parse("1 month").unwrap().checked_mul(0.5).unwrap().to_string(), "15 days");
    }

    #[test]
    fn months_end_on_the_last_day() {
        let add = |t: &str, i: &str| {
            format_timestamp(add_interval(parse_timestamp(t).unwrap(), Interval::parse(i).unwrap()).unwrap())
        };
        assert_eq!(add("2024-01-31", "1 month"), "2024-02-29 00:00:00");
        assert_eq!(add("2024-03-31 05:00", "-1 month"), "2024-02-29 05:00:00");
        assert_eq!(add("2023-12-31", "1 day 1 second"), "2024-01-01 00:00:01");
        assert_eq!(add("0001-01-01", "-1 year"), "0001-01-01 00:00:00 BC");
        assert!(add_interval(parse_timestamp("294246-12-31").unwrap(), Interval::new(0, 11, 0)).is_err());
    }

    #[test]
    fn dates_and_times() {
        for days in [-2_440_588, -719_529, -1, 0, 59, 60, 19_782, 2_145_042_540] {
            assert_eq!(parse_date(&format_date(days)).unwrap(), days);
        }
        assert_eq!(format_time(parse_time("04:05:06.789").unwrap()), "04:05:06.789");
        assert_eq!(format_time(parse_time("4:05 PM").unwrap()), "16:05:00");
        assert_eq!(format_time(parse_time("040506").unwrap()), "04:05:06");
        assert_eq!(format_time(parse_time("24:00").unwrap()), "24:00:00");
        assert!(parse_time("25:00").is_err());
        assert!(parse_time("abc").is_err());
        assert_eq!(round_micros(1_234_567, 3), 1_235_000);
        assert_eq!(round_micros(-1_500_000, 0), -2_000_000);
    }
}
