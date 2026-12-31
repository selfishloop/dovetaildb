//! An INSERT that runs again and again in a transaction uses the memory of the last row again, and converts numbers
//! on a short way. Its rows must be those of statements that run only once.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

fn database(name: &str) -> (Arc<Database>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("dovetail_repeated_inserts_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    (Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap()), dir)
}

#[test]
fn no_value_of_the_last_row_stays() {
    let (db, dir) = database("rows");
    let mut c = Connection::new(db.clone());
    let texts = ["a long text that needs memory of its own", "", "short", "ğüşiöç"];
    for (table, is_repeated) in [("again", true), ("once", false)] {
        c.execute_sql(&format!(
            "CREATE TABLE {table}(id INT PRIMARY KEY, t TEXT, n BIGINT, f FLOAT8, x NUMERIC, v VARCHAR(50) DEFAULT 'none', g TEXT GENERATED ALWAYS AS (t || '!') STORED)"
        ))
        .unwrap();
        let insert = db.prepare(&format!("INSERT INTO {table}(id, t, n, f, x) VALUES ($1, $2, $3, $4 * 0.5, $5)")).unwrap();
        c.execute_sql("BEGIN").unwrap();
        for i in 0..200i64 {
            let text = if i % 5 == 4 { Value::Null } else { Value::Text(texts[i as usize % 4].into()) };
            let number = |k: i64| if i % k == 0 { Value::Null } else { Value::Int64((i - 100) * 1_000_003) };
            c.execute_prepared(&insert, &[Value::Int64(i), text, number(3), number(7), number(4)]).unwrap();
            if !is_repeated {
                c.execute_sql("COMMIT").unwrap();
                c.execute_sql("BEGIN").unwrap();
            }
        }
        c.execute_sql("COMMIT").unwrap();
    }
    let rows = |table: &str| db.execute_sql(&format!("SELECT * FROM {table} ORDER BY id")).unwrap().rows;
    assert_eq!(rows("again"), rows("once"));
    let one = |sql: &str| db.execute_sql(sql).unwrap().rows.remove(0);
    assert_eq!(one("SELECT t, n, f, x, v, g FROM again WHERE id = 84"), [
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Text("none".into()),
        Value::Null,
    ]);
    assert_eq!(one("SELECT count(*), count(t), count(f), sum(f) = sum(CASE WHEN id % 7 <> 0 THEN (id - 100) * 1000003 / 2.0 END) FROM again"), [
        Value::Int64(200),
        Value::Int64(160),
        Value::Int64(171),
        Value::Bool(true),
    ]);
    drop((c, db));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn numbers_that_do_not_fit_are_still_errors() {
    let (db, dir) = database("numbers");
    let code = |sql: &str| db.execute_sql(sql).map_or_else(|e| e.sqlstate().to_string(), |r| format!("{:?}", r.rows[0][0]));
    assert_eq!(code("SELECT (10::numeric ^ 400)::float8"), "22003");
    assert_eq!(code("SELECT (10::numeric ^ -400)::float8"), "22003");
    assert_eq!(code("SELECT 0.0::numeric::float8"), "Float64(0.0)");
    assert_eq!(code("SELECT 'NaN'::numeric::float8 = 'NaN'::float8"), "Bool(true)");
    assert_eq!(code("SELECT 'Infinity'::numeric::float8 = 'Infinity'::float8"), "Bool(true)");
    assert_eq!(code("SELECT 9223372036854775807::bigint::numeric::text"), "Text(\"9223372036854775807\")");
    assert_eq!(code("SELECT 12345::int::numeric(4, 1)"), "22003");
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

/// Rows with few and with many columns have their values in different places.
#[test]
fn updates_of_narrow_and_wide_rows() {
    let (db, dir) = database("updates");
    let mut c = Connection::new(db.clone());
    for columns in [1, 6, 7, 8, 12] {
        let names: Vec<String> = (0..columns).map(|i| format!("c{i}")).collect();
        c.execute_sql(&format!("CREATE TABLE t{columns}(id INT PRIMARY KEY, {} BIGINT, t TEXT)", names.join(" BIGINT, "))).unwrap();
        c.execute_sql(&format!("INSERT INTO t{columns} SELECT g{}, 'text ' || g FROM generate_series(1, 100) AS g", ", g".repeat(columns))).unwrap();
        let set: Vec<String> = names.iter().map(|n| format!("{n} = {n} + $2")).collect();
        let update = db.prepare(&format!("UPDATE t{columns} SET {} WHERE id = $1 AND t <> 'text 50'", set.join(", "))).unwrap();
        c.execute_sql("BEGIN").unwrap();
        for i in 1..=100i64 {
            let result = c.execute_prepared(&update, &[Value::Int64(i), Value::Int64(1000)]).unwrap();
            assert_eq!(result.rows_affected, (i != 50) as u64);
        }
        c.execute_sql("COMMIT").unwrap();
        let is_right: Vec<String> = names.iter().map(|n| format!("{n} = id + CASE id WHEN 50 THEN 0 ELSE 1000 END")).collect();
        let sql = format!("SELECT count(*) FROM t{columns} WHERE t = 'text ' || id AND {}", is_right.join(" AND "));
        assert_eq!(db.execute_sql(&sql).unwrap().rows[0][0], Value::Int64(100), "{columns}");
    }
    drop((c, db));
    let _ = std::fs::remove_dir_all(dir);
}

/// A repeated statement keeps the memory of the last row. Nothing of that row may be seen in the next one.
#[test]
fn updates_and_deletes_see_only_their_own_row() {
    let (db, dir) = database("own_row");
    let mut c = Connection::new(db.clone());
    // The same statements, repeated and as one.
    let statements = [
        "UPDATE $t SET n = n + length(t) + $2 WHERE id = $1",
        "UPDATE $t SET n = coalesce(m, -7) * 2 WHERE id = $1 AND (t IS NULL OR t LIKE '%' || $2 || '%')",
        "UPDATE $t SET n = id, m = n WHERE id = $1 AND $2 > 0",
        "UPDATE $t SET t = t || $2 || coalesce(m, 0) WHERE id = $1",
        "UPDATE $t SET f = f / 2, m = m + 1 WHERE id = $1 AND f > $2",
        "DELETE FROM $t WHERE id = $1 AND (m IS NULL OR t IS NULL OR length(t) > 1000) AND $2 = 3",
    ];
    for t in ["a", "b"] {
        c.execute_sql(&format!("CREATE TABLE {t}(id INT PRIMARY KEY, n BIGINT, m BIGINT, t TEXT, f DOUBLE PRECISION)")).unwrap();
        c.execute_sql(&format!(
            "INSERT INTO {t} SELECT g, CASE WHEN g % 5 = 0 THEN NULL ELSE g END, CASE WHEN g % 3 = 0 THEN NULL ELSE -g END,
                 CASE g % 4 WHEN 0 THEN NULL WHEN 1 THEN repeat('3 long ', 400) ELSE 'text ' || g END, g / 4.0 FROM generate_series(1, 200) g"
        ))
        .unwrap();
    }
    for sql in statements {
        let one = db.prepare(&sql.replace("$t", "a")).unwrap();
        c.execute_sql("BEGIN").unwrap();
        let count: u64 = (1..=201).map(|i| c.execute_prepared(&one, &[Value::Int64(i), Value::Int64(3)]).unwrap().rows_affected).sum();
        let all = sql.replace("$t", "b").replace("id = $1", "id > 0").replace("$2", "3");
        assert_eq!(count, c.execute_sql(&all).unwrap().rows_affected, "{sql}");
        c.execute_sql("COMMIT").unwrap();
        let rows = |t: &str| db.execute_sql(&format!("SELECT * FROM {t} ORDER BY id")).unwrap().rows;
        assert!(count > 0 && rows("a") == rows("b"), "{sql}");
    }
    drop((c, db));
    let _ = std::fs::remove_dir_all(dir);
}
