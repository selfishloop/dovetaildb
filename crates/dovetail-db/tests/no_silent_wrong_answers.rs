//! Conditions that cannot be evaluated must fail instead of returning no rows, and `ANY`/`ALL`,
//! date arithmetic with intervals and `to_char` must return what PostgreSQL returns.

use std::path::PathBuf;
use std::sync::Arc;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

struct Db(PathBuf, Arc<Database>);
impl std::ops::Deref for Db {
    type Target = Arc<Database>;
    fn deref(&self) -> &Arc<Database> {
        &self.1
    }
}
impl Drop for Db {
    fn drop(&mut self) {
        for suffix in ["", ".dtwal", ".dtdwb", ".dtspill", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

fn db(name: &str) -> Db {
    let path = std::env::temp_dir().join(format!("dovetail_answers_{name}_{}.dtdb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let db = Db(path.clone(), Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap()));
    for sql in [
        "CREATE TABLE d(id INT PRIMARY KEY, name TEXT)",
        "INSERT INTO d VALUES (1,'A'),(2,'B'),(3,'C')",
        "CREATE TABLE e(id INT PRIMARY KEY, d INT, sal INT, n TEXT, day DATE)",
        "INSERT INTO e VALUES (1,1,100,'ali','2026-01-31'),(2,1,200,'veli','2024-02-29'),
         (3,2,300,'007','2026-03-15'),(4,NULL,50,'can',NULL)",
    ] {
        db.execute_sql(sql).unwrap();
    }
    db
}

fn ids(db: &Db, condition: &str) -> Vec<i64> {
    ids_with(db, condition, &[])
}

fn ids_with(db: &Db, condition: &str, params: &[Value]) -> Vec<i64> {
    let sql = format!("SELECT id FROM e WHERE {condition} ORDER BY id");
    let rows = db.execute_sql_params(&sql, params).unwrap_or_else(|e| panic!("{sql}: {e}")).rows;
    rows.iter()
        .map(|r| match r[0] {
            Value::Int64(n) => n,
            ref v => panic!("{v:?}"),
        })
        .collect()
}

fn text(db: &Db, expr: &str) -> String {
    let sql = format!("SELECT CAST({expr} AS TEXT)");
    match &db.execute_sql(&sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows[0][0] {
        Value::Text(s) => s.clone(),
        v => panic!("{sql}: {v:?}"),
    }
}

#[test]
fn a_condition_that_fails_is_an_error() {
    let db = db("errors");
    for sql in [
        "SELECT id FROM e WHERE nofn(id) = 1",
        "SELECT id FROM e WHERE nofn(id) = 1 ORDER BY id DESC",
        "SELECT id FROM e WHERE nofn(sal) = 1 ORDER BY sal",
        "SELECT e.id FROM e JOIN d ON e.d = d.id WHERE nofn(e.sal) = 1",
        "SELECT d.name, sum(e.sal) FROM e JOIN d ON e.d = d.id WHERE nofn(d.name) = 1 GROUP BY d.name",
        "SELECT x.id FROM (SELECT id FROM e) x WHERE nofn(x.id) = 1",
        "WITH x AS (SELECT id FROM e) SELECT id FROM x WHERE nofn(id) = 1",
        "SELECT id FROM e WHERE sal / 0 = 1 ORDER BY sal",
        "UPDATE e SET sal = 1 WHERE nofn(sal) = 1",
        "DELETE FROM e WHERE nofn(sal) = 1",
        "UPDATE e SET sal = 1 FROM d WHERE e.d = d.id AND nofn(e.sal) = 1",
        "DELETE FROM e USING d WHERE e.d = d.id AND nofn(e.sal) = 1",
    ] {
        assert!(db.execute_sql(sql).is_err(), "no error: {sql}");
        let mut conn = Connection::new(db.1.clone());
        conn.execute_sql("BEGIN").unwrap();
        assert!(conn.execute_sql(sql).is_err(), "no error in a transaction: {sql}");
        conn.execute_sql("ROLLBACK").unwrap();
    }
    assert_eq!(ids(&db, "sal > 0"), [1, 2, 3, 4]);
}

#[test]
fn any_and_all_compare_with_every_element() {
    let db = db("any");
    assert_eq!(ids(&db, "id = ANY(ARRAY[1,3])"), [1, 3]);
    assert_eq!(ids(&db, "id = ANY('{1,3}')"), [1, 3]);
    assert_eq!(ids(&db, "id = ANY('{1,3}'::int[])"), [1, 3]);
    assert_eq!(ids(&db, "sal = SOME(ARRAY[100,300])"), [1, 3]);
    assert_eq!(ids(&db, "n = ANY('{ali,\"can\",007}')"), [1, 3, 4]);
    assert_eq!(ids(&db, "n = ANY('{7}')"), [0i64; 0]);
    assert_eq!(ids(&db, "day = ANY('{2026-01-31,2026-03-15}')"), [1, 3]);
    assert_eq!(ids(&db, "id <> ALL(ARRAY[1,3])"), [2, 4]);
    assert_eq!(ids(&db, "id <> ALL('{1,3}')"), [2, 4]);
    assert_eq!(ids(&db, "sal > ALL(ARRAY[50,100])"), [2, 3]);
    assert_eq!(ids(&db, "sal < ANY('{60,150}')"), [1, 4]);
    assert_eq!(ids(&db, "id = ANY(ARRAY[d, 4])"), [1, 4]);
    assert_eq!(ids(&db, "id = ANY(SELECT id FROM d WHERE id > 1)"), [2, 3]);
    assert_eq!(ids(&db, "id <> ALL(SELECT id FROM d)"), [4]);
    // NULL and empty arrays
    assert_eq!(ids(&db, "id = ANY('{}')"), [0i64; 0]);
    assert_eq!(ids(&db, "id <> ALL('{}')"), [1, 2, 3, 4]);
    assert_eq!(ids(&db, "id = ANY('{1,NULL}')"), [1]);
    assert_eq!(ids(&db, "id <> ALL('{1,NULL}')"), [0i64; 0]);
    assert_eq!(ids(&db, "id = ANY(NULL)"), [0i64; 0]);
    // parameters, as drivers send them
    assert_eq!(ids_with(&db, "id = ANY($1)", &[Value::Text("{2,4}".into())]), [2, 4]);
    assert_eq!(ids_with(&db, "sal = ANY($1)", &[Value::Text("{200}".into())]), [2]);
    assert_eq!(ids_with(&db, "id = ANY($1) AND sal > $2", &[Value::Text("{2,4}".into()), Value::Int64(60)]), [2]);
    assert!(db.execute_sql("SELECT id FROM e WHERE id = ANY('{x}')").is_err());
    assert!(db.execute_sql("SELECT id FROM e WHERE id = ANY('1,2')").is_err());
    // changes
    db.execute_sql("UPDATE e SET sal = 1 WHERE id = ANY('{1,2}')").unwrap();
    assert_eq!(ids(&db, "sal = 1"), [1, 2]);
    db.execute_sql("DELETE FROM e WHERE id <> ALL(ARRAY[1,2])").unwrap();
    assert_eq!(ids(&db, "id > 0"), [1, 2]);
}

#[test]
fn intervals_move_dates_by_days_and_calendar_months() {
    let db = db("intervals");
    for (expr, want) in [
        ("'2026-01-31'::date + interval '1 day'", "2026-02-01 00:00:00"),
        ("'2026-01-31'::date + interval '1 month'", "2026-02-28 00:00:00"),
        ("interval '1 month' + '2026-01-31'::date", "2026-02-28 00:00:00"),
        ("'2024-02-29'::date - interval '1 year'", "2023-02-28 00:00:00"),
        ("'2026-03-31 10:00:00'::timestamp - interval '1 month'", "2026-02-28 10:00:00"),
        ("'2026-01-31 10:00:00'::timestamp + interval '1 month 2 hours'", "2026-02-28 12:00:00"),
        ("'2026-01-31'::date + 2 * interval '1 day'", "2026-02-02 00:00:00"),
        ("'2026-01-31'::date + (interval '1 month' + interval '1 day')", "2026-03-01 00:00:00"),
        ("'2025-12-15'::date + interval '1 month'", "2026-01-15 00:00:00"),
        ("'2026-01-31'::date + 1", "2026-02-01"),
        ("'2026-01-31'::date - 1", "2026-01-30"),
    ] {
        assert_eq!(text(&db, expr), want, "{expr}");
    }
    assert_eq!(ids(&db, "day + interval '1 month' = '2026-02-28 00:00:00'::timestamp"), [1]);
    assert_eq!(ids(&db, "day > '2026-02-10'::date - interval '1 month'"), [1, 3]);
    assert_eq!(ids(&db, "now() - interval '1 day' < now()"), [1, 2, 3, 4]);
}

#[test]
fn to_char_uses_the_format() {
    let db = db("to_char");
    let at = "'2026-05-07 15:04:09'::timestamp";
    for (format, want) in [
        ("YYYY-MM-DD", "2026-05-07"),
        ("DD.MM.YYYY HH24:MI:SS", "07.05.2026 15:04:09"),
        ("HH12:MI AM", "03:04 PM"),
        ("FMDD/FMMM/YY", "7/5/26"),
        ("Mon DD, YYYY", "May 07, 2026"),
        ("FMMonth YYYY", "May 2026"),
        ("Month|", "May      |"),
        ("Dy DDD Q", "Thu 127 2"),
        ("YYYY-MM-DD\"T\"HH24:MI", "2026-05-07T15:04"),
        ("YYYYMM", "202605"),
        ("YYYY-IW", "2026-19"),
    ] {
        let sql = format!("SELECT to_char({at}, '{format}')");
        assert_eq!(db.execute_sql(&sql).unwrap().rows[0][0], Value::Text(want.into()), "{format}");
    }
    let number = db.execute_sql("SELECT to_char(1234, 'FM9999.00')").unwrap();
    assert_eq!(number.rows[0][0], Value::Text("1234.00".into()));
}

#[test]
fn every_transaction_has_its_own_number() {
    let db = db("txid");
    let mut conn = Connection::new(db.1.clone());
    let numbers = |conn: &mut Connection| -> Vec<Value> { conn.execute_sql("SELECT txid_current(), txid_current()").unwrap().rows[0].to_vec() };
    let (a, b) = (numbers(&mut conn), numbers(&mut conn));
    assert!(matches!(a[0], Value::Int64(n) if n > 0), "{a:?}");
    assert!(a[0] == a[1] && b[0] == b[1] && a[0] != b[0], "{a:?} {b:?}");
    conn.execute_sql("BEGIN").unwrap();
    let (c, d) = (numbers(&mut conn), numbers(&mut conn));
    conn.execute_sql("COMMIT").unwrap();
    assert!(c == d && c[0] != b[0], "{c:?} {d:?}");
}
