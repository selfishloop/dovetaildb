//! Regression tests for strict TIMESTAMP, TIMESTAMPTZ, DATE, and TIME parsing (P0.8–P0.10).
//!
//! Verifies:
//! - Java JDBC timezone suffixes (`+00`, `+00:00`, `+03:00`, `-05:00`, `.123456+00`, `Z`, `UTC`)
//!   never truncate seconds to `0`.
//! - PostgreSQL 18 semantics:
//!   - `TIMESTAMP [WITHOUT TIME ZONE]` validates & strips timezone offset (wall-clock time).
//!   - `TIMESTAMPTZ` / `TIMESTAMP WITH TIME ZONE` converts timezone offset to UTC instant.
//! - Invalid calendar dates, leap years, out-of-range times, invalid offsets, and garbage tokens
//!   return errors and NEVER silently coerce to `0`.

use std::sync::atomic::{AtomicUsize, Ordering};

use dovetail_common::timezone::Zone;
use dovetail_common::{
    datetime::{format_timestamp, format_timestamptz, parse_date, parse_time, parse_timestamp, parse_timestamptz},
    Value,
};
use dovetail_db::{Database, DatabaseOptions};

fn temp_db_path(tag: &str) -> std::path::PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "dovetail_ts_{}_{}_{}",
        tag,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("ts.dtdb")
}

#[test]
fn jdbc_seconds_preserved_across_all_tz_formats() {
    let base = parse_timestamp("2026-06-15 12:34:56").unwrap();
    assert_eq!(format_timestamp(base), "2026-06-15 12:34:56");

    // Exact formats sent by PgJDBC, psycopg3, Npgsql, pgx, etc.
    for valid_ts in [
        "2026-06-15 12:34:56+00",
        "2026-06-15 12:34:56+00:00",
        "2026-06-15 12:34:56+0000",
        "2026-06-15 12:34:56-00:00",
        "2026-06-15T12:34:56Z",
        "2026-06-15T12:34:56z",
        "2026-06-15 12:34:56 UTC",
        "2026-06-15 12:34:56.000000+00",
        "2026-06-15 12:34:56-05:00",
        "2026-06-15 12:34:56 +05:30",
    ] {
        let parsed = parse_timestamp(valid_ts)
            .unwrap_or_else(|e| panic!("Expected TIMESTAMP '{}' to parse, got {:?}", valid_ts, e));
        assert_eq!(
            parsed, base,
            "TIMESTAMP WITHOUT TIME ZONE must preserve exact seconds and strip offset for '{}'",
            valid_ts
        );
    }

    // Fractions of a second are kept, and PostgreSQL 18 accepts these too.
    for (text, shown) in [
        ("2026-06-15 12:34:56.123456+00", "2026-06-15 12:34:56.123456"),
        ("2026-06-15 12:34:56.999+03:00", "2026-06-15 12:34:56.999"),
        ("2026-06-15 12:34:56.", "2026-06-15 12:34:56"),
        ("2026-06-15 12:34:60", "2026-06-15 12:35:00"),
        ("2026-06-15Z", "2026-06-15 00:00:00"),
    ] {
        assert_eq!(format_timestamp(parse_timestamp(text).unwrap()), shown, "{text}");
    }

    // TIMESTAMPTZ applies timezone offset to UTC instant (matching PostgreSQL 18 UTC session)
    assert_eq!(
        format_timestamptz(parse_timestamptz("2026-06-15 12:34:56+00").unwrap(), Zone::utc()),
        "2026-06-15 12:34:56+00"
    );
    assert_eq!(
        format_timestamptz(parse_timestamptz("2026-06-15 12:34:56+03:00").unwrap(), Zone::utc()),
        "2026-06-15 09:34:56+00"
    );
    assert_eq!(
        format_timestamptz(parse_timestamptz("2026-06-15 12:34:56-05:00").unwrap(), Zone::utc()),
        "2026-06-15 17:34:56+00"
    );
    assert_eq!(
        format_timestamptz(parse_timestamptz("2026-06-15 12:34:56+0530").unwrap(), Zone::utc()),
        "2026-06-15 07:04:56+00"
    );
    assert_eq!(
        format_timestamptz(parse_timestamptz("2026-06-15 01:00:05+03").unwrap(), Zone::utc()),
        "2026-06-14 22:00:05+00"
    );
    // Leap day valid on leap year 2024 & 2000
    assert_eq!(
        format_timestamp(parse_timestamp("2024-02-29 23:59:59").unwrap()),
        "2024-02-29 23:59:59"
    );
    // 24:00:00 valid midnight end-of-day (matches PostgreSQL 18)
    assert_eq!(
        format_timestamp(parse_timestamp("2026-06-15 24:00:00").unwrap()),
        "2026-06-16 00:00:00"
    );
}

