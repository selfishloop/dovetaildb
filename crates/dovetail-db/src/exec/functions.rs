use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use dovetail_common::{DovetailError, Result, Value};

static PRNG_STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// Fast zero-dependency SplitMix64 PRNG seeded lazily with system time.
pub fn next_random_u64() -> u64 {
    let mut cur = PRNG_STATE.load(Ordering::Relaxed);
    if cur == 0x9E37_79B9_7F4A_7C15 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        let _ = PRNG_STATE.compare_exchange(
            cur,
            cur ^ nanos ^ 0xBF58_476D_1CE4_E5B9,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        cur = PRNG_STATE.load(Ordering::Relaxed);
    }
    let z = PRNG_STATE
        .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::AcqRel)
        .wrapping_add(cur);
    let mut x = z;
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Generates 16 raw bytes of a standards-compliant RFC 4122 UUID v4.
pub fn gen_random_uuid_bytes() -> [u8; 16] {
    let a = next_random_u64();
    let b = next_random_u64();
    let mut bytes = [0u8; 16];
    bytes[0..8].copy_from_slice(&a.to_le_bytes());
    bytes[8..16].copy_from_slice(&b.to_le_bytes());
    bytes[6] = (bytes[6] & 0x0F) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3F) | 0x80; // variant 10
    bytes
}

/// Generates a standards-compliant RFC 4122 UUID v4 string (`xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx`).
pub fn gen_random_uuid() -> String {
    let bytes = gen_random_uuid_bytes();
    dovetail_common::format_uuid(&bytes)
}

/// Current UTC Unix timestamp in seconds.
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ============================================================================
// Howard Hinnant Civil Calendar Conversions (Zero-Dep, Exact Across All Years)
// ============================================================================

/// Converts `(year, month 1..=12, day 1..=31)` to days since `1970-01-01`.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + (doe as i64) - 719468
}

/// Converts days since `1970-01-01` to `(year, month 1..=12, day 1..=31)`.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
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

#[derive(Debug, Clone, Copy)]
pub struct DateTimeParts {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub dow: u32, // 0 = Sunday .. 6 = Saturday (PostgreSQL EXTRACT(DOW))
    pub doy: u32, // 1..=366
}

pub fn unix_secs_to_parts(secs: i64) -> DateTimeParts {
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    // 1970-01-01 was Thursday (4)
    let dow = (days + 4).rem_euclid(7) as u32;
    let jan1 = days_from_civil(year, 1, 1);
    let doy = (days - jan1 + 1) as u32;
    DateTimeParts {
        year,
        month,
        day,
        hour,
        minute,
        second,
        dow,
        doy,
    }
}

pub fn format_iso_timestamp(secs: i64) -> String {
    dovetail_common::format_timestamp_iso(secs)
}

pub fn format_iso_timestamptz(secs: i64) -> String {
    dovetail_common::format_timestamptz_iso(secs)
}

pub fn format_iso_date(secs: i64) -> String {
    let p = unix_secs_to_parts(secs);
    format!("{:04}-{:02}-{:02}", p.year, p.month, p.day)
}

/// Parses ISO-8601 `TIMESTAMP [WITHOUT TIME ZONE]` (`YYYY-MM-DD`, `YYYY-MM-DD HH:MM:SS`, `YYYY-MM-DDTHH:MM:SS+00`).
pub fn parse_timestamp_str(s: &str) -> Result<i64> {
    dovetail_common::parse_timestamp_str(s)
}

/// Parses ISO-8601 `TIMESTAMPTZ` (`TIMESTAMP WITH TIME ZONE`) into UTC Unix epoch seconds.
pub fn parse_timestamptz_str(s: &str) -> Result<i64> {
    dovetail_common::parse_timestamptz_str(s)
}

