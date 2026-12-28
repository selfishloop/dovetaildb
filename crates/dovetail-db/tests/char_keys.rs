//! Indexes on `bpchar`, where values are equal that have another number of blanks at the end.

use std::sync::Arc;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

fn numbers(c: &mut Connection, sql: &str) -> Vec<i64> {
    let result = c.execute_sql(sql).unwrap();
    result.rows.iter().map(|row| if let Value::Int64(n) = row[0] { n } else { panic!("{row:?}") }).collect()
}

#[test]
fn keys_have_no_blanks_also_after_opening_again() {
    let dir = std::env::temp_dir().join(format!("dovetail_char_keys_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("x.db");
    {
        let mut c = Connection::new(Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap()));
        c.execute_sql("CREATE TABLE t (x bpchar PRIMARY KEY, n int, y bpchar)").unwrap();
        c.execute_sql("CREATE INDEX t_ny ON t (n, y)").unwrap();
        c.execute_sql("INSERT INTO t SELECT i::text || repeat(' ', i % 4), i, 'v' || repeat(' ', i % 3) FROM generate_series(1, 5000) i").unwrap();
    }
    for round in 0..2 {
        let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
        let mut c = Connection::new(db);
        assert_eq!(numbers(&mut c, "SELECT n FROM t WHERE x = '4003 '"), [4003]);
        assert_eq!(numbers(&mut c, "SELECT count(*) FROM t WHERE n = 77 AND y = 'v'"), [1]);
        for i in [1, 4002, 4003, 5000] {
            assert!(c.execute_sql(&format!("INSERT INTO t VALUES ('{i}      ', 0, '')")).is_err());
        }
        // Another number of blanks is the same key, and readers go on finding the row.
        c.execute_sql(&format!("UPDATE t SET x = x::text || repeat(' ', {round}) WHERE n > 2500")).unwrap();
        assert_eq!(numbers(&mut c, "SELECT count(*) FROM t"), [5000]);
        assert_eq!(numbers(&mut c, "SELECT n FROM t WHERE x = '4003'"), [4003]);
        c.execute_sql("DELETE FROM t WHERE x = '4003'").unwrap();
        c.execute_sql("INSERT INTO t VALUES ('4003   ', 4003, 'v')").unwrap();
        assert_eq!(numbers(&mut c, "SELECT octet_length(x) FROM t WHERE x = '4003'"), [7]);
        let plan = c.execute_sql("EXPLAIN SELECT n FROM t WHERE x = '4003'").unwrap();
        assert!(format!("{:?}", plan.rows).contains("Index"), "{:?}", plan.rows);
        let check = c.execute_sql("PRAGMA integrity_check").unwrap().rows;
        assert_eq!(check, [[Value::Text("ok".into())]]);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
