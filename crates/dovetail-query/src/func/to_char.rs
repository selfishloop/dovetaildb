//! `to_char`, `to_number`, `to_date` and `to_timestamp` with their format patterns.

use dovetail_common::datetime::{
    check_date, check_timestamp, days_from_ymd, days_in_month, ymd_from_days, MICROS_PER_DAY, MICROS_PER_SECOND,
};
use dovetail_common::timezone::{Clock, Zone};
use dovetail_common::{Decimal, DovetailError, Interval, Result};

// ---------------------------------------------------------------------------------------------
// Numbers
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Num {
    Digit { zero: bool },
    Point,
    Group,
    Sign,
    Minus,
    Plus,
    PlusMinus,
    Currency,
    Shift,
    Ordinal { upper: bool },
    Text(String),
}

#[derive(Debug, Default)]
struct NumFormat {
    parts: Vec<Num>,
    fill: bool,
    angle: bool,
    roman: Option<bool>,
    exponent: bool,
    blank: bool,
}

fn format_error(message: &str) -> DovetailError {
    DovetailError::sql("42601", message)
}

fn parse_number_format(format: &str) -> Result<NumFormat> {
    let mut out = NumFormat::default();
    let mut rest = format;
    while let Some(c) = rest.chars().next() {
        let word = |w: &str| rest.get(..w.len()).is_some_and(|r| r.eq_ignore_ascii_case(w));
        let mut length = c.len_utf8();
        let part = match c {
            '"' => {
                let end = rest[1..].find('"').map_or(rest.len(), |i| i + 1);
                length = (end + 1).min(rest.len());
                Num::Text(rest[1..end].into())
            }
            '9' => Num::Digit { zero: false },
            '0' => Num::Digit { zero: true },
            '.' | 'D' | 'd' => {
                if out.parts.contains(&Num::Point) {
                    return Err(format_error("multiple decimal points"));
                }
                Num::Point
            }
            ',' | 'G' | 'g' => Num::Group,
            'L' | 'l' => Num::Currency,
            'V' | 'v' => Num::Shift,
            _ => {
                let words = ["FM", "PR", "RN", "MI", "PL", "SG", "SP", "TH", "EEEE", "S", "B", "C"];
                let found = words.into_iter().find(|w| word(w));
                length = found.map_or(length, str::len);
                match found {
                    Some("FM") => out.fill = true,
                    Some("PR") => out.angle = true,
                    Some("RN") => out.roman = Some(c == 'R'),
                    Some("EEEE") if !out.blank => out.exponent = true,
                    Some("EEEE") => return Err(format_error("\"EEEE\" is incompatible with other formats")),
                    Some("B") => out.blank = true,
                    _ => {}
                }
                match found {
                    Some("MI") => Num::Minus,
                    Some("PL") => Num::Plus,
                    Some("SG") => Num::PlusMinus,
                    Some("S") => Num::Sign,
                    Some("TH") => Num::Ordinal { upper: c == 'T' },
                    Some(_) => {
                        rest = &rest[length..];
                        continue;
                    }
                    None => Num::Text(c.into()),
                }
            }
        };
        rest = &rest[length..];
        if out.exponent && !matches!(part, Num::Text(_)) {
            return Err(format_error("\"EEEE\" must be the last pattern used"));
        }
        out.parts.push(part);
    }
    let is_sign = |p: &Num| matches!(p, Num::Sign | Num::Minus | Num::Plus | Num::PlusMinus | Num::Shift);
    if out.exponent && (out.fill || out.angle || out.roman.is_some() || out.parts.iter().any(is_sign)) {
        return Err(format_error("\"EEEE\" is incompatible with other formats"));
    }
    Ok(out)
}

fn ordinal(n: &str, upper: bool) -> &'static str {
    let teens = n.len() > 1 && n[n.len() - 2..].starts_with('1');
    let (small, large) = match n.as_bytes().last() {
        Some(b'1') if !teens => ("st", "ST"),
        Some(b'2') if !teens => ("nd", "ND"),
        Some(b'3') if !teens => ("rd", "RD"),
        _ => ("th", "TH"),
    };
    if upper { large } else { small }
}