/// Converts a `Value` (`Timestamp`, `TimestampTz`, `Int64`, or ISO `Text`) to Unix epoch seconds.
pub fn value_to_unix_secs(v: &Value) -> Result<Option<i64>> {
    match v {
        Value::Null => Ok(None),
        Value::Timestamp(t) | Value::TimestampTz(t) | Value::Int64(t) => Ok(Some(*t)),
        Value::Date(d) => Ok(Some((*d as i64) * 86_400)),
        Value::Text(s) => Ok(Some(parse_timestamp_str(s)?)),
        _ => Err(DovetailError::TypeMismatch {
            expected: "TIMESTAMP, DATE, or ISO TEXT".into(),
            actual: format!("{:?}", v.data_type()),
        }),
    }
}

/// Parses PostgreSQL-style interval spec (`'7 days'`, `'2 hours'`, `'1 month 1 day'`, `'1 year'`) into calendar
/// months and seconds.
pub fn parse_interval(spec: &str) -> Result<(i64, i64)> {
    let tokens: Vec<&str> = spec.split_whitespace().collect();
    if tokens.is_empty() || tokens.len() % 2 != 0 {
        return Err(DovetailError::InvalidArgument(format!(
            "Invalid INTERVAL specification '{}'",
            spec
        )));
    }
    let (mut months, mut secs) = (0i64, 0i64);
    for pair in tokens.chunks(2) {
        let amt: i64 = pair[0].parse().map_err(|_| {
            DovetailError::InvalidArgument(format!("Invalid INTERVAL amount '{}'", pair[0]))
        })?;
        let unit = pair[1].to_ascii_lowercase();
        let (total, mult) = match unit.trim_end_matches('s') {
            "second" | "sec" => (&mut secs, 1),
            "minute" | "min" => (&mut secs, 60),
            "hour" | "hr" => (&mut secs, 3600),
            "day" => (&mut secs, 86_400),
            "week" => (&mut secs, 7 * 86_400),
            "month" | "mon" => (&mut months, 1),
            "year" | "yr" => (&mut months, 12),
            other => {
                return Err(DovetailError::InvalidArgument(format!(
                    "Unknown INTERVAL unit '{}'",
                    other
                )));
            }
        };
        *total = total.saturating_add(amt.saturating_mul(mult));
    }
    Ok((months, secs))
}

/// The length of an interval that is not added to a date: a year has 365 days, other months have 30.
pub fn parse_interval_secs(spec: &str) -> Result<i64> {
    let (months, secs) = parse_interval(spec)?;
    let days = (months / 12).saturating_mul(365).saturating_add(months % 12 * 30);
    Ok(days.saturating_mul(86_400).saturating_add(secs))
}

/// Moves a timestamp by calendar months. A day that the month does not have becomes its last day.
pub fn add_months(secs: i64, months: i64) -> Result<i64> {
    let p = unix_secs_to_parts(secs);
    let month = p.year.checked_mul(12).and_then(|m| m.checked_add(p.month as i64 - 1)?.checked_add(months));
    let month = month.filter(|m| m.abs() < 12 * 300_000).ok_or_else(|| {
        DovetailError::InvalidArgument("Timestamp out of range".into())
    })?;
    let first = |m: i64| days_from_civil(m.div_euclid(12), m.rem_euclid(12) as u32 + 1, 1);
    let day = (p.day as i64).min(first(month + 1) - first(month));
    Ok((first(month) + day - 1) * 86_400 + secs.rem_euclid(86_400))
}

