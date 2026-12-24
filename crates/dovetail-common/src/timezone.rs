//! Time zones by name, from the IANA database that `tools/timezones/generate.py` packs into one
//! file. PostgreSQL reads the same data from the files of the system, which Windows does not have.

use std::fmt;
use std::sync::OnceLock;

use crate::datetime::{days_from_ymd, ymd_from_days, MICROS_PER_SECOND};
use crate::error::{DovetailError, Result};

static DATA: &[u8] = include_bytes!("timezones.bin");

const DAY: i64 = 86_400;

/// The clock of a zone at some moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clock {
    /// Seconds ahead of UTC.
    pub offset: i64,
    pub summer: bool,
    pub abbreviation: String,
}

/// A time zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zone {
    name: String,
    kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    /// Always the same number of seconds ahead of UTC.
    Fixed(i64),
    /// From the database; the number is where its data starts.
    Listed(usize),
    /// Written as a rule: `EST5EDT,M3.2.0,M11.1.0`.
    Rule(Rule),
}

/// Standard time, and the time in summer with its start and end.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    standard: (String, i64),
    summer: Option<((String, i64), Change, Change)>,
}

/// The day and the second of that day when the clock is changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Change {
    day: ChangeDay,
    second: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeDay {
    /// Month, week (5 for the last one) and day of the week.
    Weekday(i64, i64, i64),
    /// The number of a day from 1, where 29 February is not counted.
    Counted(i64),
    /// The number of a day from 0.
    Numbered(i64),
}

fn u16_at(at: usize) -> usize {
    u16::from_le_bytes([DATA[at], DATA[at + 1]]) as usize
}

fn u32_at(at: usize) -> usize {
    u32::from_le_bytes(DATA[at..at + 4].try_into().unwrap()) as usize
}

fn text_at(at: usize, length: usize) -> &'static str {
    std::str::from_utf8(&DATA[at..at + length]).unwrap_or("")
}

/// The names of the zones, sorted by their lower case, with the start of their data.
fn listed() -> &'static [(&'static str, usize)] {
    static NAMES: OnceLock<Vec<(&'static str, usize)>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut at = 2;
        let read = |_| {
            let length = DATA[at] as usize;
            let entry = (text_at(at + 1, length), u32_at(at + 1 + length));
            at += length + 5;
            entry
        };
        (0..u16_at(0)).map(read).collect()
    })
}

/// The names of all zones in the database.
pub fn names() -> impl Iterator<Item = &'static str> {
    listed().iter().map(|(name, _)| *name)
}

fn unknown(name: &str) -> DovetailError {
    DovetailError::sql("22023", format!("time zone \"{name}\" not recognized"))
}