fn roman(mut n: i64) -> Option<String> {
    if !(1..=3999).contains(&n) {
        return None;
    }
    let mut out = String::new();
    for (value, letters) in [
        (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"), (50, "L"), (40, "XL"), (10, "X"),
        (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
    ] {
        while n >= value {
            out.push_str(letters);
            n -= value;
        }
    }
    Some(out)
}

/// A number to format: a decimal, or a float that need not fit into one.
#[derive(Clone)]
pub enum Number {
    Decimal(Decimal),
    /// With the number of digits that mean something in its type.
    Float(f64, usize),
}

/// The digits of a number without a sign.
struct Digits {
    /// Without zeros at the start, or `Infinity` or `NaN`.
    whole: String,
    /// As many as the format has, or fewer if a float has no more.
    fraction: String,
    /// The length of the whole part as PostgreSQL counts it, where 0 has one digit.
    length: usize,
    /// How many digits the fraction may have.
    after: usize,
    is_finite: bool,
}

impl Number {
    fn is_negative(&self) -> bool {
        match self {
            Number::Decimal(d) => d.is_negative(),
            Number::Float(n, _) => n.is_sign_negative() && !n.is_nan(),
        }
    }

    fn is_finite(&self) -> bool {
        match self {
            Number::Decimal(d) => d.is_finite(),
            Number::Float(n, _) => n.is_finite(),
        }
    }

    fn digits(self, shift: usize, after: usize) -> Result<Digits> {
        let is_finite = self.is_finite();
        let mut after = after;
        let text = match self {
            Number::Decimal(d) if !is_finite => d.abs().to_string(),
            Number::Decimal(d) => {
                let factor = 10i128.checked_pow(shift as u32).ok_or_else(|| format_error("invalid format"))?;
                let d = d.abs().checked_mul(&Decimal::new(factor, 0))?;
                let digits = after as i32;
                if d.scale() > digits { d.rescale(digits)?.to_string() } else { d.to_string() }
            }
            Number::Float(n, most) => {
                let n = n.abs() * 10f64.powi(shift as i32);
                let name = if n.is_nan() { "NaN" } else { "Infinity" };
                let length = if is_finite { format!("{n:.0}").len() } else { name.len() };
                after = after.min(most.saturating_sub(length));
                if is_finite { format!("{n:.after$}") } else { name.into() }
            }
        };
        let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
        let mut fraction = fraction.to_owned();
        while is_finite && fraction.len() < after {
            fraction.push('0');
        }
        let whole = whole.trim_start_matches('0').to_owned();
        Ok(Digits { length: whole.len().max(1), whole, fraction, after, is_finite })
    }
}

pub fn number_to_char(number: Number, format: &str) -> Result<String> {
    let format = parse_number_format(format)?;
    let mut negative = number.is_negative();
    if let Some(upper) = format.roman {
        let n = number.digits(0, 0)?.whole.parse().ok().filter(|_| !negative);
        let text = n.and_then(roman).unwrap_or_else(|| "#".repeat(15));
        let text = if upper { text } else { text.to_lowercase() };
        return Ok(if format.fill { text } else { format!("{text:>15}") });
    }
    if format.exponent {
        return scientific(number, &format, negative);
    }
    // Digits before the point, after the point and after `V`.
    let mut counts = [0usize; 3];
    let mut section = 0;
    let mut first_zero = None;
    for part in &format.parts {
        match part {
            Num::Point => section = 1,
            Num::Shift => section = 2,
            Num::Digit { zero } => {
                if *zero && first_zero.is_none() && section != 1 {
                    first_zero = Some(counts[0] + counts[2]);
                }
                counts[section] += 1;
            }
            _ => {}
        }
    }
    let before = counts[0] + counts[2];
    let after = counts[1];
    let is_decimal = matches!(number, Number::Decimal(_));
    let digits = number.digits(counts[2], after)?;
    // A decimal that is rounded to 0 has no sign, but a float keeps it.
    negative &= !is_decimal || !digits.whole.is_empty() || digits.fraction.contains(|c| c != '0');
    let overflow = digits.length > before;
    let is_finite = digits.is_finite;
    let (whole, fraction) = match overflow {
        true => ("#".repeat(before), "#".repeat(digits.after)),
        false => (digits.whole, digits.fraction),
    };
    // With `FM` zeros at the end are left out, unless the format has a 0 there or behind.
    let mut shown_after = fraction.len();
    if format.fill {
        let mut seen = 0;
        let mut last_zero = 0;
        let point = format.parts.iter().position(|p| *p == Num::Point).unwrap_or(format.parts.len());
        for part in &format.parts[point..] {
            if let Num::Digit { zero } = part {
                seen += 1;
                if *zero {
                    last_zero = seen;
                }
            }
        }
        while shown_after > last_zero && fraction.as_bytes()[shown_after - 1] == b'0' {
            shown_after -= 1;
        }
    }
    // The first position before the point that shows a digit.
    let mut first = before - whole.len();
    if whole.is_empty() && (after == 0 || (format.fill && shown_after == 0)) {
        first = before.saturating_sub(1);
    }
    first = first.min(first_zero.unwrap_or(before));

    let has = |p: &Num| format.parts.contains(p);
    let own_sign = has(&Num::Minus) || has(&Num::PlusMinus);
    let sign_at_end = {
        let sign = format.parts.iter().position(|p| *p == Num::Sign);
        let last_digit = format.parts.iter().rposition(|p| matches!(p, Num::Digit { .. }));
        sign.is_some_and(|s| last_digit.is_some_and(|d| s > d))
    };
    let sign_text = match negative {
        true if format.angle => "<",
        true => "-",
        false if has(&Num::Sign) => "+",
        false if format.fill => "",
        false => " ",
    };
    let mut sign_pending = !own_sign && !sign_at_end;
    let mut out = String::new();
    let (mut position, mut after_position, mut in_fraction) = (0, 0, false);
    for part in &format.parts {
        match part {
            Num::Digit { .. } if in_fraction => {
                if after_position < shown_after {
                    out.push_str(&fraction[after_position..after_position + 1]);
                }
                after_position += 1;
            }
            Num::Digit { .. } => {
                if position < first {
                    if !format.fill {
                        out.push(' ');
                    }
                } else {
                    if std::mem::take(&mut sign_pending) {
                        out.push_str(sign_text);
                    }
                    let digit = (position + whole.len()).checked_sub(before).map(|i| &whole[i..i + 1]);
                    out.push_str(digit.unwrap_or("0"));
                }
                position += 1;
            }
            Num::Point => {
                in_fraction = true;
                if std::mem::take(&mut sign_pending) {
                    out.push_str(sign_text);
                }
                if !fraction.is_empty() || overflow {
                    out.push('.');
                }
            }
            Num::Group if position > first || in_fraction => out.push(','),
            Num::Group if format.fill => {}
            Num::Group => out.push(' '),
            Num::Sign if sign_at_end => out.push(if negative { '-' } else { '+' }),
            Num::Sign | Num::Shift => {}
            Num::Minus if negative => out.push('-'),
            Num::Plus if !negative => out.push('+'),
            Num::PlusMinus => out.push(if negative { '-' } else { '+' }),
            Num::Minus | Num::Plus | Num::Currency => {
                if !format.fill {
                    out.push(' ');
                }
            }
            Num::Ordinal { upper } => {
                if !negative && after == 0 && (!overflow || before == 0) {
                    if !is_finite || before == 0 {
                        let shown = if whole.is_empty() { "." } else { &whole };
                        return Err(DovetailError::sql("22P02", format!("\"{shown}\" is not a number")));
                    }
                    out.push_str(ordinal(if whole.is_empty() { "0" } else { &whole }, *upper));
                }
            }
            Num::Text(text) => out.push_str(text),
        }
    }
    if sign_pending && before + after > 0 {
        out.push_str(sign_text);
    }
    if format.angle {
        match negative {
            true => out.push('>'),
            false if !format.fill => out.push(' '),
            false => {}
        }
    }
    Ok(out)
}

/// The digits of a decimal, `after` of them behind the point, and the power of ten for them. The power is that
/// of the first digit before rounding, so 9.99 becomes 10.0 here, as in PostgreSQL.
fn decimal_power(d: &Decimal, after: usize) -> Result<(String, i32)> {
    let text = d.to_string();
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    let all = format!("{whole}{fraction}");
    let Some(first) = all.find(|c| c != '0') else { return Ok((format!("{:.after$}", 0.0), 0)) };
    let mut kept: Vec<u8> = all.bytes().skip(first).chain(std::iter::repeat(b'0')).take(after + 2).collect();
    if kept.pop() >= Some(b'5') {
        let nines = kept.iter().rev().take_while(|c| **c == b'9').count();
        let at = kept.len() - nines;
        kept[at..].fill(b'0');
        match at.checked_sub(1) {
            Some(i) => kept[i] += 1,
            None => kept.insert(0, b'1'),
        }
    }
    let mut digits: String = kept.into_iter().map(char::from).collect();
    if after > 0 {
        digits.insert(digits.len() - after, '.');
    }
    Ok((digits, whole.len() as i32 - 1 - first as i32))
}

fn scientific(number: Number, format: &NumFormat, negative: bool) -> Result<String> {
    let point = format.parts.iter().position(|p| *p == Num::Point).unwrap_or(format.parts.len());
    let after = format.parts[point..].iter().filter(|p| matches!(p, Num::Digit { .. })).count();
    if !number.is_finite() {
        let before = format.parts[..point].iter().filter(|p| matches!(p, Num::Digit { .. })).count();
        return Ok(format!(" {}.{}", "#".repeat(before), "#".repeat(after + 4)));
    }
    let (digits, exponent) = match number {
        Number::Decimal(d) => decimal_power(&d.abs(), after)?,
        Number::Float(n, _) => {
            let text = format!("{:.after$e}", n.abs());
            let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
            (digits.to_owned(), exponent.parse().unwrap_or(0))
        }
    };
    let plus = " ";
    let exponent_sign = if exponent < 0 { '-' } else { '+' };
    Ok(format!("{}{digits}e{exponent_sign}{:02}", if negative { "-" } else { plus }, exponent.abs()))
}

/// Every digit and the point of the format take one character of the text, whatever it is. This is how
/// PostgreSQL does it, so letters and signs between the digits are skipped.
pub fn to_number(text: &str, format: &str) -> Result<Decimal> {
    let format = parse_number_format(format)?;
    let has = |part: Num| format.parts.contains(&part);
    let (has_point, has_sign) = (has(Num::Point), has(Num::Sign));
    let has_word = has(Num::Minus) || has(Num::Plus);
    let is_digit = |p: &&Num| matches!(p, Num::Digit { .. });
    let whole_places = format.parts.iter().take_while(|p| **p != Num::Point).filter(is_digit).count();
    let places = format.parts.iter().filter(is_digit).count() - whole_places;

    let chars: Vec<char> = text.trim_start().chars().collect();
    let next = |at: usize| chars.get(at).copied();
    let is_data = |c: char| "0123456789.,+-".contains(c);
    let (mut at, mut sign, mut digits, mut decimals) = (0, None, String::new(), None);
    for part in &format.parts {
        match part {
            Num::Digit { .. } | Num::Point => {
                at += (next(at) == Some(' ')) as usize;
                if sign.is_none() && digits.is_empty() && *part != Num::Point {
                    let given = match next(at) {
                        Some(c @ ('-' | '+')) => Some(c),
                        Some('<') if format.angle => Some('-'),
                        _ => None,
                    };
                    at += given.is_some() as usize;
                    sign = given;
                }
                let Some(c) = next(at) else { break };
                let mut is_read = false;
                if c.is_ascii_digit() {
                    if decimals == Some(places) {
                        at += 1;
                        continue;
                    }
                    digits.push(c);
                    decimals = decimals.map(|n| n + 1);
                    is_read = true;
                } else if c == '.' && has_point && decimals.is_none() {
                    digits.push(c);
                    decimals = Some(0);
                    is_read = true;
                } else if let (true, false, None, false, '-' | '+') = (has_word, has_sign, sign, digits.is_empty(), c) {
                    sign = Some(c);
                }
                at += 1;
                if let (true, true, None, Some(c @ ('-' | '+'))) = (has_sign, is_read, sign, next(at)) {
                    sign = Some(c);
                    at += 1;
                }
            }
            Num::Group => at += (next(at) == Some(',')) as usize,
            Num::Minus | Num::Plus | Num::PlusMinus => match next(at) {
                Some('-') if *part != Num::Plus => {
                    sign = Some('-');
                    at += 1;
                }
                Some('+') if *part != Num::Minus => {
                    sign = Some('+');
                    at += 1;
                }
                Some(c) if !is_data(c) => at += 1,
                _ => {}
            },
            Num::Text(text) => at += text.chars().count(),
            Num::Currency | Num::Ordinal { .. } => {
                let most = if *part == Num::Currency { 1 } else { 2 };
                at += chars[at.min(chars.len())..].iter().take(most).take_while(|c| !is_data(**c)).count();
            }
            Num::Sign | Num::Shift => {}
        }
    }
    if !digits.contains(|c: char| c.is_ascii_digit()) {
        return Err(DovetailError::sql("22P02", format!("invalid input syntax for type numeric: \"{text}\"")));
    }
    let whole = digits.split('.').next().unwrap_or("").trim_start_matches('0').len();
    if whole > whole_places && !has(Num::Shift) {
        return Err(DovetailError::sql("22003", "numeric field overflow"));
    }
    let number = Decimal::parse_str(&digits)?;
    Ok(if sign == Some('-') { number.neg() } else { number })
}

// ---------------------------------------------------------------------------------------------
// Dates and times
// ---------------------------------------------------------------------------------------------

pub const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November",
    "December",
];
const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const ROMAN_MONTHS: [&str; 12] = ["I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII"];

/// Patterns in the order in which they are tried, so that long ones come before their beginnings.
const PATTERNS: &[&str] = &[
    "Y,YYY", "YYYY", "YYY", "YY", "Y", "IYYY", "IYY", "IY", "IDDD", "ID", "IW", "I", "MONTH", "MON", "MM", "MI", "MS", "DAY",
    "DY", "DDD", "DD", "D", "J", "Q", "WW", "W", "CC", "HH24", "HH12", "HH", "SSSSS", "SSSS", "SS", "US", "FF1", "FF2",
    "FF3", "FF4", "FF5", "FF6", "A.M.", "P.M.", "AM", "PM", "B.C.", "A.D.", "BC", "AD", "TZH", "TZM", "TZ", "OF", "RM",
];

#[derive(Debug)]
enum Token<'a> {
    /// The pattern in upper case and as written, `FM` before it and `TH` after it.
    Pattern { name: &'static str, written: &'a str, fill: bool, ordinal: Option<bool> },
    Text(String),
}