/// PostgreSQL `TO_CHAR(ts, format)`. A pattern that is not supported is an error.
pub fn format_timestamp_pattern(secs: i64, format: &str) -> Result<String> {
    const MONTHS: [&str; 12] = [
        "January", "February", "March", "April", "May", "June", "July", "August", "September",
        "October", "November", "December",
    ];
    const DAYS: [&str; 7] =
        ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    // Longer patterns first.
    const PATTERNS: [&str; 34] = [
        "YYYY", "HH24", "HH12", "MONTH", "Month", "month", "SSSS", "DDD", "DAY", "Day", "day", "MON",
        "Mon", "mon", "YY", "MM", "DD", "HH", "MI", "SS", "MS", "US", "DY", "Dy", "dy", "AM", "PM",
        "am", "pm", "D", "Q", "FM", "IYYY", "IW",
    ];
    let p = unix_secs_to_parts(secs);
    let mut out = String::new();
    let mut rest = format;
    let mut unpadded = false;
    while let Some(c) = rest.chars().next() {
        if c == '"' {
            let quoted = &rest[1..];
            let end = quoted.find('"').unwrap_or(quoted.len());
            out.push_str(&quoted[..end]);
            rest = quoted.get(end + 1..).unwrap_or("");
            continue;
        }
        let Some(pattern) = PATTERNS.iter().find(|p| rest.starts_with(**p)) else {
            if c.is_ascii_alphabetic() && c != 'T' {
                return Err(DovetailError::InvalidArgument(format!(
                    "TO_CHAR does not support the format '{}'",
                    format
                )));
            }
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        };
        rest = &rest[pattern.len()..];
        if *pattern == "FM" {
            unpadded = true;
            continue;
        }
        let number = |n: i64, width: usize| {
            if unpadded { n.to_string() } else { format!("{n:0width$}") }
        };
        let name = |name: &str, width: usize| {
            let cased = if pattern.chars().all(|c| c.is_ascii_uppercase()) {
                name.to_ascii_uppercase()
            } else if pattern.chars().all(|c| c.is_ascii_lowercase()) {
                name.to_ascii_lowercase()
            } else {
                name.to_owned()
            };
            if unpadded { cased } else { format!("{cased:<width$}") }
        };
        let hour12 = (p.hour as i64 + 11) % 12 + 1;
        let month = MONTHS[p.month as usize - 1];
        let day = DAYS[p.dow as usize];
        out.push_str(&match *pattern {
            "YYYY" => number(p.year, 4),
            "YY" => number(p.year.rem_euclid(100), 2),
            "MM" => number(p.month as i64, 2),
            "DD" => number(p.day as i64, 2),
            "DDD" => number(p.doy as i64, 3),
            "D" => (p.dow + 1).to_string(),
            "Q" => ((p.month - 1) / 3 + 1).to_string(),
            "HH24" => number(p.hour as i64, 2),
            "HH12" | "HH" => number(hour12, 2),
            "MI" => number(p.minute as i64, 2),
            "SS" => number(p.second as i64, 2),
            "SSSS" => secs.rem_euclid(86_400).to_string(),
            // Timestamps have whole seconds.
            "MS" => "000".into(),
            "US" => "000000".into(),
            "AM" | "PM" => if p.hour < 12 { "AM" } else { "PM" }.into(),
            "am" | "pm" => if p.hour < 12 { "am" } else { "pm" }.into(),
            "MONTH" | "Month" | "month" => name(month, 9),
            "MON" | "Mon" | "mon" => name(&month[..3], 3),
            "DAY" | "Day" | "day" => name(day, 9),
            "DY" | "Dy" | "dy" => name(&day[..3], 3),
            other => {
                return Err(DovetailError::InvalidArgument(format!(
                    "TO_CHAR does not support '{}'",
                    other
                )));
            }
        });
        unpadded = false;
    }
    Ok(out)
}