impl Zone {
    pub fn utc() -> &'static Zone {
        static UTC: OnceLock<Zone> = OnceLock::new();
        UTC.get_or_init(|| Zone { name: "UTC".into(), kind: Kind::Fixed(0) })
    }

    /// A zone that is always this many seconds ahead of UTC, named like `<+03>-03`.
    pub fn fixed(seconds: i64) -> Zone {
        let shown = |seconds: i64| {
            let (hours, minutes) = (seconds.abs() / 3600, seconds.abs() / 60 % 60);
            let sign = if seconds < 0 { '-' } else { '+' };
            if minutes == 0 { format!("{sign}{hours:02}") } else { format!("{sign}{hours:02}:{minutes:02}") }
        };
        Zone { name: format!("<{}>{}", shown(seconds), shown(-seconds)), kind: Kind::Fixed(seconds) }
    }

    /// A zone by its full name or as a rule such as `EST5EDT`, whose offsets count to the west.
    pub fn named(name: &str) -> Option<Zone> {
        let lower = name.to_ascii_lowercase();
        if lower == "utc" {
            return Some(Zone::utc().clone());
        }
        let found = listed().binary_search_by(|(n, _)| n.bytes().map(|b| b.to_ascii_lowercase()).cmp(lower.bytes()));
        if let Ok(i) = found {
            let (name, at) = listed()[i];
            return Some(Zone { name: name.into(), kind: Kind::Listed(at) });
        }
        let rule = Rule::parse(name)?;
        let kind = if rule.summer.is_none() { Kind::Fixed(rule.standard.1) } else { Kind::Rule(rule) };
        Some(Zone { name: name.to_ascii_uppercase(), kind })
    }

    /// The zone for a value of the setting `TimeZone`: a name, or hours to the east.
    pub fn setting(value: &str) -> Result<Zone> {
        let value = value.trim();
        if let Some(hours) = value.parse::<f64>().ok().filter(|h| h.abs() <= 168.0) {
            return Ok(Zone::fixed((hours * 3600.0) as i64));
        }
        let invalid = || DovetailError::sql("22023", format!("invalid value for parameter \"TimeZone\": \"{value}\""));
        Zone::named(value).ok_or_else(invalid)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The clock at a moment, in seconds since 1970 in UTC.
    pub fn at(&self, seconds: i64) -> Clock {
        match &self.kind {
            Kind::Fixed(offset) => {
                let shown = self.name.strip_prefix('<').and_then(|n| n.split_once('>')).map(|(shown, _)| shown);
                let letters = || self.name.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
                Clock { offset: *offset, summer: false, abbreviation: shown.unwrap_or_else(letters).into() }
            }
            Kind::Rule(rule) => rule.at(seconds),
            Kind::Listed(at) => Listed::new(*at).at(seconds),
        }
    }

    /// Seconds ahead of UTC at a moment in microseconds.
    pub fn offset(&self, micros: i64) -> i64 {
        match self.kind {
            Kind::Fixed(offset) => offset,
            _ => self.at(micros.div_euclid(MICROS_PER_SECOND)).offset,
        }
    }

    /// What the clocks of the zone show at a moment.
    pub fn to_local(&self, micros: i64) -> i64 {
        micros.saturating_add(self.offset(micros) * MICROS_PER_SECOND)
    }

    /// The moment when the clocks of the zone show this. An hour that is left out is counted from
    /// before the change, one that comes twice means the second time.
    pub fn to_utc(&self, local: i64) -> i64 {
        let day = DAY * MICROS_PER_SECOND;
        let (before, after) = (self.offset(local.saturating_sub(day)), self.offset(local.saturating_add(day)));
        let moment = |offset: i64| local.saturating_sub(offset * MICROS_PER_SECOND);
        let fits = |offset: i64| self.offset(moment(offset)) == offset;
        moment(if before == after || !fits(after) { before } else { after })
    }

    /// The offset that an abbreviation stands for in this zone at about this moment.
    fn abbreviated(&self, abbreviation: &str, seconds: i64) -> Option<i64> {
        let is_named = |clock: &Clock| clock.abbreviation.eq_ignore_ascii_case(abbreviation);
        let now = self.at(seconds);
        if is_named(&now) {
            return Some(now.offset);
        }
        let near = [seconds - 182 * DAY, seconds + 182 * DAY].map(|t| self.at(t));
        if let Some(clock) = near.iter().find(|c| is_named(c)) {
            return Some(clock.offset);
        }
        match &self.kind {
            Kind::Listed(at) => {
                let zone = Listed::new(*at);
                let types: Vec<Clock> = (0..zone.types).map(|i| zone.clock(i)).collect();
                // The last use of the abbreviation counts.
                let used = (0..zone.changes).rev().map(|i| zone.kind(i));
                let clock = used.map(|i| &types[i]).find(|c| is_named(c));
                clock.or_else(|| types.iter().find(|c| is_named(c))).map(|c| c.offset)
            }
            _ => None,
        }
    }
}

impl fmt::Display for Zone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

/// The data of a zone in the file.
struct Listed {
    start: usize,
    changes: usize,
    types: usize,
    rule: usize,
}

impl Listed {
    fn new(start: usize) -> Self {
        Listed { start: start + 4, changes: u16_at(start), types: DATA[start + 2] as usize, rule: DATA[start + 3] as usize }
    }

    fn change(&self, i: usize) -> i64 {
        let at = self.start + i * 8;
        i64::from_le_bytes(DATA[at..at + 8].try_into().unwrap())
    }

    fn kind(&self, i: usize) -> usize {
        DATA[self.start + self.changes * 8 + i] as usize
    }

    /// Where a type starts, or the rule after the last one.
    fn type_start(&self, index: usize) -> usize {
        (0..index).fold(self.start + self.changes * 9, |at, _| at + 6 + DATA[at + 5] as usize)
    }

    fn clock(&self, index: usize) -> Clock {
        let at = self.type_start(index);
        Clock {
            offset: u32_at(at) as u32 as i32 as i64,
            summer: DATA[at + 4] != 0,
            abbreviation: text_at(at + 6, DATA[at + 5] as usize).into(),
        }
    }

    fn at(&self, seconds: i64) -> Clock {
        let (mut low, mut high) = (0, self.changes);
        while low < high {
            let middle = (low + high) / 2;
            if self.change(middle) <= seconds { low = middle + 1 } else { high = middle }
        }
        if low == self.changes && self.rule > 0 {
            if let Some(rule) = Rule::parse(text_at(self.type_start(self.types), self.rule)) {
                return rule.at(seconds);
            }
        }
        self.clock(if low == 0 { 0 } else { self.kind(low - 1) })
    }
}

