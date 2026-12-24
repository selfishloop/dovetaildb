//! Dates and times inside of paths: `$.a.datetime()`, `$.a.timestamp_tz()`.

use std::cmp::Ordering;

use dovetail_common::datetime::{days_from_ymd, format_date, format_time, format_timestamp_json, round_micros};
use dovetail_common::timezone::{abbreviation, Zone};
use dovetail_common::{DovetailError, Result};

use super::to_char;

const SECOND: i64 = 1_000_000;
const DAY: i64 = 86_400 * SECOND;

/// The time zone and the time of the session.
#[derive(Clone, Copy)]
pub struct SessionClock<'a> {
    pub zone: &'a Zone,
    pub now: i64,
    /// Whether values with and without a time zone may be compared and converted.
    pub use_zone: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Date,
    Time,
    TimeTz,
    Timestamp,
    TimestampTz,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Date => "date",
            Kind::Time => "time without time zone",
            Kind::TimeTz => "time with time zone",
            Kind::Timestamp => "timestamp without time zone",
            Kind::TimestampTz => "timestamp with time zone",
        }
    }

    fn has_zone(self) -> bool {
        matches!(self, Kind::TimeTz | Kind::TimestampTz)
    }

    fn has_date(self) -> bool {
        !matches!(self, Kind::Time | Kind::TimeTz)
    }
}

/// Microseconds as its clock shows them, since 1970 or midnight. The offset is in seconds.
#[derive(Debug, Clone, Copy)]
pub struct Moment {
    pub kind: Kind,
    shown: i64,
    offset: i64,
}

impl Moment {
    /// The form of ISO 8601 that JSON uses.
    pub fn text(&self) -> String {
        match self.kind {
            Kind::Date => format_date(self.shown.div_euclid(DAY) as i32),
            Kind::Time => format_time(self.shown),
            Kind::Timestamp => format_timestamp_json(self.shown, None),
            Kind::TimestampTz => format_timestamp_json(self.utc(), Some(&Zone::fixed(self.offset))),
            Kind::TimeTz => {
                let (sign, size) = (if self.offset < 0 { '-' } else { '+' }, self.offset.abs());
                let mut text = format!("{}{sign}{:02}:{:02}", format_time(self.shown), size / 3600, size / 60 % 60);
                if size % 60 != 0 {
                    text.push_str(&format!(":{:02}", size % 60));
                }
                text
            }
        }
    }

    fn utc(&self) -> i64 {
        self.shown - self.offset * SECOND
    }

    /// Reads the forms that `.datetime()` knows without a format.
    pub fn parse(text: &str, session: &Zone) -> Option<Moment> {
        /// Digits at the start as a number.
        fn number(rest: &mut &str, most: usize) -> Option<i64> {
            let length = rest.bytes().take(most).take_while(u8::is_ascii_digit).count();
            let n = rest[..length].parse().ok()?;
            *rest = &rest[length..];
            Some(n)
        }
        fn eat(rest: &mut &str, c: char) -> Option<()> {
            *rest = rest.strip_prefix(c)?;
            Some(())
        }
        let mut rest = text.trim();
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let mut days = None;
        if rest[digits..].starts_with('-') {
            let year = number(&mut rest, 6)?;
            eat(&mut rest, '-')?;
            let month = number(&mut rest, 2)?;
            eat(&mut rest, '-')?;
            let day = number(&mut rest, 2)?;
            if year == 0 || !(1..=12).contains(&month) || day < 1 {
                return None;
            }
            let found = days_from_ymd(year, month as u32, day as u32);
            if dovetail_common::datetime::ymd_from_days(found) != (year, month as u32, day as u32) {
                return None;
            }
            days = Some(found as i64);
            if rest.is_empty() {
                return Some(Moment { kind: Kind::Date, shown: found as i64 * DAY, offset: 0 });
            }
            rest = rest.strip_prefix('T').or_else(|| rest.starts_with(char::is_whitespace).then(|| rest.trim_start()))?;
        }
        let hour = number(&mut rest, 2)?;
        eat(&mut rest, ':')?;
        let minute = number(&mut rest, 2)?;
        eat(&mut rest, ':')?;
        let second = number(&mut rest, 2)?;
        if hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        let mut shown = days.unwrap_or(0) * DAY + (hour * 3600 + minute * 60 + second) * SECOND;
        if eat(&mut rest, '.').is_some() {
            let before = rest.len();
            let fraction = number(&mut rest, 6)?;
            shown += fraction * 10i64.pow(6 - (before - rest.len()) as u32);
        }
        let mut offset = None;
        if !rest.is_empty() {
            if rest.bytes().all(|b| b.is_ascii_alphabetic()) {
                offset = Some(if rest.eq_ignore_ascii_case("z") { 0 } else { abbreviation(rest, session, shown)? });
            } else {
                rest = rest.trim_start();
                let sign = if eat(&mut rest, '-').is_some() { -1 } else { eat(&mut rest, '+').map(|()| 1)? };
                let hours = number(&mut rest, 2)?;
                let minutes = if eat(&mut rest, ':').is_some() { number(&mut rest, 2)? } else { 0 };
                if !rest.is_empty() || hours > 15 || minutes > 59 {
                    return None;
                }
                offset = Some(sign * (hours * 3600 + minutes * 60));
            }
        }
        let kind = match (days.is_some(), offset.is_some()) {
            (true, true) => Kind::TimestampTz,
            (true, false) => Kind::Timestamp,
            (false, true) => Kind::TimeTz,
            (false, false) => Kind::Time,
        };
        Some(Moment { kind, shown, offset: offset.unwrap_or(0) })
    }