/// The elements of an array literal such as `{a,"b,c",NULL}`, as text.
pub fn parse_array_elements(literal: &str) -> Result<Vec<Value>> {
    let invalid =
        || DovetailError::InvalidArgument(format!("Malformed array literal '{}'", literal));
    let inner = literal
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(invalid)?;
    let mut items = Vec::new();
    if inner.trim().is_empty() {
        return Ok(items);
    }
    let mut chars = inner.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let mut item = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next().ok_or_else(invalid)? {
                    '"' => break,
                    '\\' => item.push(chars.next().ok_or_else(invalid)?),
                    c => item.push(c),
                }
            }
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            items.push(Value::Text(item));
        } else {
            while let Some(c) = chars.next_if(|c| *c != ',') {
                match c {
                    '{' | '}' | '"' => return Err(invalid()),
                    '\\' => item.push(chars.next().ok_or_else(invalid)?),
                    c => item.push(c),
                }
            }
            let item = item.trim_end();
            if item.is_empty() {
                return Err(invalid());
            }
            items.push(if item.eq_ignore_ascii_case("NULL") {
                Value::Null
            } else {
                Value::Text(item.to_owned())
            });
        }
        match chars.next() {
            None => return Ok(items),
            Some(',') => {}
            Some(_) => return Err(invalid()),
        }
    }
}

/// PostgreSQL `DATE_TRUNC(unit, ts)`: truncates a timestamp to `year`, `month`, `day`, `hour`, `minute`, `second`, or `week`.
pub fn date_trunc_secs(unit: &str, secs: i64) -> Result<i64> {
    let p = unix_secs_to_parts(secs);
    match unit.to_ascii_lowercase().as_str() {
        "year" => Ok(days_from_civil(p.year, 1, 1) * 86_400),
        "month" => Ok(days_from_civil(p.year, p.month, 1) * 86_400),
        "day" => Ok(days_from_civil(p.year, p.month, p.day) * 86_400),
        "week" => {
            // ISO week starts on Monday
            let days = secs.div_euclid(86_400);
            let mon_offset = ((p.dow as i64) + 6) % 7;
            Ok((days - mon_offset) * 86_400)
        }
        "hour" => Ok(days_from_civil(p.year, p.month, p.day) * 86_400 + (p.hour as i64) * 3600),
        "minute" => Ok(
            days_from_civil(p.year, p.month, p.day) * 86_400
                + (p.hour as i64) * 3600
                + (p.minute as i64) * 60,
        ),
        "second" => Ok(secs),
        other => Err(DovetailError::InvalidArgument(format!(
            "Unsupported DATE_TRUNC unit '{}'",
            other
        ))),
    }
}

/// PostgreSQL `EXTRACT(field FROM ts)`.
pub fn extract_field(field: &str, secs: i64) -> Result<i64> {
    let p = unix_secs_to_parts(secs);
    match field.to_ascii_lowercase().as_str() {
        "year" => Ok(p.year),
        "month" => Ok(p.month as i64),
        "day" => Ok(p.day as i64),
        "hour" => Ok(p.hour as i64),
        "minute" => Ok(p.minute as i64),
        "second" => Ok(p.second as i64),
        "dow" => Ok(p.dow as i64),
        "doy" => Ok(p.doy as i64),
        "epoch" => Ok(secs),
        other => Err(DovetailError::InvalidArgument(format!(
            "Unsupported EXTRACT field '{}'",
            other
        ))),
    }
}

// ============================================================================
// Zero-Dependency POSIX / PostgreSQL Regex Engine (`~`, `~*`, `!~`, `!~*`)
// Supports: `.`, `^`, `$`, `*`, `+`, `?`, `|`, `(...)`, `[a-z]`, `[^...]`,
// `\d`, `\w`, `\s`, `\D`, `\W`, `\S`, escaped literals.
// ============================================================================

#[derive(Debug, Clone)]
enum RxAtom {
    Any,
    Lit(char),
    Digit(bool), // true = \d, false = \D
    Word(bool),
    Space(bool),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
        singles: Vec<char>,
    },
    Group(Vec<Vec<RxNode>>), // alternation of branches
}

#[derive(Debug, Clone)]
struct RxNode {
    atom: RxAtom,
    min: usize,
    max: Option<usize>, // None = unbounded
}

struct RxParser {
    chars: Vec<char>,
    pos: usize,
}