/// Reads a number and removes it.
fn number(s: &mut &str) -> Option<i64> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let n = s[..end].parse().ok()?;
    *s = &s[end..];
    Some(n)
}

/// `[+-]hh[:mm[:ss]]` in seconds.
fn clock_time(s: &mut &str) -> Option<i64> {
    let sign = if s.starts_with('-') { -1 } else { 1 };
    *s = s.strip_prefix(['-', '+']).unwrap_or(s);
    let mut seconds = number(s).filter(|h| *h <= 167)? * 3600;
    for unit in [60, 1] {
        match s.strip_prefix(':') {
            Some(rest) => *s = rest,
            None => break,
        }
        seconds += number(s).filter(|n| *n < 60)? * unit;
    }
    Some(sign * seconds)
}

impl Change {
    fn parse(s: &mut &str) -> Option<Change> {
        *s = s.strip_prefix(',')?;
        let day = if let Some(rest) = s.strip_prefix('M') {
            *s = rest;
            let month = number(s).filter(|n| (1..=12).contains(n))?;
            *s = s.strip_prefix('.')?;
            let week = number(s).filter(|n| (1..=5).contains(n))?;
            *s = s.strip_prefix('.')?;
            ChangeDay::Weekday(month, week, number(s).filter(|n| *n <= 6)?)
        } else if let Some(rest) = s.strip_prefix('J') {
            *s = rest;
            ChangeDay::Counted(number(s).filter(|n| (1..=365).contains(n))?)
        } else {
            ChangeDay::Numbered(number(s).filter(|n| *n <= 365)?)
        };
        let second = match s.strip_prefix('/') {
            Some(rest) => {
                *s = rest;
                clock_time(s)?
            }
            None => 7200,
        };
        Some(Change { day, second })
    }

    /// The second since 1970 in a year, by the clock that is changed.
    fn in_year(self, year: i64) -> i64 {
        let first = days_from_ymd(year, 1, 1) as i64;
        let day = match self.day {
            ChangeDay::Numbered(n) => first + n,
            // 1 March is day 60 in every year.
            ChangeDay::Counted(n) if n >= 60 => days_from_ymd(year, 3, 1) as i64 + n - 60,
            ChangeDay::Counted(n) => first + n - 1,
            ChangeDay::Weekday(month, week, weekday) => {
                let first = days_from_ymd(year, month as u32, 1) as i64;
                let next = if month == 12 { days_from_ymd(year + 1, 1, 1) } else { days_from_ymd(year, month as u32 + 1, 1) };
                // 1 January 1970 was a Thursday.
                let day = first + (weekday - (first + 4)).rem_euclid(7) + (week - 1) * 7;
                if day >= next as i64 { day - 7 } else { day }
            }
        };
        day * DAY + self.second
    }
}

impl Rule {
    fn parse(text: &str) -> Option<Rule> {
        let mut s = text;
        let name = |s: &mut &str| -> Option<String> {
            let (name, rest) = match s.strip_prefix('<') {
                Some(rest) => rest.split_once('>')?,
                None => s.split_at(s.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(s.len())),
            };
            *s = rest;
            Some(name.to_owned())
        };
        let standard = name(&mut s)?;
        // The offset is written as hours to the west.
        let offset = -clock_time(&mut s)?;
        let standard = (standard, offset);
        if s.is_empty() {
            return Some(Rule { standard, summer: None });
        }
        let summer = name(&mut s).filter(|n| !n.is_empty())?;
        let ahead = if s.is_empty() || s.starts_with(',') { offset + 3600 } else { -clock_time(&mut s)? };
        if s.is_empty() {
            s = ",M3.2.0,M11.1.0";
        }
        let (start, end) = (Change::parse(&mut s)?, Change::parse(&mut s)?);
        s.is_empty().then_some(Rule { standard, summer: Some(((summer, ahead), start, end)) })
    }

    fn at(&self, seconds: i64) -> Clock {
        let clock = |(name, offset): &(String, i64), summer| Clock { offset: *offset, summer, abbreviation: name.clone() };
        let Some((summer, start, end)) = &self.summer else { return clock(&self.standard, false) };
        let (year, ..) = ymd_from_days((seconds + self.standard.1).div_euclid(DAY) as i32);
        let (start, end) = (start.in_year(year) - self.standard.1, end.in_year(year) - summer.1);
        // South of the equator, summer goes over the end of the year.
        let is_summer = if start < end { (start..end).contains(&seconds) } else { !(end..start).contains(&seconds) };
        if is_summer { clock(summer, true) } else { clock(&self.standard, false) }
    }
}

