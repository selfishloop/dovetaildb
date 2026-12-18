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
    let p = unix_secs_to_parts(secs);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        p.year, p.month, p.day, p.hour, p.minute, p.second
    )
}

pub fn format_iso_date(secs: i64) -> String {
    let p = unix_secs_to_parts(secs);
    format!("{:04}-{:02}-{:02}", p.year, p.month, p.day)
}

/// Parses ISO-8601 date/timestamp (`YYYY-MM-DD`, `YYYY-MM-DD HH:MM:SS`, `YYYY-MM-DDTHH:MM:SSZ`) or unix seconds into UTC seconds.
pub fn parse_timestamp_str(s: &str) -> Result<i64> {
    let trimmed = s.trim();
    if let Ok(n) = trimmed.parse::<i64>() {
        return Ok(n);
    }
    let clean = trimmed.trim_end_matches('Z').trim_end_matches('z');
    let (date_part, time_part) = if let Some(idx) = clean.find(|c| c == 'T' || c == ' ') {
        (&clean[..idx], Some(clean[idx + 1..].trim()))
    } else {
        (clean, None)
    };
    let d_parts: Vec<&str> = date_part.split('-').collect();
    if d_parts.len() != 3 {
        return Err(DovetailError::InvalidArgument(format!(
            "Invalid timestamp string '{}'",
            s
        )));
    }
    let year: i64 = d_parts[0]
        .parse()
        .map_err(|_| DovetailError::InvalidArgument(format!("Invalid year in '{}'", s)))?;
    let month: u32 = d_parts[1]
        .parse()
        .map_err(|_| DovetailError::InvalidArgument(format!("Invalid month in '{}'", s)))?;
    let day: u32 = d_parts[2]
        .parse()
        .map_err(|_| DovetailError::InvalidArgument(format!("Invalid day in '{}'", s)))?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(DovetailError::InvalidArgument(format!(
            "Date out of range in '{}'",
            s
        )));
    }
    let (mut h, mut m, mut sec) = (0i64, 0i64, 0i64);
    if let Some(tp) = time_part {
        let tp_main = tp.split('.').next().unwrap_or(tp);
        let t_parts: Vec<&str> = tp_main.split(':').collect();
        if t_parts.len() >= 2 {
            h = t_parts[0].parse().unwrap_or(0);
            m = t_parts[1].parse().unwrap_or(0);
            if t_parts.len() >= 3 {
                sec = t_parts[2].parse().unwrap_or(0);
            }
        }
    }
    let days = days_from_civil(year, month, day);
    Ok(days * 86_400 + h * 3600 + m * 60 + sec)
}

/// Converts a `Value` (`Timestamp`, `Int64`, or ISO `Text`) to Unix epoch seconds.
pub fn value_to_unix_secs(v: &Value) -> Result<Option<i64>> {
    match v {
        Value::Null => Ok(None),
        Value::Timestamp(t) | Value::Int64(t) => Ok(Some(*t)),
        Value::Date(d) => Ok(Some((*d as i64) * 86_400)),
        Value::Text(s) => Ok(Some(parse_timestamp_str(s)?)),
        _ => Err(DovetailError::TypeMismatch {
            expected: "TIMESTAMP, DATE, or ISO TEXT".into(),
            actual: format!("{:?}", v.data_type()),
        }),
    }
}

/// Parses PostgreSQL-style interval spec (`'7 days'`, `'2 hours'`, `'30 minutes'`, `'1 week'`, `'1 month'`, `'1 year'`) into seconds.
pub fn parse_interval_secs(spec: &str) -> Result<i64> {
    let tokens: Vec<&str> = spec.split_whitespace().collect();
    if tokens.is_empty() || tokens.len() % 2 != 0 {
        return Err(DovetailError::InvalidArgument(format!(
            "Invalid INTERVAL specification '{}'",
            spec
        )));
    }
    let mut total = 0i64;
    let mut i = 0;
    while i < tokens.len() {
        let amt: i64 = tokens[i].parse().map_err(|_| {
            DovetailError::InvalidArgument(format!("Invalid INTERVAL amount '{}'", tokens[i]))
        })?;
        let unit = tokens[i + 1].to_ascii_lowercase();
        let mult: i64 = match unit.trim_end_matches('s') {
            "second" | "sec" => 1,
            "minute" | "min" => 60,
            "hour" | "hr" => 3600,
            "day" => 86_400,
            "week" => 7 * 86_400,
            "month" | "mon" => 30 * 86_400,
            "year" | "yr" => 365 * 86_400,
            other => {
                return Err(DovetailError::InvalidArgument(format!(
                    "Unknown INTERVAL unit '{}'",
                    other
                )));
            }
        };
        total = total.saturating_add(amt.saturating_mul(mult));
        i += 2;
    }
    Ok(total)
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
