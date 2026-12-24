//! Random transactions with savepoints, next to a simple model of the table: what is undone must be gone,
//! with its locks, and what is committed must be there, also after the database was opened again.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

type Rows = BTreeMap<i64, (i64, String)>;

struct Random(u64);

impl Random {
    fn below(&mut self, n: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as i64
    }
}

fn open(path: &PathBuf, checkpoints: bool) -> Arc<Database> {
    let threshold = if checkpoints { DatabaseOptions::default().wal_checkpoint_threshold_bytes } else { 0 };
    // Few pages, so that large transactions do not fit.
    let options = DatabaseOptions { buffer_pool_pages: 64, wal_checkpoint_threshold_bytes: threshold, ..DatabaseOptions::default() };
    Arc::new(Database::open(path, options).unwrap())
}

fn new_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dovetail_model_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("db")
}

fn rows(c: &mut Connection) -> Rows {
    let found = c.execute_sql("SELECT id, v, t FROM w ORDER BY id").unwrap().rows;
    let row = |r: Vec<Value>| match &r[..] {
        [Value::Int64(id), Value::Int64(v), Value::Text(t)] => (*id, (*v, t.clone())),
        other => panic!("{other:?}"),
    };
    found.into_iter().map(row).collect()
}

fn check(c: &mut Connection, model: &Rows, what: &str) {
    let found = rows(c);
    assert_eq!(found.len(), model.len(), "{what}");
    if let Some((a, b)) = found.iter().zip(model).find(|(a, b)| a != b) {
        panic!("{what}: {a:?} instead of {b:?}");
    }
    // The same through an index, if there is one.
    for v in 0..3 {
        let sql = format!("SELECT count(*) FROM w WHERE v = {v}");
        let count = model.values().filter(|row| row.0 == v).count() as i64;
        assert_eq!(c.execute_sql(&sql).unwrap().rows, vec![vec![Value::Int64(count)]], "{what}: {sql}");
    }
}