/// Abbreviations as in PostgreSQL's default list: seconds ahead of UTC, or the zone whose data
/// says it, as it was changed over time.
const ABBREVIATIONS: &str = "\
    EAT 10800;SAST 7200;WAT 3600;ACT -18000;AKDT -28800;AKST -32400;ART America/Argentina/Buenos_Aires;\
    ARST America/Argentina/Buenos_Aires;BOT -14400;BRA -10800;BRST -7200;BRT -10800;COT -18000;CDT -18000;\
    CLST -10800;CLT America/Santiago;CST -21600;EDT -14400;EGST 0;EGT -3600;EST -18000;FNT -7200;FNST -3600;\
    GFT -10800;GYT America/Guyana;MDT -21600;MST -25200;NDT -9000;NFT -12600;NST -12600;PET -18000;\
    PDT -25200;PMDT -7200;PMST -10800;PST -28800;PYST -10800;PYT America/Asuncion;UYST -7200;UYT -10800;\
    VET America/Caracas;WGST -7200;WGT -10800;DAVT Antarctica/Davis;DDUT 36000;MAWT Antarctica/Mawson;\
    AFT 16200;ALMT 21600;ALMST 25200;AMST Asia/Yerevan;AMT -14400;ANAST Asia/Anadyr;ANAT Asia/Anadyr;\
    AZST Asia/Baku;AZT Asia/Baku;BDT 21600;BNT 28800;BORT 28800;BTT 21600;CCT 28800;GEST Asia/Tbilisi;\
    GET Asia/Tbilisi;HKT 28800;ICT 25200;IDT 10800;IRKST Asia/Irkutsk;IRKT Asia/Irkutsk;IRT 12600;IST 7200;\
    JAYT 32400;JST 32400;KDT 36000;KGST 21600;KGT Asia/Bishkek;KRAST Asia/Krasnoyarsk;KRAT Asia/Krasnoyarsk;\
    KST 32400;LKT Asia/Colombo;MAGST Asia/Magadan;MAGT Asia/Magadan;MMT 23400;MYT 28800;\
    NOVST Asia/Novosibirsk;NOVT Asia/Novosibirsk;NPT 20700;OMSST Asia/Omsk;OMST Asia/Omsk;\
    PETST Asia/Kamchatka;PETT Asia/Kamchatka;PHT 28800;PKT 18000;PKST 21600;SGT Asia/Singapore;TJT 18000;\
    TMT Asia/Ashgabat;ULAST 32400;ULAT Asia/Ulaanbaatar;UZST 21600;UZT 18000;VLAST Asia/Vladivostok;\
    VLAT Asia/Vladivostok;XJT 21600;YAKST Asia/Yakutsk;YAKT Asia/Yakutsk;YEKST 21600;YEKT Asia/Yekaterinburg;\
    ADT -10800;AST -14400;AZOST 0;AZOT -3600;FKST Atlantic/Stanley;FKT Atlantic/Stanley;ACSST 37800;\
    ACDT 37800;ACST 34200;ACWST 31500;AESST 39600;AEDT 39600;AEST 36000;AWSST 32400;AWST 28800;CADT 37800;\
    CAST 34200;LHDT Australia/Lord_Howe;LHST 37800;LIGT 36000;NZT 43200;SADT 37800;WADT 28800;WAST 25200;\
    WDT 32400;GMT 0;UCT 0;UT 0;UTC 0;Z 0;ZULU 0;BST 3600;BDST 7200;CEST 7200;CET 3600;CETDST 7200;EEST 10800;\
    EET 7200;EETDST 10800;FET 10800;MEST 7200;MESZ 7200;MET 3600;METDST 7200;MEZ 3600;MSD 14400;\
    MSK Europe/Moscow;VOLT Europe/Volgograd;WET 0;WETDST 3600;CXT 25200;IOT Indian/Chagos;MUT 14400;\
    MUST 18000;MVT 18000;RET 14400;SCT 14400;TFT 18000;CHADT 49500;CHAST 45900;CHUT 36000;\
    CKT Pacific/Rarotonga;EASST Pacific/Easter;EAST Pacific/Easter;FJST 46800;FJT 43200;GALT -21600;\
    GAMT -32400;GILT 43200;HST -36000;KOST Pacific/Kosrae;LINT Pacific/Kiritimati;MART -34200;MHT 43200;\
    MPT 36000;NUT Pacific/Niue;NZDT 46800;NZST 43200;PGT 36000;PONT 39600;PWT 32400;TAHT -36000;\
    TKT Pacific/Fakaofo;TOT 46800;TRUT 36000;TVT 43200;VUT 39600;WAKT 43200;WFT 43200;YAPT 36000";