    pub fn parse_with(text: &str, format: &str, session: &Zone) -> Result<Moment> {
        let invalid = |message: &str| Err(DovetailError::sql("22007", message));
        let kind = match to_char::format_parts(format) {
            (true, true, true) => Kind::TimestampTz,
            (true, true, false) => Kind::Timestamp,
            (true, false, false) => Kind::Date,
            (false, true, true) => Kind::TimeTz,
            (false, true, false) => Kind::Time,
            (_, false, true) => return invalid("datetime format is zoned but not timed"),
            (false, false, false) => return invalid("datetime format is not dated and not timed"),
        };
        let (shown, zone) = to_char::read_with_format(text, format, session, true)?;
        let offset = match zone {
            Some(zone) if kind.has_zone() => zone.offset(zone.to_utc(shown)),
            None if kind.has_zone() => return invalid("missing time zone in input string for type timestamptz"),
            _ => 0,
        };
        Ok(Moment { kind, shown: if kind.has_date() { shown } else { shown.rem_euclid(DAY) }, offset })
    }

    /// The same moment as another type, or `None` if it has no such parts.
    pub fn convert(self, to: Kind, session: SessionClock<'_>) -> Result<Option<Moment>> {
        let needs_zone = || {
            if session.use_zone {
                return Ok(());
            }
            let message =
                format!("cannot convert value from {} to {} without time zone usage", self.kind.name(), to.name());
            Err(DovetailError::sql("0A000", message))
        };
        let plain = |shown: i64| Ok(Some(Moment { kind: to, shown, offset: 0 }));
        match (self.kind, to) {
            (from, to) if from == to => Ok(Some(self)),
            (Kind::Date | Kind::Timestamp, Kind::Date) => plain(self.shown.div_euclid(DAY) * DAY),
            (Kind::Date, Kind::Timestamp) => plain(self.shown),
            (Kind::Timestamp, Kind::Time) => plain(self.shown.rem_euclid(DAY)),
            (Kind::TimestampTz, Kind::Date | Kind::Time | Kind::Timestamp) => {
                needs_zone()?;
                let local = session.zone.to_local(self.utc());
                match to {
                    Kind::Date => plain(local.div_euclid(DAY) * DAY),
                    Kind::Time => plain(local.rem_euclid(DAY)),
                    _ => plain(local),
                }
            }
            (Kind::TimeTz, Kind::Time) => {
                needs_zone()?;
                plain(self.shown)
            }
            (Kind::Time, Kind::TimeTz) => {
                needs_zone()?;
                Ok(Some(Moment { kind: to, shown: self.shown, offset: session.zone.offset(session.now) }))
            }
            (Kind::TimestampTz, Kind::TimeTz) => {
                let utc = self.utc();
                let shown = session.zone.to_local(utc).rem_euclid(DAY);
                Ok(Some(Moment { kind: to, shown, offset: session.zone.offset(utc) }))
            }
            (Kind::Date | Kind::Timestamp, Kind::TimestampTz) => {
                needs_zone()?;
                let offset = session.zone.offset(session.zone.to_utc(self.shown));
                Ok(Some(Moment { kind: to, shown: self.shown, offset }))
            }
            _ => Ok(None),
        }
    }

    pub fn round(self, digits: u8) -> Moment {
        Moment { shown: round_micros(self.shown, digits.min(6)), ..self }
    }

    /// `None` if a date is compared with a time.
    pub fn compare(self, other: Moment, session: SessionClock<'_>) -> Result<Option<Ordering>> {
        if self.kind.has_date() != other.kind.has_date() {
            return Ok(None);
        }
        let target = match (self.kind.has_zone(), other.kind.has_zone()) {
            (false, false) => return Ok(Some(self.shown.cmp(&other.shown))),
            _ if self.kind.has_date() => Kind::TimestampTz,
            _ => Kind::TimeTz,
        };
        let (Some(a), Some(b)) = (self.convert(target, session)?, other.convert(target, session)?) else {
            return Ok(None);
        };
        let order = a.utc().cmp(&b.utc());
        // Times of the same moment are ordered by their zones.
        Ok(Some(if target == Kind::TimeTz { order.then(b.offset.cmp(&a.offset)) } else { order }))
    }
}
