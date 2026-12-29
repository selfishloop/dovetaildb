//! Values that are too long for an index are in it with their start and a hash. Every answer is compared
//! with that of a table without indexes.

use std::sync::{Arc, Barrier};

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

fn folder(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dovetail_long_values_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(c: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    c.execute_sql(sql).unwrap_or_else(|e| panic!("{e}: {}", &sql[..sql.len().min(300)])).rows
}

fn is_sound(c: &mut Connection) {
    assert_eq!(run(c, "PRAGMA integrity_check"), [[Value::Text("ok".into())]]);
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    /// Few starts and ends, of lengths around those from which on values are shortened.
    fn text(&mut self) -> String {
        let start = ["a", "ab", "b", "é"][self.below(4) as usize];
        let len = [1, 600, 640, 980, 986, 987, 988, 998, 999, 1000, 1001, 2030, 2047, 2048, 5000, 40000][self.below(16) as usize];
        let end = ["", "a", "b", "~"][self.below(4) as usize];
        format!("{}{end}", start.repeat(len))
    }
}

#[test]
fn answers_are_those_of_a_table_without_indexes() {
    let dir = folder("answers");
    let path = dir.join("x.db");
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let open = || Connection::new(Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap()));
    let mut c = open();
    run(&mut c, "CREATE TABLE t (id int PRIMARY KEY, a text, b text, n int, d jsonb)");
    run(&mut c, "CREATE TABLE plain (id int PRIMARY KEY, a text, b text, n int, d jsonb)");
    run(&mut c, "CREATE INDEX t_a ON t (a)");
    run(&mut c, "CREATE INDEX t_nab ON t (n, a, b)");
    run(&mut c, "CREATE INDEX t_d ON t ((d->>'k'))");
    let mut used = 0;
    for round in 0..6 {
        for i in 0..60 {
            let (a, b, n) = (random.text(), random.text(), random.below(3));
            let id = random.below(150);
            for table in ["t", "plain"] {
                run(&mut c, &match i % 6 {
                    0 => format!("DELETE FROM {table} WHERE id = {id}"),
                    1 => format!("UPDATE {table} SET a = '{a}' WHERE id = {id}"),
                    _ => format!(
                        "INSERT INTO {table} VALUES ({id}, '{a}', '{b}', {n}, '{{\"k\": \"{b}\"}}')
                         ON CONFLICT (id) DO UPDATE SET a = excluded.a, b = excluded.b, n = excluded.n, d = excluded.d"
                    ),
                });
            }
        }
        if round == 2 {
            run(&mut c, "REINDEX TABLE t");
        }
        if round == 4 {
            drop(c);
            c = open();
        }
        for _ in 0..80 {
            let (a, b, n) = (random.text(), random.text(), random.below(3));
            let sign = ["=", "<", "<=", ">", ">="][random.below(5) as usize];
            for condition in [
                format!("a {sign} '{a}'"),
                format!("a > '{a}' AND a {sign} '{b}'"),
                format!("n = {n} AND a {sign} '{a}'"),
                format!("n = {n} AND a = '{a}' AND b {sign} '{b}'"),
                format!("a IN ('{a}', '{b}')"),
                format!("d->>'k' = '{b}'"),
            ] {
                let ids = |c: &mut Connection, table: &str| run(c, &format!("SELECT id FROM {table} WHERE {condition} ORDER BY id"));
                assert_eq!(ids(&mut c, "t"), ids(&mut c, "plain"), "{}", &condition[..60.min(condition.len())].escape_debug());
                let plan = run(&mut c, &format!("EXPLAIN SELECT id FROM t WHERE {condition}"));
                used += format!("{plan:?}").contains("Index") as u32;
            }
        }
        is_sound(&mut c);
    }
    assert!(used > 500, "{used}");
    drop(c);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unique_values_of_any_length_with_writers_at_the_same_time() {
    let dir = folder("unique");
    let db = Arc::new(Database::open(dir.join("x.db"), DatabaseOptions::default()).unwrap());
    let mut c = Connection::new(db.clone());
    run(&mut c, "CREATE TABLE t (id serial PRIMARY KEY, a text UNIQUE)");
    let start = Arc::new(Barrier::new(4));
    let writers: Vec<_> = (0..4).map(|_| {
        let (db, start) = (db.clone(), start.clone());
        std::thread::spawn(move || {
            let mut c = Connection::new(db);
            start.wait();
            // The same for all, and different only at the end.
            (0..100).filter(|i| c.execute_sql(&format!("INSERT INTO t (a) VALUES (repeat('k', 3000) || {i})")).is_ok()).count()
        })
    }).collect();
    let written: usize = writers.into_iter().map(|w| w.join().unwrap()).sum();
    assert_eq!(written, 100);
    assert_eq!(run(&mut c, "SELECT count(*), count(DISTINCT a) FROM t"), [[Value::Int64(100), Value::Int64(100)]]);
    is_sound(&mut c);
    drop(c);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_open_transaction_reads_its_rows_after_reindex() {
    let dir = folder("reindex");
    let path = dir.join("x.db");
    let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
    run(&mut a, "CREATE TABLE t (id int PRIMARY KEY, a text UNIQUE, n int)");
    run(&mut a, "CREATE TABLE other (id int)");
    run(&mut a, "INSERT INTO t SELECT i, repeat('v', 1500) || i, i FROM generate_series(1, 500) i");
    run(&mut b, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    run(&mut b, "SELECT count(*) FROM other");
    run(&mut a, "UPDATE t SET a = 'new' || id WHERE id <= 250");
    run(&mut a, "REINDEX TABLE t");
    let find = "SELECT id FROM t WHERE a = repeat('v', 1500) || 7";
    assert_eq!(run(&mut b, find), [[Value::Int64(7)]]);
    assert_eq!(run(&mut b, "SELECT id FROM t WHERE a = 'new7'"), Vec::<Vec<Value>>::new());
    run(&mut b, "COMMIT");
    assert_eq!(run(&mut b, find), Vec::<Vec<Value>>::new());
    assert_eq!(run(&mut b, "SELECT id FROM t WHERE a = 'new7'"), [[Value::Int64(7)]]);
    assert_eq!(b.execute_sql("INSERT INTO t VALUES (900, 'new8')").unwrap_err().sqlstate(), "23505");

    // The pages of the old indexes are used again.
    run(&mut a, "CHECKPOINT");
    let size = |a: &mut Connection| run(a, "SELECT pg_database_size(current_database())")[0][0].clone();
    for _ in 0..5 {
        run(&mut a, "REINDEX TABLE t");
        run(&mut a, "CHECKPOINT");
    }
    let before = size(&mut a);
    for _ in 0..20 {
        run(&mut a, "REINDEX TABLE t");
        run(&mut a, "CHECKPOINT");
    }
    assert_eq!(size(&mut a), before);
    is_sound(&mut a);
    drop((a, b, db));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Entries for texts of seven letters are packed closely in an index. Others found no room next to many of them.
#[test]
fn a_new_state_next_to_many_equal_ones() {
    let dir = folder("states");
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    let mut c = Connection::new(db.clone());
    run(&mut c, "CREATE TABLE orders (id INT PRIMARY KEY, state TEXT, code TEXT)");
    run(&mut c, "INSERT INTO orders SELECT g, CASE WHEN g % 3 = 0 THEN 'SHIPPED' ELSE 'PENDING' END, 'SIP0' || chr(65 + g / 676) || chr(65 + g / 26 % 26) || chr(65 + g % 26) FROM generate_series(1, 9000) g");
    run(&mut c, "CREATE INDEX ON orders (state); CREATE UNIQUE INDEX ON orders (code)");
    for (id, state, code) in [(10000, "OPEN", "SIP0BMM-A"), (10001, "PAID", "SIP0D"), (10002, "RETURNED", "SIP0JJ/2026"), (10003, "ZZ", "A"), (10004, "", "Z-100")] {
        run(&mut c, &format!("INSERT INTO orders VALUES ({id}, '{state}', '{code}')"));
        assert_eq!(run(&mut c, &format!("SELECT id FROM orders WHERE code = '{code}'")), [[Value::Int64(id)]]);
        assert_eq!(run(&mut c, &format!("SELECT id FROM orders WHERE state = '{state}'")), [[Value::Int64(id)]]);
    }
    run(&mut c, "UPDATE orders SET state = 'DELIVERED' WHERE id % 500 = 0");
    assert_eq!(run(&mut c, "SELECT count(*) FROM orders WHERE state = 'DELIVERED'"), [[Value::Int64(19)]]);
    is_sound(&mut c);
    drop((c, db));
    let _ = std::fs::remove_dir_all(&dir);
}
