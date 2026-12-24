//! Ranges and equality through an index give the same rows as without one, also where the bytes of a
//! key end with 0xFF, so that the next key has a carry.

use dovetail_common::Value;
use dovetail_db::{Database, DatabaseOptions};

#[test]
fn ranges_do_not_skip_or_add_rows() {
    let path = std::env::temp_dir().join(format!("dovetail_index_ranges_{}.dtdb", std::process::id()));
    for suffix in ["", ".dtwal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    let db = Database::open(&path, DatabaseOptions::default()).unwrap();
    db.execute_sql("CREATE TABLE plain (g INT, n BIGINT, d DOUBLE PRECISION, s TEXT)").unwrap();
    db.execute_sql("CREATE TABLE indexed (g INT, n BIGINT, d DOUBLE PRECISION, s TEXT, PRIMARY KEY (g, n))").unwrap();
    for column in ["n", "d", "s"] {
        db.execute_sql(&format!("CREATE INDEX ON indexed ({column})")).unwrap();
    }
    db.execute_sql("CREATE INDEX ON indexed (g, s)").unwrap();
    let limits: Vec<i64> = [0, 255, 256, 511, 65_535, 16_777_215, 4_294_967_295, 1 << 53]
        .into_iter()
        .flat_map(|n| [n, -n - 1])
        .collect();
    let mut numbers: Vec<i64> = limits.iter().flat_map(|n| n - 2..=n + 2).chain(250..600).collect();
    numbers.sort_unstable();
    numbers.dedup();
    for g in [1, 255, 256] {
        let rows: Vec<String> = numbers.iter().map(|n| format!("({g}, {n}, {n}, 'k{n}')")).collect();
        for table in ["plain", "indexed"] {
            db.execute_sql(&format!("INSERT INTO {table} VALUES {}", rows.join(", "))).unwrap();
        }
    }
    let count = |table: &str, condition: &str| {
        let rows = db.execute_sql(&format!("SELECT count(*), sum(n), min(n), max(n) FROM {table} WHERE {condition}")).unwrap().rows;
        rows.into_iter().next().unwrap()
    };
    for &limit in &limits {
        for op in ["=", "<", "<=", ">", ">="] {
            for condition in [
                format!("n {op} {limit}"),
                format!("d {op} {limit}"),
                format!("s {op} 'k{limit}'"),
                format!("g = 255 AND n {op} {limit}"),
                format!("g = 255 AND s {op} 'k{limit}'"),
                format!("g {op} 255 AND n = {limit}"),
                format!("n {op} {limit} AND n < {limit} + 100"),
            ] {
                assert_eq!(count("indexed", &condition), count("plain", &condition), "{condition}");
            }
        }
    }
    let rows = db.execute_sql("SELECT count(*) FROM indexed WHERE g = 1 AND n > 255 AND n <= 599").unwrap().rows;
    assert_eq!(rows, [[Value::Int64(344)]]);
    drop(db);
    for suffix in ["", ".dtwal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}
