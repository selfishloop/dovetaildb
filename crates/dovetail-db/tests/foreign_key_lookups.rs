//! Foreign keys find rows directly or with plans that the session keeps. Neither may survive a change of
//! the tables that makes it wrong.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

fn open(name: &str) -> (std::path::PathBuf, Arc<Database>) {
    let dir = std::env::temp_dir().join(format!("dovetail_fk_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    (dir, db)
}

fn code(c: &mut Connection, sql: &str) -> String {
    c.execute_sql(sql).map_or_else(|e| e.sqlstate().to_owned(), |_| "ok".into())
}

#[test]
fn kept_lookups_follow_the_tables() {
    let (dir, db) = open("kept");
    let mut c = Connection::new(db.clone());
    c.execute_sql(
        "CREATE TABLE p (id INT PRIMARY KEY, code TEXT UNIQUE, a INT, b INT, UNIQUE (a, b));
         CREATE TABLE k (id INT PRIMARY KEY, pid BIGINT REFERENCES p, code TEXT REFERENCES p (code) ON DELETE CASCADE, a INT, b INT,
                         FOREIGN KEY (a, b) REFERENCES p (a, b) ON UPDATE CASCADE);
         INSERT INTO p SELECT g, 'c' || g, g % 10, g FROM generate_series(1, 100) g",
    )
    .unwrap();
    for i in 1..=50 {
        assert_eq!(code(&mut c, &format!("INSERT INTO k VALUES ({i}, {i}, 'c{i}', {} , {i})", i % 10)), "ok");
    }
    for bad in ["(900, 101, NULL, NULL, NULL)", "(900, NULL, 'x', NULL, NULL)", "(900, NULL, NULL, 1, 2)", "(900, 5000000000, NULL, NULL, NULL)"] {
        assert_eq!(code(&mut c, &format!("INSERT INTO k VALUES {bad}")), "23503", "{bad}");
    }
    assert_eq!(code(&mut c, "INSERT INTO k VALUES (900, NULL, NULL, 1, NULL)"), "ok");
    // Another definition of the parent, without the index that the lookup used before.
    c.execute_sql("ALTER TABLE k DROP CONSTRAINT k_code_fkey; ALTER TABLE p DROP CONSTRAINT p_code_key; ALTER TABLE p ADD COLUMN z INT").unwrap();
    c.execute_sql("CREATE UNIQUE INDEX p_code ON p (code)").unwrap();
    c.execute_sql("ALTER TABLE k ADD FOREIGN KEY (code) REFERENCES p (code) ON DELETE SET NULL").unwrap();
    assert_eq!(code(&mut c, "INSERT INTO k VALUES (901, NULL, 'c77', NULL, NULL)"), "ok");
    assert_eq!(code(&mut c, "INSERT INTO k VALUES (902, NULL, 'c777', NULL, NULL)"), "23503");
    assert_eq!(code(&mut c, "DELETE FROM p WHERE id = 77"), "ok");
    assert_eq!(c.execute_sql("SELECT code FROM k WHERE id = 901").unwrap().rows, [[Value::Null]]);
    assert_eq!(code(&mut c, "DELETE FROM p WHERE id = 7"), "23503");
    assert_eq!(code(&mut c, "UPDATE p SET a = 55 WHERE id = 7"), "ok");
    assert_eq!(c.execute_sql("SELECT a FROM k WHERE id = 7").unwrap().rows, [[Value::Int64(55)]]);
    // The same names, but other tables.
    c.execute_sql("DROP TABLE k; DROP TABLE p; CREATE TABLE p (x INT, id INT PRIMARY KEY); CREATE TABLE k (id INT PRIMARY KEY, pid INT REFERENCES p)").unwrap();
    assert_eq!(code(&mut c, "INSERT INTO k VALUES (1, 1)"), "23503");
    assert_eq!(code(&mut c, "INSERT INTO p VALUES (5, 1); INSERT INTO k VALUES (1, 1)"), "ok");
    drop((c, db));
    let _ = std::fs::remove_dir_all(dir);
}

/// Many rows are deleted and followed together. The same must be left as if they went one by one.
#[test]
fn many_rows_go_like_single_ones() {
    let (dir, db) = open("many");
    let (mut c, mut old) = (Connection::new(db.clone()), Connection::new(db.clone()));
    let setup = "CREATE SCHEMA S; SET search_path = S;
         CREATE TABLE p (id INT PRIMARY KEY, code TEXT UNIQUE, a INT, b INT, up INT REFERENCES p ON DELETE CASCADE, UNIQUE (a, b));
         CREATE INDEX ON p (up); CREATE INDEX ON p (a) WHERE a > 3;
         CREATE TABLE k (id INT PRIMARY KEY, pid BIGINT REFERENCES p ON DELETE CASCADE, code TEXT REFERENCES p (code) ON DELETE CASCADE, u TEXT UNIQUE);
         CREATE INDEX ON k (pid); CREATE INDEX ON k (upper(u), pid);
         CREATE TABLE deep (id INT PRIMARY KEY, k INT REFERENCES k ON DELETE CASCADE, doc JSONB); CREATE INDEX ON deep USING gin (doc);
         CREATE TABLE n (id INT PRIMARY KEY, pid INT REFERENCES p ON DELETE SET NULL, d INT DEFAULT 1 REFERENCES p ON DELETE SET DEFAULT);
         CREATE TABLE two (id INT PRIMARY KEY, a INT, b INT, FOREIGN KEY (a, b) REFERENCES p (a, b) ON DELETE CASCADE);
         CREATE TABLE log (t INT); CREATE TABLE seen (id INT PRIMARY KEY, pid INT REFERENCES p ON DELETE CASCADE);
         CREATE TRIGGER gone AFTER DELETE ON seen FOR EACH ROW BEGIN INSERT INTO S.log VALUES (OLD.id); END;
         INSERT INTO p SELECT g, 'c' || g, g % 10, g, CASE WHEN g > 4000 THEN g / 2 END FROM generate_series(1, 6000) g;
         INSERT INTO k SELECT g, g % 6000 + 1, CASE WHEN g % 3 = 0 THEN 'c' || (g % 6000 + 1) END, 'u' || g FROM generate_series(1, 9000) g;
         INSERT INTO deep SELECT g, g, jsonb_build_object('g', g % 7) FROM generate_series(1, 9000) g;
         INSERT INTO n SELECT g, g, 1 FROM generate_series(1, 6000, 5) g;
         INSERT INTO two SELECT g, g % 10, g FROM generate_series(1, 6000, 3) g;
         INSERT INTO seen SELECT g, g FROM generate_series(1, 6000, 4) g;";
    for schema in ["many", "single"] {
        for sql in setup.replace("SCHEMA S", &format!("SCHEMA {schema}")).replace("= S;", &format!("= {schema};")).replace("S.log", &format!("{schema}.log")).split_inclusive(";\n") {
            c.execute_sql_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
    let everything = |c: &mut Connection, schema: &str| -> Vec<Vec<Vec<Value>>> {
        let tables = ["p", "k", "deep", "n", "two", "seen", "log"].map(|t| format!("SELECT * FROM {schema}.{t} ORDER BY 1"));
        let lookups = [
            format!("SELECT id FROM {schema}.k WHERE upper(u) = 'U17' OR pid IN (18, 33, 5000) ORDER BY 1"),
            format!("SELECT id FROM {schema}.k WHERE upper(u) = 'U17'"),
            format!("SELECT id FROM {schema}.p WHERE a = 7 AND a > 3 ORDER BY 1"),
            format!("SELECT id FROM {schema}.deep WHERE doc @> '{{\"g\": 3}}' ORDER BY 1"),
        ];
        tables.iter().chain(&lookups).map(|sql| c.execute_sql(sql).unwrap().rows).collect()
    };
    let before = everything(&mut c, "many");
    assert_eq!(before, everything(&mut c, "single"));
    old.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
    assert_eq!(everything(&mut old, "many"), before);
    // Undone, as a whole and up to a savepoint.
    c.execute_sql_batch("BEGIN; DELETE FROM many.k WHERE id < 100; SAVEPOINT a; DELETE FROM many.p WHERE id % 3 = 2; ROLLBACK TO a").unwrap();
    assert_eq!(number(&mut c, "SELECT count(*) FROM many.k"), 8901);
    c.execute_sql("ROLLBACK").unwrap();
    assert_eq!(everything(&mut c, "many"), before);
    c.execute_sql("DELETE FROM many.p WHERE id % 3 = 2").unwrap();
    for id in (1..=6000).filter(|id| id % 3 == 2) {
        c.execute_sql(&format!("DELETE FROM single.p WHERE id = {id}")).unwrap();
    }
    let after = everything(&mut c, "many");
    assert_ne!(after, before);
    for (i, (many, single)) in after.iter().zip(everything(&mut c, "single")).enumerate() {
        let differs = many.iter().find(|row| !single.contains(row)).or_else(|| single.iter().find(|row| !many.contains(row)));
        assert!(differs.is_none() && many.len() == single.len(), "part {i}: {} and {} rows, {differs:?}", many.len(), single.len());
    }
    assert_eq!(everything(&mut old, "many"), before);
    old.execute_sql("COMMIT").unwrap();
    // Unique values are free again, and the parents of new rows are gone.
    assert_eq!(code(&mut c, "INSERT INTO many.p VALUES (2, 'c2', 2, 2, NULL)"), "ok");
    assert_eq!(code(&mut c, "INSERT INTO many.k VALUES (90001, 5, NULL, 'x')"), "23503");
    // Those that refuse name the first row, and leave everything.
    c.execute_sql_batch("CREATE TABLE q (id INT PRIMARY KEY); INSERT INTO q SELECT generate_series(1, 5000);
         CREATE TABLE r (id INT PRIMARY KEY, q INT REFERENCES q, s INT REFERENCES q DEFERRABLE INITIALLY DEFERRED); INSERT INTO r VALUES (1, 4000, NULL), (2, 3000, NULL), (3, NULL, 10)").unwrap();
    let error = c.execute_sql("DELETE FROM q WHERE id > 100").unwrap_err().to_string();
    assert!(error.contains("violates foreign key constraint \"r_q_fkey\" on table \"r\""), "{error}");
    assert_eq!(number(&mut c, "SELECT count(*) FROM q"), 5000);
    assert_eq!(code(&mut c, "DELETE FROM q WHERE id BETWEEN 100 AND 2000"), "ok");
    assert_eq!(code(&mut c, "DELETE FROM q WHERE id < 50"), "23503");
    c.execute_sql_batch("BEGIN; DELETE FROM q WHERE id < 50; DELETE FROM r WHERE id = 3; COMMIT").unwrap();
    assert_eq!(number(&mut c, "SELECT count(*) FROM q"), 3050);
    assert_eq!(c.execute_sql("PRAGMA integrity_check").unwrap().rows, [[Value::Text("ok".into())]]);
    drop((c, old, db));
    let _ = std::fs::remove_dir_all(dir);
}

fn number(c: &mut Connection, sql: &str) -> i64 {
    match c.execute_sql(sql).unwrap().rows[0][0] {
        Value::Int64(n) => n,
        ref other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn others_do_not_see_a_parent_too_early_or_too_late() {
    let (dir, db) = open("others");
    db.execute_sql("CREATE TABLE p (id INT PRIMARY KEY); CREATE TABLE k (id INT PRIMARY KEY, pid INT REFERENCES p); INSERT INTO p VALUES (1)").unwrap();
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
    // Own rows count, those of others only once they are committed.
    a.execute_sql("BEGIN; INSERT INTO p VALUES (2); INSERT INTO k VALUES (2, 2)").unwrap();
    assert_eq!(code(&mut b, "INSERT INTO k VALUES (3, 2)"), "23503");
    a.execute_sql("COMMIT").unwrap();
    assert_eq!(code(&mut b, "INSERT INTO k VALUES (3, 2)"), "ok");
    // A row that was committed after the snapshot counts too, as in PostgreSQL.
    b.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT * FROM p").unwrap();
    a.execute_sql("INSERT INTO p VALUES (4)").unwrap();
    assert_eq!(code(&mut b, "INSERT INTO k VALUES (4, 4)"), "ok");
    b.execute_sql("COMMIT").unwrap();
    // One that is gone does not.
    a.execute_sql("BEGIN; DELETE FROM k; DELETE FROM p WHERE id = 1").unwrap();
    assert_eq!(code(&mut a, "INSERT INTO k VALUES (9, 1)"), "23503");
    a.execute_sql("ROLLBACK").unwrap();
    assert_eq!(code(&mut a, "INSERT INTO k VALUES (9, 1)"), "ok");
    drop((a, b, db));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn views_check_many_rows_at_once() {
    let (dir, db) = open("views");
    let mut c = Connection::new(db.clone());
    c.execute_sql(
        "CREATE TABLE t (id INT PRIMARY KEY, v INT, w INT, s TEXT); INSERT INTO t SELECT g, g % 100, g, 's' || g FROM generate_series(1, 5000) g;
         CREATE VIEW low AS SELECT * FROM t WHERE v < 90 AND w > 0 WITH CHECK OPTION;
         CREATE VIEW inner_low AS SELECT id, v, s FROM low WHERE s <> 'bad' WITH LOCAL CHECK OPTION",
    )
    .unwrap();
    assert_eq!(c.execute_sql("UPDATE low SET v = v + 1 WHERE v < 80").unwrap().rows_affected, 4000);
    assert_eq!(code(&mut c, "UPDATE low SET v = v + 5"), "44000");
    assert_eq!(code(&mut c, "UPDATE low SET w = 10 - id WHERE id < 20"), "44000");
    assert_eq!(code(&mut c, "UPDATE low SET v = NULL"), "44000");
    assert_eq!(code(&mut c, "UPDATE inner_low SET s = 'bad' WHERE id > 100"), "44000");
    assert_eq!(code(&mut c, "UPDATE inner_low SET v = 90"), "44000");
    // Nothing is left of what failed.
    let sums = c.execute_sql("SELECT sum(v), sum(w), count(*) FILTER (WHERE s = 'bad') FROM t").unwrap().rows;
    assert_eq!(format!("{sums:?}"), format!("{:?}", c.execute_sql("SELECT 50 * 4950 + 4000, 12502500, 0").unwrap().rows));
    assert_eq!(c.execute_sql("UPDATE inner_low SET s = s || '!', v = 0").unwrap().rows_affected, 4500);
    assert_eq!(c.execute_sql("SELECT count(*) FROM t WHERE s LIKE '%!' AND v = 0").unwrap().rows, [[Value::Int64(4500)]]);
    drop((c, db));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn no_child_is_left_without_its_parent_by_several_writers() {
    let (dir, db) = open("race");
    db.execute_sql(
        "CREATE TABLE p (id INT PRIMARY KEY, v INT);
         CREATE TABLE k (id SERIAL PRIMARY KEY, pid INT NOT NULL REFERENCES p);
         CREATE INDEX k_pid ON k (pid);
         INSERT INTO p SELECT g, 0 FROM generate_series(1, 20) g",
    )
    .unwrap();
    // Each parent is deleted, inserted, changed and referred to by all of them, also in transactions that end
    // with ROLLBACK.
    let done: Vec<[u32; 4]> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..4u64)
            .map(|t| {
                let db = db.clone();
                scope.spawn(move || {
                    let mut c = Connection::new(db);
                    let (mut random, mut done) = (t * 7919 + 1, [0u32; 4]);
                    let mut next = |n: u64| {
                        random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                        (random >> 33) % n
                    };
                    for _ in 0..1500 {
                        let (id, what, in_txn, keep) = (next(20) + 1, next(4) as usize, next(3) == 0, next(4) != 0);
                        if in_txn {
                            c.execute_sql("BEGIN").unwrap();
                        }
                        let result = match what {
                            0 => code(&mut c, &format!("INSERT INTO k (pid) VALUES ({id})")),
                            1 => code(&mut c, &format!("DELETE FROM p WHERE id = {id}")),
                            2 => code(&mut c, &format!("INSERT INTO p VALUES ({id}, 1)")),
                            _ => match code(&mut c, &format!("DELETE FROM k WHERE pid = {id}")).as_str() {
                                "ok" => code(&mut c, &format!("UPDATE p SET v = v + 1 WHERE id = {id}")),
                                other => other.to_owned(),
                            },
                        };
                        assert!(["ok", "23503", "23505", "40001", "40P01", "55P03"].contains(&&result[..]), "{what}: {result}");
                        done[what] += (result == "ok") as u32;
                        if in_txn {
                            c.execute_sql(if keep && result == "ok" { "COMMIT" } else { "ROLLBACK" }).unwrap();
                        }
                    }
                    done
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    for what in 0..4 {
        assert!(done.iter().map(|d| d[what]).sum::<u32>() > 100, "{done:?}");
    }
    let mut c = Connection::new(db.clone());
    let lost = c.execute_sql("SELECT count(*) FROM k WHERE pid NOT IN (SELECT id FROM p)").unwrap().rows;
    assert_eq!(lost, [[Value::Int64(0)]]);
    // Nothing is held any more.
    assert_eq!(code(&mut c, "DELETE FROM k; DELETE FROM p"), "ok");
    drop((c, db));
    let _ = std::fs::remove_dir_all(dir);
}