/// One random statement, in the database and in the model.
fn change(c: &mut Connection, model: &mut Rows, r: &mut Random, next: &mut i64) {
    let mut run = |sql: String, expected: usize| {
        let result = c.execute_sql(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(result.rows_affected as usize, expected, "{sql}");
    };
    let id = r.below(*next + 5);
    match r.below(10) {
        // Neighbours, one statement each.
        0..=2 => {
            for _ in 0..r.below(100) {
                run(format!("INSERT INTO w VALUES ({next}, {}, 'one')", *next % 7), 1);
                model.insert(*next, (*next % 7, "one".into()));
                *next += 1;
            }
        }
        3 => {
            let count = r.below(3000);
            let last = *next + count - 1;
            run(format!("INSERT INTO w SELECT g, g % 5, 'many ' || g FROM generate_series({next}, {last}) g"), count as usize);
            (*next..=last).for_each(|g| drop(model.insert(g, (g % 5, format!("many {g}")))));
            *next = last + 1;
        }
        4 => {
            let expected = model.contains_key(&id) as usize;
            run(format!("UPDATE w SET v = v + 1 WHERE id = {id}"), expected);
            model.entry(id).and_modify(|row| row.0 += 1);
        }
        5 => {
            let is_there = model.get(&id).is_some_and(|row| row.0 < 4);
            run(format!("DELETE FROM w WHERE id = {id} AND v < 4"), is_there as usize);
            if is_there {
                model.remove(&id);
            }
        }
        6 => {
            let (low, high) = (id - r.below(2000), id);
            let hit = |k: i64| k >= low && k <= high && k % 3 == 0;
            run(format!("UPDATE w SET v = id % 4, t = t || '!' WHERE id BETWEEN {low} AND {high} AND id % 3 = 0"), model.keys().filter(|k| hit(**k)).count());
            for (k, row) in model.iter_mut().filter(|(k, _)| hit(**k)) {
                *row = (k % 4, format!("{}!", row.1));
            }
        }
        7 => {
            let low = id - r.below(500);
            let hit = |k: i64| k >= low && k < id;
            run(format!("DELETE FROM w WHERE id >= {low} AND id < {id}"), model.keys().filter(|k| hit(**k)).count());
            model.retain(|k, _| !hit(*k));
        }
        // Where a row was before.
        8 if !model.contains_key(&id) => {
            run(format!("INSERT INTO w VALUES ({id}, 2, 'again')"), 1);
            model.insert(id, (2, "again".into()));
            *next = (*next).max(id + 1);
        }
        _ => {
            run("UPDATE w SET v = v + 1".into(), model.len());
            model.values_mut().for_each(|row| row.0 += 1);
        }
    }
}

#[test]
fn transactions_do_what_a_model_does() {
    for (name, index) in [("plain", ""), ("indexed", "CREATE INDEX w_v ON w(v)")] {
        let path = new_path(name);
        // Without checkpoints everything comes back from the log.
        let checkpoints = index.is_empty();
        let mut db = open(&path, checkpoints);
        let mut c = Connection::new(db.clone());
        c.execute_sql("CREATE TABLE w(id INTEGER PRIMARY KEY, v bigint, t text)").unwrap();
        if !index.is_empty() {
            c.execute_sql(index).unwrap();
        }
        let (mut committed, mut next) = (Rows::new(), 1);
        let mut r = Random(20261224);
        for round in 0..60 {
            let mut model = committed.clone();
            let mut savepoints: Vec<Rows> = vec![];
            c.begin().unwrap();
            for step in 0..r.below(14) {
                match r.below(6) {
                    0 => {
                        c.savepoint(&format!("s{}", savepoints.len())).unwrap();
                        savepoints.push(model.clone());
                    }
                    1 if !savepoints.is_empty() => {
                        let at = r.below(savepoints.len() as i64) as usize;
                        c.rollback_to_savepoint(&format!("s{at}")).unwrap();
                        savepoints.truncate(at + 1);
                        model = savepoints[at].clone();
                        check(&mut c, &model, &format!("{name}, round {round}, step {step}, back to s{at}"));
                    }
                    2 => {
                        // An error undoes its statement only.
                        if let Some(id) = model.keys().next_back().copied() {
                            let sql = format!("INSERT INTO w SELECT g, 0, 'bad' FROM generate_series({}, {id}) AS t(n), LATERAL (SELECT {} - n) AS s(g)", id - 9, 2 * id);
                            assert!(c.execute_sql(&sql).is_err());
                            check(&mut c, &model, &format!("{name}, round {round}, step {step}, after an error"));
                        }
                    }
                    _ => change(&mut c, &mut model, &mut r, &mut next),
                }
            }
            check(&mut c, &model, &format!("{name}, round {round}"));
            if r.below(3) == 0 {
                c.rollback().unwrap();
            } else {
                c.commit().unwrap();
                committed = model;
            }
            // Nothing is locked anymore.
            let mut other = Connection::new(db.clone());
            other.begin().unwrap();
            other.execute_sql("UPDATE w SET v = v + 1").unwrap();
            other.rollback().unwrap();
            check(&mut other, &committed, &format!("{name}, after round {round}"));
            if round % 10 == 9 {
                drop((c, other, db));
                db = open(&path, checkpoints);
                c = Connection::new(db.clone());
                check(&mut c, &committed, &format!("{name}, opened after round {round}"));
            }
        }
        drop((c, db));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}

/// Rows of a run that are undone give back their locks, and only those.
#[test]
fn a_savepoint_gives_back_its_locks() {
    let path = new_path("locks");
    let db = open(&path, true);
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
    a.execute_sql("CREATE TABLE w(id INTEGER PRIMARY KEY, v bigint, t text)").unwrap();
    b.execute_sql("SET lock_timeout = '50ms'").unwrap();
    a.begin().unwrap();
    for id in 1..=10 {
        a.execute_sql(&format!("INSERT INTO w VALUES ({id}, 1, 'a')")).unwrap();
    }
    a.savepoint("s").unwrap();
    for id in 11..=20 {
        a.execute_sql(&format!("INSERT INTO w VALUES ({id}, 1, 'a')")).unwrap();
    }
    a.rollback_to_savepoint("s").unwrap();
    for id in 11..=20 {
        b.execute_sql(&format!("INSERT INTO w VALUES ({id}, 2, 'b')")).unwrap();
    }
    for id in 1..=10 {
        assert!(b.execute_sql(&format!("INSERT INTO w VALUES ({id}, 2, 'b')")).is_err(), "{id} is still locked");
    }
    a.commit().unwrap();
    let expected = (1..=20).map(|id| (id, if id <= 10 { (1, "a".into()) } else { (2, "b".into()) })).collect();
    assert_eq!(rows(&mut b), expected);
    drop((a, b, db));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// A long log is written to the database when it is closed, and its file gets small.
#[test]
fn no_long_log_is_left_behind() {
    let path = new_path("log");
    let log = PathBuf::from(format!("{}.dtwal", path.display()));
    let mut c = Connection::new(open(&path, true));
    c.execute_sql("CREATE TABLE w(id INTEGER PRIMARY KEY, v bigint, t text)").unwrap();
    c.execute_sql("INSERT INTO w SELECT g, 1, 'some text ' || g FROM generate_series(1, 100000) g").unwrap();
    assert!(std::fs::metadata(&log).unwrap().len() > 2_000_000);
    drop(c);
    assert_eq!(std::fs::metadata(&log).unwrap().len(), 64 * 1024);
    for round in 0..3 {
        let mut c = Connection::new(open(&path, true));
        assert_eq!(c.execute_sql("SELECT count(*), sum(v)::bigint FROM w").unwrap().rows, vec![vec![Value::Int64(100_000), Value::Int64(100_000 + round)]]);
        c.execute_sql("UPDATE w SET v = v + 1 WHERE id = 77").unwrap();
    }
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// The rows come before the index, whose creation is undone first.
#[test]
fn an_index_made_after_the_rows_of_its_transaction() {
    let path = new_path("index");
    let db = open(&path, true);
    let mut c = Connection::new(db.clone());
    c.execute_sql("CREATE TABLE w(id INTEGER PRIMARY KEY, v bigint, t text)").unwrap();
    for commit in [false, true] {
        c.begin().unwrap();
        for id in 1..=100 {
            c.execute_sql(&format!("INSERT INTO w VALUES ({id}, {}, 'a')", id % 3)).unwrap();
        }
        c.execute_sql("CREATE INDEX w_v ON w(v)").unwrap();
        c.savepoint("s").unwrap();
        c.execute_sql("INSERT INTO w SELECT g, g % 3, 'b' FROM generate_series(101, 300) g").unwrap();
        c.rollback_to_savepoint("s").unwrap();
        let model: Rows = (1..=100).map(|id| (id, (id % 3, "a".into()))).collect();
        check(&mut c, &model, "back to the savepoint");
        if commit {
            c.commit().unwrap();
            check(&mut c, &model, "committed");
        } else {
            c.rollback().unwrap();
            check(&mut c, &Rows::new(), "rolled back");
        }
    }
    drop((c, db));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
