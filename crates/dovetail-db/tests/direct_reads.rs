//! A prepared query for one row by its key does not run as other queries do. It must see the same.

use dovetail_common::Value;
use dovetail_db::connection::PreparedStatement;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn open(name: &str) -> (std::path::PathBuf, Arc<Database>) {
    let dir = std::env::temp_dir().join(format!("dovetail_direct_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    (dir, db)
}

fn int(v: i64) -> Value {
    Value::Int64(v)
}

const COLUMNS: &str = "id, n, f, t, d, b, day";

/// The direct way and a query with the same meaning that cannot take it.
fn both(c: &mut Connection, direct: &PreparedStatement, id: Value) -> Vec<Vec<Value>> {
    let a = c.execute_prepared(direct, &[id.clone()]).unwrap();
    let b = c.execute_sql_params(&format!("SELECT {COLUMNS} FROM a WHERE id = $1 AND (n IS NULL OR n = n)"), &[id.clone()]).unwrap();
    assert_eq!((&a.columns, &a.types, &a.rows), (&b.columns, &b.types, &b.rows), "{id:?}");
    let mut cursor = c.open_prepared_cursor(direct, &[id.clone()]).unwrap();
    assert_eq!((cursor.columns(), cursor.types()), (&a.columns[..], &a.types[..]));
    assert_eq!(cursor.next_chunk(0).unwrap(), a.rows, "{id:?}");
    a.rows
}

fn fill(c: &mut Connection) {
    c.execute_sql("CREATE TABLE a (id BIGINT PRIMARY KEY, n INT, f DOUBLE PRECISION, t TEXT, d NUMERIC(12, 2), b BOOLEAN, day DATE)").unwrap();
    c.execute_sql(
        "INSERT INTO a SELECT g, CASE WHEN g % 7 = 0 THEN NULL ELSE g END, g / 8.0,
             CASE g % 100 WHEN 3 THEN NULL WHEN 4 THEN repeat('long ', 9000) ELSE 'row ' || g END, g * 1.25, g % 2 = 0, DATE '2026-01-01' + g
         FROM generate_series(1, 2000) g",
    )
    .unwrap();
}

#[test]
fn rows_are_those_of_the_ordinary_way() {
    let (dir, db) = open("rows");
    let mut c = Connection::new(db.clone());
    fill(&mut c);
    let q = c.prepare(&format!("SELECT {COLUMNS} FROM a WHERE id = $1")).unwrap();
    for id in [1, 2, 3, 4, 7, 104, 5, 2000, 0, -1, 2001, i64::MAX, i64::MIN, 3] {
        assert_eq!(both(&mut c, &q, int(id)).len(), (1..=2000).contains(&id) as usize);
    }
    assert!(both(&mut c, &q, Value::Null).is_empty());

    let mut other = Connection::new(db.clone());
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        c.execute_sql(&format!("BEGIN ISOLATION LEVEL {level}")).unwrap();
        let before = both(&mut c, &q, int(5));
        other.execute_sql("UPDATE a SET n = n + 1000 WHERE id = 5").unwrap();
        other.execute_sql("DELETE FROM a WHERE id = 6").unwrap();
        let after = both(&mut c, &q, int(5));
        assert_eq!(before != after, level == "READ COMMITTED");
        assert_eq!(both(&mut c, &q, int(6)).len(), (level != "READ COMMITTED") as usize);
        // Its own changes, and their end.
        c.execute_sql("SAVEPOINT s").unwrap();
        c.execute_sql("UPDATE a SET t = 'mine' WHERE id = 8").unwrap();
        c.execute_sql("DELETE FROM a WHERE id = 9").unwrap();
        c.execute_sql("INSERT INTO a (id, t) VALUES (5000, 'new')").unwrap();
        assert_eq!(both(&mut c, &q, int(8))[0][3], Value::Text("mine".into()));
        assert!(both(&mut c, &q, int(9)).is_empty());
        assert_eq!(both(&mut c, &q, int(5000)).len(), 1);
        assert!(both(&mut other, &q, int(5000)).is_empty());
        c.execute_sql("ROLLBACK TO s").unwrap();
        assert_eq!(both(&mut c, &q, int(8))[0][3], Value::Text("row 8".into()));
        assert_eq!(both(&mut c, &q, int(9)).len(), 1);
        c.execute_sql("COMMIT").unwrap();
        other.execute_sql("INSERT INTO a (id, n) VALUES (6, 6)").unwrap();
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_changed_schema_is_noticed() {
    let (dir, db) = open("schema");
    let (mut c, mut other) = (Connection::new(db.clone()), Connection::new(db.clone()));
    c.execute_sql("CREATE TABLE a (id BIGINT PRIMARY KEY, t TEXT)").unwrap();
    c.execute_sql("INSERT INTO a VALUES (1, 'one'), (2, 'two')").unwrap();
    let q = c.prepare("SELECT t FROM a WHERE id = $1").unwrap();
    let all = c.prepare("SELECT * FROM a WHERE id = $1").unwrap();
    let mut get = |c: &mut Connection, id: i64| {
        c.execute_prepared(&all, &[int(id)]).unwrap();
        c.execute_prepared(&q, &[int(id)]).map(|r| r.rows.into_iter().map(|mut r| r.remove(0)).next()).map_err(|e| e.sqlstate().to_owned())
    };
    let text = |s: &str| Ok(Some(Value::Text(s.into())));
    for _ in 0..3 {
        assert_eq!(get(&mut c, 1), text("one"));
    }
    other.execute_sql("ALTER TABLE a ADD COLUMN x INT DEFAULT 7").unwrap();
    assert_eq!(get(&mut c, 1), text("one"));
    assert_eq!(c.execute_prepared(&all, &[int(1)]).unwrap().rows[0].len(), 3);
    other.execute_sql("TRUNCATE a").unwrap();
    assert_eq!(get(&mut c, 1), Ok(None));
    other.execute_sql("INSERT INTO a VALUES (1, 'again')").unwrap();
    assert_eq!(get(&mut c, 1), text("again"));
    db.vacuum().unwrap();
    assert_eq!(get(&mut c, 1), text("again"));
    // In a transaction, and undone.
    c.execute_sql("BEGIN").unwrap();
    c.execute_sql("TRUNCATE a").unwrap();
    assert_eq!(get(&mut c, 1), Ok(None));
    assert_eq!(get(&mut other, 9), Ok(None));
    c.execute_sql("ROLLBACK").unwrap();
    assert_eq!(get(&mut c, 1), text("again"));
    // Another table with this name.
    other.execute_sql("ALTER TABLE a RENAME TO old").unwrap();
    other.execute_sql("CREATE TABLE a (id BIGINT PRIMARY KEY, t TEXT)").unwrap();
    other.execute_sql("INSERT INTO a VALUES (1, 'other')").unwrap();
    assert_eq!(get(&mut c, 1), text("other"));
    other.execute_sql("CREATE SCHEMA s").unwrap();
    other.execute_sql("CREATE TABLE s.a (id BIGINT PRIMARY KEY, t TEXT)").unwrap();
    other.execute_sql("INSERT INTO s.a VALUES (1, 'in s')").unwrap();
    c.execute_sql("SET search_path = s, public").unwrap();
    assert_eq!(get(&mut c, 1), text("in s"));
    assert_eq!(get(&mut other, 1), text("other"));
    c.execute_sql("RESET search_path").unwrap();
    c.execute_sql("CREATE TEMP TABLE a (id BIGINT PRIMARY KEY, t TEXT)").unwrap();
    c.execute_sql("INSERT INTO a VALUES (1, 'temporary')").unwrap();
    assert_eq!(get(&mut c, 1), text("temporary"));
    assert_eq!(get(&mut other, 1), text("other"));
    c.execute_sql("DROP TABLE a").unwrap();
    assert_eq!(get(&mut c, 1), text("other"));
    other.execute_sql("DROP TABLE a").unwrap();
    let error = c.execute_prepared(&c.prepare("SELECT t FROM a WHERE id = $1").unwrap(), &[int(1)]).unwrap_err();
    assert_eq!(error.sqlstate(), "42P01");
    assert_eq!(c.execute_prepared(&q, &[int(1)]).unwrap_err().sqlstate(), "42P01");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_serializable_transaction_still_notes_what_it_reads() {
    let (dir, db) = open("skew");
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
    a.execute_sql("CREATE TABLE x (id BIGINT PRIMARY KEY, n BIGINT)").unwrap();
    a.execute_sql("INSERT INTO x VALUES (1, 1), (2, 1)").unwrap();
    let q = a.prepare("SELECT n FROM x WHERE id = $1").unwrap();
    a.execute_prepared(&q, &[int(1)]).unwrap();
    for c in [&mut a, &mut b] {
        c.execute_sql("BEGIN ISOLATION LEVEL SERIALIZABLE").unwrap();
    }
    a.execute_prepared(&q, &[int(2)]).unwrap();
    b.execute_prepared(&q, &[int(1)]).unwrap();
    let mut results = vec![a.execute_sql("UPDATE x SET n = 0 WHERE id = 1"), b.execute_sql("UPDATE x SET n = 0 WHERE id = 2")];
    results.extend([a.execute_sql("COMMIT"), b.execute_sql("COMMIT")]);
    assert!(results.iter().any(|r| r.as_ref().is_err_and(|e| e.sqlstate() == "40001")));
    let _ = std::fs::remove_dir_all(dir);
}

/// Rows that are changed, and tables that are emptied and filled in one transaction, are never missing
/// and never half done.
#[test]
fn next_to_writers_no_row_is_missing() {
    let (dir, db) = open("writers");
    let mut c = Connection::new(db.clone());
    c.execute_sql("CREATE TABLE a (id BIGINT PRIMARY KEY, n BIGINT, t TEXT)").unwrap();
    c.execute_sql("CREATE TABLE e (id BIGINT PRIMARY KEY, n BIGINT, t TEXT)").unwrap();
    for t in ["a", "e"] {
        c.execute_sql(&format!("INSERT INTO {t} SELECT g, 0, '0' FROM generate_series(1, 300) g")).unwrap();
    }
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for t in 0..3 {
            let (db, stop) = (db.clone(), &stop);
            scope.spawn(move || {
                let mut c = Connection::new(db);
                let queries = ["a", "e"].map(|t| c.prepare(&format!("SELECT id, n, t FROM {t} WHERE id = $1")).unwrap());
                let (mut i, mut last) = (t, vec![0; 301]);
                while !stop.load(Ordering::Relaxed) {
                    i += 1;
                    let id = i * 37 % 300 + 1;
                    let rows = c.execute_prepared(&queries[i as usize % 2], &[int(id)]).unwrap().rows;
                    assert_eq!(rows.len(), 1, "row {id} is missing");
                    let Value::Int64(n) = rows[0][1] else { panic!() };
                    assert_eq!((&rows[0][0], &rows[0][2]), (&int(id), &Value::Text(n.to_string())));
                    if i % 2 == 0 {
                        assert!(n >= last[id as usize], "an old value came back");
                        last[id as usize] = n;
                    }
                }
            });
        }
        let start = std::time::Instant::now();
        let mut n = 0;
        while start.elapsed().as_secs() < 4 {
            n += 1;
            c.execute_sql(&format!("UPDATE a SET n = {n}, t = '{n}' WHERE id % 3 = {}", n % 3)).unwrap();
            if n % 5 == 0 {
                c.execute_sql_batch(&format!("BEGIN; TRUNCATE e; INSERT INTO e SELECT g, {n}, '{n}' FROM generate_series(1, 300) g; COMMIT")).unwrap();
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    let _ = std::fs::remove_dir_all(dir);
}

/// `LIMIT` on a whole table has a short way too. The other query has the same meaning and cannot take it.
fn first(c: &mut Connection, limit: i64) -> Vec<Vec<Value>> {
    let fixed = c.prepare(&format!("SELECT t, id, n, d FROM a LIMIT {limit}")).unwrap();
    let given = c.prepare("SELECT t, id, n, d FROM a LIMIT $1").unwrap();
    let other = c.execute_sql(&format!("SELECT t, id, n, d FROM a WHERE id IS NOT NULL AND (n IS NULL OR n = n) ORDER BY id LIMIT {limit}")).unwrap();
    for _ in 0..3 {
        let a = c.execute_prepared(&fixed, &[]).unwrap();
        let b = c.execute_prepared(&given, &[int(limit)]).unwrap();
        assert_eq!((&a.columns, &a.types, &a.rows), (&other.columns, &other.types, &other.rows), "{limit}");
        assert_eq!(b.rows, other.rows, "{limit}");
        let (mut cursor, mut rows) = (c.open_prepared_cursor(&fixed, &[]).unwrap(), vec![]);
        loop {
            let chunk = cursor.next_chunk(0).unwrap();
            if chunk.is_empty() {
                break;
            }
            rows.extend(chunk);
        }
        assert_eq!(rows, other.rows, "{limit}");
    }
    other.rows
}

#[test]
fn the_first_rows_are_those_of_the_ordinary_way() {
    let (dir, db) = open("first");
    let mut c = Connection::new(db.clone());
    let mut other = Connection::new(db.clone());
    c.execute_sql("CREATE TABLE a (id BIGINT PRIMARY KEY, n INT, f DOUBLE PRECISION, t TEXT, d NUMERIC(12, 2), b BOOLEAN, day DATE)").unwrap();
    assert!(first(&mut c, 10).is_empty());
    c.execute_sql("DROP TABLE a").unwrap();
    fill(&mut c);
    for limit in [1, 2, 10, 99, 100, 101, 1999, 2000, 5000, 0] {
        assert_eq!(first(&mut c, limit).len() as i64, limit.min(2000));
    }
    assert_eq!(c.execute_sql("SELECT id FROM a LIMIT -1").unwrap_err().sqlstate(), "2201W");
    let q = c.prepare("SELECT id FROM a LIMIT $1").unwrap();
    assert_eq!(c.execute_prepared(&q, &[int(5)]).unwrap().rows.len(), 5);
    assert_eq!(c.execute_prepared(&q, &[int(-1)]).unwrap_err().sqlstate(), "2201W");
    assert_eq!(c.execute_prepared(&q, &[Value::Null]).unwrap().rows.len(), 2000);

    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        c.execute_sql(&format!("BEGIN ISOLATION LEVEL {level}")).unwrap();
        let before = first(&mut c, 20);
        other.execute_sql("UPDATE a SET n = n + 1000 WHERE id < 6").unwrap();
        other.execute_sql("DELETE FROM a WHERE id = 7").unwrap();
        other.execute_sql("INSERT INTO a (id, t) VALUES (-5, 'before all')").unwrap();
        assert_eq!(first(&mut c, 20) != before, level == "READ COMMITTED", "{level}");
        // Its own changes, and their end.
        c.execute_sql("SAVEPOINT s").unwrap();
        let before = first(&mut c, 20);
        c.execute_sql("UPDATE a SET t = 'mine' WHERE id = 9").unwrap();
        c.execute_sql("DELETE FROM a WHERE id = 10").unwrap();
        c.execute_sql("INSERT INTO a (id, t) VALUES (-9, 'new')").unwrap();
        assert_eq!(first(&mut c, 20)[0][1], int(-9));
        assert_ne!(first(&mut other, 20)[0][1], int(-9));
        c.execute_sql("ROLLBACK TO s").unwrap();
        assert_eq!(first(&mut c, 20), before);
        c.execute_sql("COMMIT").unwrap();
        other.execute_sql("DELETE FROM a WHERE id = -5").unwrap();
        other.execute_sql("INSERT INTO a (id, n) VALUES (7, 7)").unwrap();
    }

    // Many deleted rows at the beginning.
    other.execute_sql("DELETE FROM a WHERE id < 1900").unwrap();
    assert_eq!(first(&mut c, 10)[0][1], int(1900));
    other.execute_sql("TRUNCATE a").unwrap();
    assert!(first(&mut c, 10).is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// Transfers between the first rows: no row is missing or twice, and the sum of all is always the same.
#[test]
fn the_first_rows_next_to_writers_are_one_state() {
    let (dir, db) = open("first_writers");
    let mut c = Connection::new(db.clone());
    // Several pages, so that rows change between them.
    c.execute_sql("CREATE TABLE a (id BIGINT PRIMARY KEY, n BIGINT, t TEXT)").unwrap();
    c.execute_sql("INSERT INTO a SELECT g, 100, repeat(md5(g::text), 20) FROM generate_series(1, 100) g").unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..3 {
            let (db, stop) = (db.clone(), &stop);
            scope.spawn(move || {
                let mut c = Connection::new(db);
                let q = c.prepare("SELECT id, n, t FROM a LIMIT 100").unwrap();
                while !stop.load(Ordering::Relaxed) {
                    let rows = c.execute_prepared(&q, &[]).unwrap().rows;
                    let ids: Vec<Value> = rows.iter().map(|r| r[0].clone()).collect();
                    assert_eq!(ids, (1..=100).map(int).collect::<Vec<_>>());
                    let sum: i64 = rows.iter().map(|r| if let Value::Int64(n) = r[1] { n } else { panic!() }).sum();
                    assert_eq!(sum, 10_000);
                }
            });
        }
        let start = std::time::Instant::now();
        let mut i = 0;
        while start.elapsed().as_secs() < 4 {
            i += 1;
            let (from, to) = (i * 37 % 100 + 1, i * 61 % 100 + 1);
            c.execute_sql_batch(&format!("BEGIN; UPDATE a SET n = n - 1 WHERE id = {from}; UPDATE a SET n = n + 1 WHERE id = {to}; COMMIT")).unwrap();
            if i % 20 == 0 {
                c.execute_sql_batch(&format!("BEGIN; DELETE FROM a WHERE id = {from}; INSERT INTO a SELECT {from}, 10000 - sum(n), 'again' FROM a; COMMIT")).unwrap();
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    let _ = std::fs::remove_dir_all(dir);
}
