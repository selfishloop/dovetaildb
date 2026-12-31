//! Conditions and results with integers are calculated in a short way. At the limits of the types it must
//! give the errors of PostgreSQL.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

#[test]
fn limits_nulls_and_zero() {
    let dir = std::env::temp_dir().join(format!("dovetail_arithmetic_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    let mut c = Connection::new(db);
    let limits = [("SMALLINT", i16::MIN as i64, i16::MAX as i64), ("INT", i32::MIN as i64, i32::MAX as i64), ("BIGINT", i64::MIN, i64::MAX)];
    for (ty, min, max) in limits {
        let table = ty.to_lowercase();
        c.execute_sql(&format!("CREATE TABLE t_{table} (a {ty}, b {ty})")).unwrap();
        let mut values = vec![min, min + 1, -7, -1, 0, 1, 2, 7, max - 1, max];
        values.extend([u32::MAX as i64, u32::MAX as i64 + 1].into_iter().filter(|n| *n < max));
        for a in values.iter().copied() {
            for b in values.iter().copied() {
                c.execute_sql(&format!("DELETE FROM t_{table}")).unwrap();
                c.execute_sql_params(&format!("INSERT INTO t_{table} VALUES ($1, $2)"), &[Value::Int64(a), Value::Int64(b)]).unwrap();
                let (x, y) = (a as i128, b as i128);
                let results = [("+", Some(x + y)), ("-", Some(x - y)), ("*", Some(x * y)), ("/", x.checked_div(y)), ("%", x.checked_rem(y))];
                for (op, expected) in results {
                    let expected = match expected {
                        None => Err("22012"),
                        Some(n) if n < min as i128 || n > max as i128 => Err("22003"),
                        Some(n) => Ok(n as i64),
                    };
                    let value = c.execute_sql(&format!("SELECT a {op} b FROM t_{table}")).map(|r| r.rows[0][0].clone());
                    assert_eq!(value.map_err(|e| e.sqlstate().to_owned()), expected.map(Value::Int64).map_err(str::to_owned), "{a} {op} {b} {ty}");
                    // In a condition, on both sides.
                    let limit = expected.unwrap_or(0);
                    for (compare, count) in [("=", 1), ("<>", 0), ("<", 0), (">=", 1)] {
                        let found = c.execute_sql_params(&format!("SELECT a FROM t_{table} WHERE a {op} b {compare} $1"), &[Value::Int64(limit)]);
                        let other = c.execute_sql_params(&format!("SELECT a FROM t_{table} WHERE NOT ($1 {compare} a {op} b)"), &[Value::Int64(limit)]);
                        match expected {
                            Ok(_) => {
                                assert_eq!(found.unwrap().rows.len(), count, "{a} {op} {b} {compare}");
                                let is_equal = compare.contains('=');
                                assert_eq!(other.unwrap().rows.len(), !is_equal as usize, "{a} {op} {b} {compare}");
                            }
                            Err(code) => {
                                assert_eq!(found.unwrap_err().sqlstate(), code);
                                assert_eq!(other.unwrap_err().sqlstate(), code);
                            }
                        }
                    }
                }
            }
        }
        c.execute_sql(&format!("UPDATE t_{table} SET b = NULL")).unwrap();
        for condition in ["a % b = 0", "a + b <> 1", "NOT (a - b = 0)", "b = b"] {
            assert!(c.execute_sql(&format!("SELECT a FROM t_{table} WHERE {condition}")).unwrap().rows.is_empty(), "{condition}");
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}