#[test]
fn invalid_dates_times_and_timestamps_never_default_to_zero() {
    for bad_ts in [
        "",
        "   ",
        "not-a-timestamp",
        "1700000000",
        "2026-02-29 12:00:00", // 2026 is not a leap year
        "2026-02-30 12:00:00",
        "2026-04-31 12:00:00",
        "2026-13-01 12:00:00",
        "2026-00-10 12:00:00",
        "2026-06-00 12:00:00",
        "2026-06-15 25:00:00",
        "2026-06-15 24:00:01",
        "2026-06-15 24:00:00.1",
        "2026-06-15 12:60:00",
        "2026-06-15 12:34:xx",
        "2026-06-15 xx:34:56",
        "2026-06-15 12:xx:56",
        "2026-06-15 12",
        "2026-06-15 12:34:56.abc",
        "2026-06-15 12:34:56+99:00",
        "2026-06-15 12:34:56+03:99",
        "2026-06-15 12:34:56+abc",
        "2026-06-15 12:34:56 garbage",
        "2026-06-15T",
    ] {
        assert!(
            parse_timestamp(bad_ts).is_err(),
            "parse_timestamp MUST reject invalid input '{}'",
            bad_ts
        );
        assert!(
            parse_timestamptz(bad_ts).is_err(),
            "parse_timestamptz MUST reject invalid input '{}'",
            bad_ts
        );
    }

    for bad_date in [
        "",
        "2026-02-29",
        "2026-02-30",
        "2026-04-31",
        "2026-13-01",
        "2026-06-15 garbage",
    ] {
        assert!(
            parse_date(bad_date).is_err(),
            "parse_date MUST reject invalid input '{}'",
            bad_date
        );
    }

    for bad_time in [
        "",
        "25:00:00",
        "12:60:00",
        "12:34:56.12abc",
        "12:34:xx",
    ] {
        assert!(
            parse_time(bad_time).is_err(),
            "parse_time MUST reject invalid input '{}'",
            bad_time
        );
    }
}

#[test]
fn sql_timestamp_and_timestamptz_columns_and_casts_persist_across_reopen() {
    let path = temp_db_path("sql_ts");
    {
        let db = Database::open(&path, DatabaseOptions::default()).unwrap();
        db.execute_sql(
            "CREATE TABLE events (
                id INTEGER PRIMARY KEY,
                ts TIMESTAMP,
                tstz TIMESTAMPTZ,
                ts_no_tz TIMESTAMP WITHOUT TIME ZONE,
                ts_with_tz TIMESTAMP WITH TIME ZONE
            )",
        )
        .unwrap();

        db.execute_sql(
            "INSERT INTO events VALUES (
                1,
                '2026-06-15 12:34:56+00',
                '2026-06-15 12:34:56+03:00',
                '2026-06-15 12:34:56+03:00',
                '2026-06-15 12:34:56-05:00'
            )",
        )
        .unwrap();

        // Invalid timestamp insert MUST fail cleanly
        assert!(db
            .execute_sql("INSERT INTO events VALUES (2, '2026-02-30 12:34:56', '2026-06-15 12:34:56+00', '2026-06-15 12:34:56', '2026-06-15 12:34:56+00')")
            .is_err());
        assert!(db
            .execute_sql("SELECT CAST('2026-06-15 12:34:xx' AS TIMESTAMP)")
            .is_err());

        let r = db
            .execute_sql("SELECT CAST(ts AS TEXT), CAST(tstz AS TEXT), CAST(ts_no_tz AS TEXT), CAST(ts_with_tz AS TEXT) FROM events WHERE id = 1")
            .unwrap();
        assert_eq!(r.rows[0][0], Value::Text("2026-06-15 12:34:56".into()));
        assert_eq!(r.rows[0][1], Value::Text("2026-06-15 09:34:56+00".into()));
        assert_eq!(r.rows[0][2], Value::Text("2026-06-15 12:34:56".into()));
        assert_eq!(r.rows[0][3], Value::Text("2026-06-15 17:34:56+00".into()));
        db.checkpoint().unwrap();
    }

    // Reopen and verify catalog persistence of DataType::TimestampTz (tag 13)
    {
        let db = Database::open(&path, DatabaseOptions::default()).unwrap();
        let r = db
            .execute_sql("SELECT CAST(ts AS TEXT), CAST(tstz AS TEXT), CAST(ts_with_tz AS TEXT) FROM events WHERE id = 1")
            .unwrap();
        assert_eq!(r.rows[0][0], Value::Text("2026-06-15 12:34:56".into()));
        assert_eq!(r.rows[0][1], Value::Text("2026-06-15 09:34:56+00".into()));
        assert_eq!(r.rows[0][2], Value::Text("2026-06-15 17:34:56+00".into()));
    }

    if let Some(p) = path.parent() {
        let _ = std::fs::remove_dir_all(p);
    }
}

/// The plan of a statement holds literals that were read with the time zone.
#[test]
fn a_prepared_statement_follows_the_time_zone() {
    let dir = std::env::temp_dir().join(format!("dovetail_zone_plan_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = std::sync::Arc::new(dovetail_db::Database::open(dir.join("a.dtdb"), Default::default()).unwrap());
    let mut conn = dovetail_db::Connection::new(db);
    let read = conn.prepare("SELECT extract(epoch FROM '2024-01-01 00:00'::timestamptz)::BIGINT").unwrap();
    for (zone, expected) in [("UTC", 1704067200), ("Europe/Istanbul", 1704056400), ("UTC", 1704067200)] {
        conn.execute_sql(&format!("SET timezone = '{zone}'")).unwrap();
        let rows = conn.execute_prepared(&read, &[]).unwrap().rows;
        assert_eq!(rows, [[dovetail_common::Value::Int64(expected)]], "{zone}");
    }
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}