/// The offset in seconds of an abbreviation such as `CEST`, for a moment given by the clocks there.
pub fn abbreviation(name: &str, session: &Zone, local: i64) -> Option<i64> {
    let seconds = local.div_euclid(MICROS_PER_SECOND);
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    if let Some(offset) = session.abbreviated(name, seconds) {
        return Some(offset);
    }
    let entries = ABBREVIATIONS.split(';').filter_map(|e| e.split_once(' '));
    let (_, stands_for) = entries.into_iter().find(|(n, _)| n.eq_ignore_ascii_case(name))?;
    match stands_for.parse::<i64>() {
        Ok(offset) => Some(offset),
        Err(_) => {
            let zone = Zone::named(stands_for)?;
            Some(zone.abbreviated(name, seconds).unwrap_or_else(|| (local - zone.to_utc(local)) / MICROS_PER_SECOND))
        }
    }
}

/// The time zone in `x AT TIME ZONE name`, for a moment given by the clocks there: an
/// abbreviation, a full name or a rule, in which `+03` lies to the west.
pub fn at_time_zone(name: &str, session: &Zone, local: i64) -> Result<Zone> {
    let trimmed = name.trim();
    match abbreviation(trimmed, session, local) {
        Some(offset) => Ok(Zone::fixed(offset)),
        None => Zone::named(trimmed).ok_or_else(|| unknown(name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datetime::{format_timestamp, parse_timestamp};

    fn micros(s: &str) -> i64 {
        parse_timestamp(s).unwrap()
    }

    #[test]
    fn local_times() {
        for (zone, utc, local) in [
            ("Europe/Istanbul", "2024-07-01 12:00:00", "2024-07-01 15:00:00"),
            ("europe/istanbul", "2015-01-01 12:00:00", "2015-01-01 14:00:00"),
            ("America/New_York", "2024-01-01 12:00:00", "2024-01-01 07:00:00"),
            ("America/New_York", "2050-07-01 12:00:00", "2050-07-01 08:00:00"),
            ("Australia/Sydney", "2050-01-01 00:00:00", "2050-01-01 11:00:00"),
            ("Europe/Dublin", "2050-07-01 12:00:00", "2050-07-01 13:00:00"),
            ("Asia/Kolkata", "2024-07-01 12:00:00", "2024-07-01 17:30:00"),
            ("EST5EDT", "2024-07-01 12:00:00", "2024-07-01 08:00:00"),
            ("+03", "2024-07-01 12:00:00", "2024-07-01 09:00:00"),
        ] {
            let zone = Zone::named(zone).unwrap();
            assert_eq!(format_timestamp(zone.to_local(micros(utc))), local, "{zone}");
            assert_eq!(format_timestamp(zone.to_utc(micros(local))), utc, "{zone}");
        }
        assert!(Zone::named("Hello World").is_none() && Zone::named("").is_none() && Zone::named("Mars/Base").is_none());
    }

    #[test]
    fn changed_clocks() {
        let zone = Zone::named("Europe/Berlin").unwrap();
        for (local, utc) in [
            // Left out in spring, there twice in autumn.
            ("2024-03-31 02:30:00", "2024-03-31 01:30:00"),
            ("2024-03-31 03:30:00", "2024-03-31 01:30:00"),
            ("2024-10-27 02:30:00", "2024-10-27 01:30:00"),
            ("2024-10-27 01:30:00", "2024-10-26 23:30:00"),
        ] {
            assert_eq!(format_timestamp(zone.to_utc(micros(local))), utc, "{local}");
        }
    }

    #[test]
    fn all_zones_can_be_read() {
        assert!(names().count() > 500);
        for name in names() {
            let zone = Zone::named(name).unwrap();
            for year in ["1850", "1945", "1999", "2024", "2090"] {
                let clock = zone.at(micros(&format!("{year}-07-01")) / MICROS_PER_SECOND);
                assert!(clock.offset.abs() < DAY && !clock.abbreviation.is_empty(), "{name} {year}");
            }
        }
    }

    #[test]
    fn abbreviations() {
        for (name, offset) in [("CEST", 2.0), ("est", -5.0), ("MSK", 3.0), ("Z", 0.0), ("NST", -3.5)] {
            let local = micros("2024-07-01");
            assert_eq!(abbreviation(name, Zone::utc(), local), Some((offset * 3600.0) as i64), "{name}");
        }
        assert_eq!(abbreviation("XYZ", Zone::utc(), 0), None);
    }
}