impl RxParser {
    fn parse(pat: &str) -> Result<(bool, bool, Vec<Vec<RxNode>>)> {
        let chars: Vec<char> = pat.chars().collect();
        let mut p = Self { chars, pos: 0 };
        let anchored_start = if p.peek() == Some('^') {
            p.pos += 1;
            true
        } else {
            false
        };
        let branches = p.parse_alternation(false)?;
        Ok((anchored_start, false, branches))
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn parse_alternation(&mut self, in_group: bool) -> Result<Vec<Vec<RxNode>>> {
        let mut branches = Vec::new();
        loop {
            branches.push(self.parse_sequence(in_group)?);
            if self.peek() == Some('|') {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(branches)
    }

    fn parse_sequence(&mut self, in_group: bool) -> Result<Vec<RxNode>> {
        let mut nodes = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || (in_group && c == ')') {
                break;
            }
            let atom = match c {
                '.' => {
                    self.pos += 1;
                    RxAtom::Any
                }
                '$' => {
                    self.pos += 1;
                    // Encode end-of-string anchor as `\0` sentinel inside Lit only if unescaped
                    RxAtom::Lit('\u{FFFF}')
                }
                '^' => {
                    self.pos += 1;
                    RxAtom::Lit('\u{FFFE}')
                }
                '\\' => {
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| {
                        DovetailError::InvalidArgument("Trailing backslash in regex".into())
                    })?;
                    self.pos += 1;
                    match esc {
                        'd' => RxAtom::Digit(true),
                        'D' => RxAtom::Digit(false),
                        'w' => RxAtom::Word(true),
                        'W' => RxAtom::Word(false),
                        's' => RxAtom::Space(true),
                        'S' => RxAtom::Space(false),
                        't' => RxAtom::Lit('\t'),
                        'n' => RxAtom::Lit('\n'),
                        'r' => RxAtom::Lit('\r'),
                        other => RxAtom::Lit(other),
                    }
                }
                '[' => {
                    self.pos += 1;
                    let negated = if self.peek() == Some('^') {
                        self.pos += 1;
                        true
                    } else {
                        false
                    };
                    let mut ranges = Vec::new();
                    let mut singles = Vec::new();
                    while let Some(cc) = self.peek() {
                        if cc == ']' {
                            self.pos += 1;
                            break;
                        }
                        let ch = if cc == '\\' {
                            self.pos += 1;
                            let e = self.peek().unwrap_or('\\');
                            self.pos += 1;
                            e
                        } else {
                            self.pos += 1;
                            cc
                        };
                        if self.peek() == Some('-')
                            && self.chars.get(self.pos + 1).copied() != Some(']')
                        {
                            self.pos += 1;
                            if let Some(end_ch) = self.peek() {
                                self.pos += 1;
                                ranges.push((ch, end_ch));
                            }
                        } else {
                            singles.push(ch);
                        }
                    }
                    RxAtom::Class {
                        negated,
                        ranges,
                        singles,
                    }
                }
                '(' => {
                    self.pos += 1;
                    let inner = self.parse_alternation(true)?;
                    if self.peek() == Some(')') {
                        self.pos += 1;
                    }
                    RxAtom::Group(inner)
                }
                other => {
                    self.pos += 1;
                    RxAtom::Lit(other)
                }
            };

            let (min, max) = match self.peek() {
                Some('*') => {
                    self.pos += 1;
                    (0, None)
                }
                Some('+') => {
                    self.pos += 1;
                    (1, None)
                }
                Some('?') => {
                    self.pos += 1;
                    (0, Some(1))
                }
                _ => (1, Some(1)),
            };
            nodes.push(RxNode { atom, min, max });
        }
        Ok(nodes)
    }
}

fn atom_matches_char(atom: &RxAtom, ch: char, ci: bool) -> bool {
    match atom {
        RxAtom::Any => ch != '\n',
        RxAtom::Lit(c) => {
            if ci {
                ch.to_lowercase().eq(c.to_lowercase())
            } else {
                ch == *c
            }
        }
        RxAtom::Digit(pos) => ch.is_ascii_digit() == *pos,
        RxAtom::Word(pos) => (ch.is_alphanumeric() || ch == '_') == *pos,
        RxAtom::Space(pos) => ch.is_whitespace() == *pos,
        RxAtom::Class {
            negated,
            ranges,
            singles,
        } => {
            let cmp_ch = if ci {
                ch.to_lowercase().next().unwrap_or(ch)
            } else {
                ch
            };
            let hit = singles.iter().any(|&s| {
                let cs = if ci {
                    s.to_lowercase().next().unwrap_or(s)
                } else {
                    s
                };
                cs == cmp_ch
            }) || ranges.iter().any(|&(lo, hi)| {
                let clo = if ci {
                    lo.to_lowercase().next().unwrap_or(lo)
                } else {
                    lo
                };
                let chi = if ci {
                    hi.to_lowercase().next().unwrap_or(hi)
                } else {
                    hi
                };
                cmp_ch >= clo && cmp_ch <= chi
            });
            if *negated { !hit } else { hit }
        }
        RxAtom::Group(_) => false,
    }
}

fn match_seq(text: &[char], pos: usize, nodes: &[RxNode], ci: bool, out_ends: &mut Vec<usize>) {
    if nodes.is_empty() {
        out_ends.push(pos);
        return;
    }
    let node = &nodes[0];
    let rest = &nodes[1..];

    // Zero-width anchors
    if matches!(node.atom, RxAtom::Lit('\u{FFFF}')) {
        if pos == text.len() {
            match_seq(text, pos, rest, ci, out_ends);
        }
        return;
    }
    if matches!(node.atom, RxAtom::Lit('\u{FFFE}')) {
        if pos == 0 {
            match_seq(text, pos, rest, ci, out_ends);
        }
        return;
    }

    if let RxAtom::Group(ref branches) = node.atom {
        let mut cur_positions = vec![pos];
        let mut all_valid = Vec::new();
        if node.min == 0 {
            all_valid.push(pos);
        }
        let limit = node.max.unwrap_or(text.len().saturating_sub(pos) + 1);
        for rep in 1..=limit {
            let mut next_positions = Vec::new();
            for &p in &cur_positions {
                for br in branches {
                    let mut ends = Vec::new();
                    match_seq(text, p, br, ci, &mut ends);
                    for e in ends {
                        if !next_positions.contains(&e) && (e > p || rep <= node.min) {
                            next_positions.push(e);
                        }
                    }
                }
            }
            if next_positions.is_empty() {
                break;
            }
            if rep >= node.min {
                for &np in &next_positions {
                    if !all_valid.contains(&np) {
                        all_valid.push(np);
                    }
                }
            }
            cur_positions = next_positions;
        }
        for p in all_valid {
            match_seq(text, p, rest, ci, out_ends);
        }
        return;
    }

    let mut matched = 0usize;
    let max_reps = node.max.unwrap_or(text.len() - pos);
    while matched < max_reps
        && pos + matched < text.len()
        && atom_matches_char(&node.atom, text[pos + matched], ci)
    {
        matched += 1;
    }
    for k in (node.min..=matched).rev() {
        match_seq(text, pos + k, rest, ci, out_ends);
        if !out_ends.is_empty() {
            return;
        }
    }
}

/// Evaluates PostgreSQL regex match (`~` when `case_insensitive = false`, `~*` when `true`).
pub fn regex_match(text: &str, pattern: &str, case_insensitive: bool) -> Result<bool> {
    let (anchored_start, _, branches) = RxParser::parse(pattern)?;
    let chars: Vec<char> = text.chars().collect();
    let max_start = if anchored_start { 0 } else { chars.len() };
    for start in 0..=max_start {
        for br in &branches {
            let mut ends = Vec::new();
            match_seq(&chars, start, br, case_insensitive, &mut ends);
            if !ends.is_empty() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