fn parse_date_format(format: &str) -> Vec<Token<'_>> {
    let mut tokens = vec![];
    let mut rest = format;
    while let Some(c) = rest.chars().next() {
        if c == '"' || c == '\\' {
            let mut text = String::new();
            let mut chars = rest[1..].char_indices();
            let mut end = rest.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    '"' if rest.starts_with('"') => {
                        end = i + 2;
                        break;
                    }
                    '\\' if rest.starts_with('"') => text.extend(chars.next().map(|(_, c)| c)),
                    c => text.push(c),
                }
                if rest.starts_with('\\') {
                    end = i + 1 + c.len_utf8();
                    break;
                }
            }
            tokens.push(Token::Text(text));
            rest = &rest[end..];
            continue;
        }
        let starts = |s: &str, word: &str| s.get(..word.len()).is_some_and(|r| r.eq_ignore_ascii_case(word));
        let mut body = rest;
        let mut fill = false;
        while starts(body, "FM") || starts(body, "TM") || starts(body, "FX") {
            fill |= !starts(body, "FX");
            body = &body[2..];
        }
        match PATTERNS.iter().find(|p| starts(body, p)) {
            Some(name) => {
                let written = &body[..name.len()];
                rest = &body[name.len()..];
                let ordinal = starts(rest, "TH").then(|| rest.starts_with('T'));
                if ordinal.is_some() {
                    rest = &rest[2..];
                }
                tokens.push(Token::Pattern { name, written, fill, ordinal });
            }
            None if body.len() < rest.len() => rest = body,
            None => {
                tokens.push(Token::Text(c.into()));
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    tokens
}

/// Writes a name in the case in which the pattern was written.
fn in_case(name: &str, written: &str) -> String {
    let mut letters = written.chars().filter(|c| c.is_alphabetic());
    match (letters.next().is_some_and(char::is_uppercase), letters.next().is_some_and(char::is_uppercase)) {
        (true, true) => name.to_uppercase(),
        (true, false) => name.to_owned(),
        _ => name.to_lowercase(),
    }
}

/// Year and week by ISO 8601.
pub fn iso_week(days: i32) -> (i64, i64) {
    let weekday = (days as i64 + 3).rem_euclid(7);
    // The week belongs to the year of its Thursday.
    let thursday = (days as i64 - weekday + 3) as i32;
    let (year, ..) = ymd_from_days(thursday);
    (year, (thursday - days_from_ymd(year, 1, 1)) as i64 / 7 + 1)
}

pub enum Moment {
    /// What the clocks show, and those of which zone if it is known.
    Timestamp { micros: i64, clock: Option<Clock> },
    Interval(Interval),
}

pub fn date_to_char(moment: &Moment, format: &str) -> Result<String> {
    let (year, month, day, time, days) = match moment {
        Moment::Timestamp { micros, .. } => {
            let days = micros.div_euclid(MICROS_PER_DAY) as i32;
            let (year, month, day) = ymd_from_days(days);
            (year, month as i64, day as i64, micros.rem_euclid(MICROS_PER_DAY), days)
        }
        Moment::Interval(i) => ((i.months / 12) as i64, (i.months % 12) as i64, i.days as i64, i.micros, 0),
    };
    let is_interval = matches!(moment, Moment::Interval(_));
    let clock = if let Moment::Timestamp { clock, .. } = moment { clock.as_ref() } else { None };
    let offset = clock.map_or(0, |c| c.offset);
    let seconds = time / MICROS_PER_SECOND;
    let micros = (time % MICROS_PER_SECOND).abs();
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let shown_year = if year <= 0 && !is_interval { 1 - year } else { year };
    let day_of_year = if is_interval { day + month * 30 } else { (days - days_from_ymd(year, 1, 1)) as i64 + 1 };
    let weekday = (days as i64 + 4).rem_euclid(7);
    let (iso_year, week) = if is_interval { (year, 0) } else { iso_week(days) };

    let mut out = String::new();
    for token in parse_date_format(format) {
        let (name, written, fill, ordinal_case) = match token {
            Token::Text(text) => {
                out.push_str(&text);
                continue;
            }
            Token::Pattern { name, written, fill, ordinal } => (name, written, fill, ordinal),
        };
        let date_only = matches!(name, "MONTH" | "MON" | "DAY" | "DY" | "D" | "ID" | "RM" | "TZ" | "TZH" | "TZM" | "OF" | "BC" | "AD" | "B.C." | "A.D.");
        if is_interval && date_only && !(name == "RM" || name == "MON" || name == "MONTH") {
            return Err(DovetailError::sql("22007", "invalid format specification for an interval value"));
        }
        let number = |n: i64, width: usize| match (fill, n < 0) {
            (true, _) => n.to_string(),
            // The sign takes one of the places in an interval.
            (false, true) if is_interval => format!("{n:0width$}"),
            (false, true) => format!("-{:0width$}", -n),
            (false, false) => format!("{n:0width$}"),
        };
        let name_text = |names: &[&str], i: i64, length: usize, width: usize| {
            let full = names.get(i as usize).copied().unwrap_or("");
            let text = in_case(&full[..length.min(full.len())], written);
            if fill || width == 0 { text } else { format!("{text:<width$}") }
        };
        let half_hour = if hour % 12 == 0 { 12 } else { hour % 12 };
        let text = match name {
            "Y,YYY" => format!("{},{:03}", shown_year / 1000, shown_year % 1000),
            "YYYY" => number(shown_year, 4),
            "YYY" => number(shown_year % 1000, 3),
            "YY" => number(shown_year % 100, 2),
            "Y" => number(shown_year % 10, 1),
            "IYYY" => number(iso_year, 4),
            "IYY" => number(iso_year % 1000, 3),
            "IY" => number(iso_year % 100, 2),
            "I" => number(iso_year % 10, 1),
            "MONTH" if month > 0 => name_text(&MONTHS, month - 1, 9, 9),
            "MON" if month > 0 => name_text(&MONTHS, month - 1, 3, 0),
            "MONTH" | "MON" => String::new(),
            "RM" if month > 0 => {
                let text = in_case(ROMAN_MONTHS[month as usize - 1], if written == "rm" { "rm" } else { "RM" });
                if fill { text } else { format!("{text:<4}") }
            }
            "RM" => String::new(),
            "MM" => number(month, 2),
            "DAY" => name_text(&DAYS, weekday, 9, 9),
            "DY" => name_text(&DAYS, weekday, 3, 0),
            "DDD" => number(day_of_year, 3),
            "IDDD" => {
                let monday = days as i64 - (days as i64 + 3).rem_euclid(7) - (week - 1) * 7;
                number(days as i64 - monday + 1, 3)
            }
            "DD" => number(day, 2),
            "D" => number(weekday + 1, 1),
            "ID" => number(if weekday == 0 { 7 } else { weekday }, 1),
            "J" => (days as i64 + 2_440_588).to_string(),
            "Q" => number((month.max(1) - 1) / 3 + 1, 1),
            "WW" => number((day_of_year - 1) / 7 + 1, 2),
            "W" => number((day - 1) / 7 + 1, 1),
            "IW" => number(week, 2),
            "CC" if is_interval => number(year / 100, 2),
            "CC" => number(if year > 0 { (year + 99) / 100 } else { year / 100 - 1 }, 2),
            "HH24" => number(hour, 2),
            "HH" | "HH12" => number(half_hour, 2),
            "MI" => number(minute, 2),
            "SS" => number(second, 2),
            "SSSS" | "SSSSS" => seconds.to_string(),
            "MS" | "FF3" => format!("{:03}", micros / 1000),
            "US" | "FF6" => format!("{micros:06}"),
            "FF1" | "FF2" | "FF4" | "FF5" => format!("{micros:06}")[..name.as_bytes()[2] as usize - 48].to_owned(),
            "AM" | "PM" => in_case(if hour % 24 >= 12 { "PM" } else { "AM" }, if written.starts_with(['A', 'P']) { "AM" } else { "am" }),
            "A.M." | "P.M." => {
                let text = if hour % 24 >= 12 { "P.M." } else { "A.M." };
                if written.starts_with(['A', 'P']) { text.into() } else { text.to_lowercase() }
            }
            "BC" | "AD" | "B.C." | "A.D." => {
                let text = match (year <= 0, name.len() > 2) {
                    (true, true) => "B.C.",
                    (true, false) => "BC",
                    (false, true) => "A.D.",
                    (false, false) => "AD",
                };
                if written.starts_with(['A', 'B']) { text.into() } else { text.to_lowercase() }
            }
            "TZ" => match clock {
                Some(c) if written.starts_with('t') => c.abbreviation.to_lowercase(),
                Some(c) => c.abbreviation.clone(),
                None => String::new(),
            },
            "TZM" => format!("{:02}", offset.abs() / 60 % 60),
            _ => {
                let mut text = format!("{}{:02}", if offset < 0 { '-' } else { '+' }, offset.abs() / 3600);
                if name == "OF" && offset % 3600 != 0 {
                    text.push_str(&format!(":{:02}", offset.abs() / 60 % 60));
                }
                text
            }
        };
        out.push_str(&text);
        if let Some(upper) = ordinal_case {
            out.push_str(ordinal(&text, upper));
        }
    }
    Ok(out)
}

/// Whether a format has parts of a date, of a time, and a time zone.
pub fn format_parts(format: &str) -> (bool, bool, bool) {
    let mut parts = (false, false, false);
    for token in parse_date_format(format) {
        let Token::Pattern { name, .. } = token else { continue };
        match name {
            "TZ" | "TZH" | "TZM" | "OF" => parts.2 = true,
            "HH" | "HH12" | "HH24" | "MI" | "SS" | "MS" | "US" | "SSSS" | "SSSSS" => parts.1 = true,
            "AM" | "PM" | "A.M." | "P.M." => parts.1 = true,
            _ if name.starts_with("FF") => parts.1 = true,
            _ => parts.0 = true,
        }
    }
    parts
}

/// Reads a text by a format. Gives the date and time as written and the zone, if there is one.
pub fn parse_with_format(text: &str, format: &str, session: &Zone) -> Result<(i64, Option<Zone>)> {
    read_with_format(text, format, session, false)
}

/// With `strict` the text must have all that the format has, and nothing more.
pub fn read_with_format(text: &str, format: &str, session: &Zone, strict: bool) -> Result<(i64, Option<Zone>)> {
    let out_of_range = || DovetailError::sql("22008", format!("date/time field value out of range: \"{text}\""));
    let tokens = parse_date_format(format);
    let (mut year, mut month, mut day, mut day_of_year) = (None, None, None, None);
    let (mut iso_year, mut iso_week_number, mut weekday) = (None, None, None);
    let (mut hour, mut minute, mut second, mut micros) = (0, 0, 0, 0);
    let (mut offset, mut zone) = (None::<i64>, None);
    let (mut afternoon, mut half_day, mut before_christ, mut julian) = (None, false, false, None);
    let mut rest = text.trim_start();
    for (i, token) in tokens.iter().enumerate() {
        let (name, ordinal) = match token {
            Token::Pattern { name, ordinal, .. } => (*name, ordinal),
            Token::Text(separator) => {
                for c in separator.chars() {
                    if c.is_whitespace() {
                        rest = rest.trim_start();
                    } else if c.is_alphanumeric() || rest.starts_with(|r: char| !r.is_alphanumeric() && !(r == '-' || r == '+') || r == c) {
                        // Any character may stand where the format has a separator.
                        let mut chars = rest.chars();
                        chars.next();
                        rest = chars.as_str();
                    }
                }
                continue;
            }
        };
        rest = rest.trim_start();
        if rest.is_empty() {
            if strict {
                return Err(DovetailError::sql("22007", "input string is too short for datetime format"));
            }
            break;
        }
        let word = |options: &[&str], length: usize| {
            let found = options.iter().enumerate().find(|(_, o)| {
                let option = &o[..length.min(o.len())];
                rest.get(..option.len()).is_some_and(|r| r.eq_ignore_ascii_case(option))
            });
            let error = || DovetailError::sql("22007", format!("invalid value \"{rest}\" for \"{name}\""));
            found.map(|(i, o)| (i as i64, length.min(o.len()))).ok_or_else(error)
        };
        let named = match name {
            "MONTH" => Some(word(&MONTHS, 9)?),
            "MON" => Some(word(&MONTHS, 3)?),
            "DAY" => Some(word(&DAYS, 9)?),
            "DY" => Some(word(&DAYS, 3)?),
            "RM" => {
                let mut longest_first: Vec<(usize, &str)> = ROMAN_MONTHS.into_iter().enumerate().collect();
                longest_first.sort_by_key(|(_, m)| std::cmp::Reverse(m.len()));
                let found = longest_first.iter().find(|(_, m)| rest.get(..m.len()).is_some_and(|r| r.eq_ignore_ascii_case(m)));
                Some(found.map(|(i, m)| (*i as i64, m.len())).ok_or_else(out_of_range)?)
            }
            "AM" | "PM" | "A.M." | "P.M." => {
                let options = if name.len() == 2 { ["AM", "PM"] } else { ["A.M.", "P.M."] };
                Some(word(&options, 4)?)
            }
            "BC" | "AD" | "B.C." | "A.D." => {
                let options = if name.len() == 2 { ["AD", "BC"] } else { ["A.D.", "B.C."] };
                Some(word(&options, 4)?)
            }
            _ => None,
        };
        if let Some((index, length)) = named {
            rest = &rest[length..];
            match name {
                "MONTH" | "MON" | "RM" => month = Some(index + 1),
                "DAY" | "DY" => {}
                "BC" | "AD" | "B.C." | "A.D." => before_christ = index == 1,
                _ => afternoon = Some(index == 1),
            }
            continue;
        }
        if name == "TZ" || name == "OF" {
            let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
            zone = Some(dovetail_common::datetime::written_zone(&rest[..end], session, 0)?);
            rest = &rest[end..];
            continue;
        }
        // Digits belong together unless another number follows directly.
        let width = match name {
            "Y,YYY" => 5,
            "HH24" | "HH12" => 2,
            "FF1" | "FF2" | "FF3" | "FF4" | "FF5" | "FF6" => name.as_bytes()[2] as usize - 48,
            "MS" => 3,
            "US" => 6,
            "J" => 7,
            _ => name.len(),
        };
        let adjacent = matches!(tokens.get(i + 1), Some(Token::Pattern { .. })) && ordinal.is_none();
        let fraction = matches!(name, "MS" | "US") || name.starts_with("FF");
        let signed = rest.starts_with(['-', '+']);
        let digits = rest[signed as usize..].bytes().take_while(u8::is_ascii_digit).count();
        // A sign takes one of the places if they are counted.
        let mut length = if adjacent || fraction { digits.min(width - (signed && adjacent && width > 1) as usize) } else { digits };
        if name == "Y,YYY" && rest[length..].starts_with(',') {
            length += 1 + rest[length + 1..].bytes().take_while(u8::is_ascii_digit).take(3).count();
        }
        if length == 0 {
            let shown: String = rest.chars().take(width).collect();
            return Err(DovetailError::sql("22007", format!("invalid value \"{shown}\" for \"{name}\"")));
        }
        let (number, tail) = rest.split_at(signed as usize + length);
        rest = tail;
        let n: i64 = number.replace(',', "").parse().map_err(|_| out_of_range())?;
        if ordinal.is_some() {
            rest = rest.get(2..).unwrap_or("");
        }
        match name {
            "YYYY" | "Y,YYY" => year = Some(n),
            // Two digits mean the years from 1970 to 2069.
            "YYY" | "YY" | "Y" if length <= 3 => {
                year = Some(match n {
                    0..70 => 2000 + n,
                    70..100 => 1900 + n,
                    100..520 => 2000 + n,
                    _ => 1000 + n,
                })
            }
            "YYY" | "YY" | "Y" => year = Some(n),
            "IYYY" | "IYY" | "IY" | "I" => iso_year = Some(if n < 70 && length < 4 { 2000 + n } else { n }),
            "IW" => iso_week_number = Some(n),
            "ID" => weekday = Some(n),
            "MM" => month = Some(n),
            "DD" => day = Some(n),
            "DDD" => day_of_year = Some(n),
            "J" => julian = Some(n - 2_440_588),
            "HH24" => hour = n,
            "HH" | "HH12" => (hour, half_day) = (n, true),
            "MI" => minute = n,
            "SS" => second = n,
            "SSSS" | "SSSSS" => (hour, minute, second) = (n / 3600, n / 60 % 60, n % 60),
            "TZH" => offset = Some(n * 3600),
            "TZM" => offset = offset.map(|hours| hours + if hours < 0 { -n } else { n } * 60),
            _ if fraction => micros = n * 10i64.pow(6 - length as u32),
            _ => {}
        }
    }
    if strict && !rest.trim_start().is_empty() {
        return Err(DovetailError::sql("22007", "trailing characters remain in input string after datetime format"));
    }
    if half_day && !(1..=12).contains(&hour) {
        let message = format!("hour \"{hour}\" is invalid for the 12-hour clock");
        return Err(DovetailError::sql("22007", message));
    }
    if let Some(afternoon) = afternoon {
        hour = hour % 12 + if afternoon { 12 } else { 0 };
    }
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..60).contains(&second) {
        return Err(out_of_range());
    }
    // Without a year it is the one before the year 1, as in PostgreSQL.
    let mut year = year.unwrap_or(0);
    if before_christ && year > 0 {
        year = 1 - year;
    } else if year < 0 {
        year += 1;
    }
    let days = if let Some(days) = julian {
        days
    } else if let (Some(iso_year), Some(week)) = (iso_year, iso_week_number) {
        let january = days_from_ymd(iso_year, 1, 4) as i64;
        january - (january + 3).rem_euclid(7) + (week - 1) * 7 + weekday.unwrap_or(1) - 1
    } else if let Some(n) = day_of_year {
        days_from_ymd(year, 1, 1) as i64 + n - 1
    } else {
        // Zeros count as not given.
        let given = |n: Option<i64>| n.filter(|n| *n != 0).unwrap_or(1);
        let (month, day) = (given(month), given(day));
        if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month as u32) as i64 {
            return Err(out_of_range());
        }
        days_from_ymd(year, month as u32, day as u32) as i64
    };
    let days = check_date(days)? as i64;
    let seconds = hour * 3600 + minute * 60 + second;
    let shown = check_timestamp(days * MICROS_PER_DAY + seconds * MICROS_PER_SECOND + micros)?;
    Ok((shown, offset.map(Zone::fixed).or(zone)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All answers are PostgreSQL's.
    #[test]
    fn numbers() {
        for (n, format, expected) in [
            ("-1234.5", "9999.99", "-1234.50"),
            ("1234.5", "999", " ###"),
            ("0.5", "0.00", " 0.50"),
            ("-5", "S99", " -5"),
            ("5", "99MI", " 5 "),
            ("-5", "99PR", " <5>"),
            ("1234567", "9,999,999", " 1,234,567"),
            ("12", "FM0000", "0012"),
            ("12.3456", "FM99.99", "12.35"),
            ("12", "99.99", " 12.00"),
            ("4", "RN", "             IV"),
            ("4", "FMRN", "IV"),
            ("12.5", "99V9", " 125"),
            ("5", "L99", "   5"),
            ("1", "99th", "  1st"),
            ("0", "99.99", "   .00"),
            ("-0.5", "90.9", " -0.5"),
            ("1234", "9G999", " 1,234"),
            ("1", "\"no\" 9", "no  1"),
            ("1.5", "9.99EEEE", " 1.50e+00"),
            ("5", "FM99.99", "5."),
            ("-5", "FM99MI", "5-"),
            ("5", "PL99", "+  5"),
            ("0.1", "FM9.9", ".1"),
            ("1234.5", "FM9,999.99", "1,234.5"),
            ("12", "9,999", "    12"),
            ("-12", "9,999", "   -12"),
            ("-12", "0,000", "-0,012"),
            ("5", "SG9", "+5"),
            ("-1234567.891", "FM999,999,999.00", "-1,234,567.89"),
            ("0", "9", " 0"),
            ("0", "FM9", "0"),
            ("0.0", "FM99.9", "0."),
            ("100", "FM999.", "100"),
            ("485", "9 9 9", " 4 8 5"),
            ("-485", "999S", "485-"),
        ] {
            let number = Number::Decimal(Decimal::parse_str(n).unwrap());
            assert_eq!(number_to_char(number, format).unwrap(), expected, "{n} as {format}");
        }
        assert_eq!(number_to_char(Number::Float(1e10, 15), "999").unwrap(), " ###");
        assert_eq!(number_to_char(Number::Float(12.5, 15), "99.9").unwrap(), " 12.5");
        for (text, format, expected) in [
            ("12,454.8-", "99G999D9S", "-12454.8"),
            ("-12.5", "99.9", "-12.5"),
            ("$5", "L9", "5"),
            ("1234", "9", "1"),
            ("-0012.10", "S9999.99", "-12.10"),
        ] {
            assert_eq!(to_number(text, format).unwrap().to_string(), expected);
        }
    }

    #[test]
    fn dates() {
        let at = dovetail_common::datetime::parse_timestamp("2026-05-07 14:05:09.123456").unwrap();
        for (format, expected) in [
            ("YYYY YYY YY Y, MON Mon mon MONTH Month| month| FMMonth", "2026 026 26 6, MAY May may MAY       May      | may      | May"),
            ("DAY Day| day DY Dy dy D ID DD DDD J Q W WW IW CC", "THURSDAY  Thursday | thursday  THU Thu thu 5 4 07 127 2461168 2 1 19 19 21"),
            ("HH HH12 HH24 MI SS MS US FF1 FF3 FF6 SSSS", "02 02 14 05 09 123 123456 1 123 123456 50709"),
            ("AM am a.m. P.M.", "PM pm p.m. P.M."),
            ("DDth ddTH FMDDth FMHH24:FMMI \"T\"HH24 RM rm I IY IYYY IDDD Y,YYY", "07th 07TH 7th 14:5 T14 V    v    6 26 2026 130 2,026"),
        ] {
            let moment = Moment::Timestamp { micros: at, clock: None };
            assert_eq!(date_to_char(&moment, format).unwrap(), expected);
        }
        let interval = Moment::Interval(Interval::parse("1 day 25 hours 3 min").unwrap());
        assert_eq!(date_to_char(&interval, "DD HH24:MI").unwrap(), "01 25:03");
        for (text, format, expected) in [
            ("5 May 2026", "DD Mon YYYY", Ok("2026-05-05 00:00:00")),
            ("2026-05-07 14:05:09.25", "YYYY-MM-DD HH24:MI:SS.MS", Ok("2026-05-07 14:05:09.25")),
            ("07/05/26 02:05 PM", "DD/MM/YY HH12:MI AM", Ok("2026-05-07 14:05:00")),
            ("20260507", "YYYYMMDD", Ok("2026-05-07 00:00:00")),
            ("2026 127", "YYYY DDD", Ok("2026-05-07 00:00:00")),
            ("2026-05-07T14", "YYYY-MM-DD\"T\"HH24", Ok("2026-05-07 14:00:00")),
            ("2026-13-01", "YYYY-MM-DD", Err("22008")),
            ("abc", "YYYY-MM-DD", Err("22007")),
        ] {
            let result = parse_with_format(text, format, Zone::utc()).map(|(t, _)| dovetail_common::datetime::format_timestamp(t));
            let result = result.map_err(|e| if let DovetailError::Sql { code, .. } = e { code } else { "" });
            assert_eq!(result, expected.map(str::to_owned), "{text} as {format}");
        }
    }
}
