//! Index queries while many old row versions are kept for a long transaction: they must stay correct
//! and must not look at every old version.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> (Self, Arc<Database>) {
        let dir = std::env::temp_dir().join(format!("dovetail_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let opts = DatabaseOptions {
            sync_mode: dovetail_wal::SyncMode::Normal,
            // One thread has all connections, so nobody could end the waiting.
            lock_wait: std::time::Duration::from_millis(1),
            ..Default::default()
        };
        let db = Database::open(dir.join("a.dtdb"), opts).unwrap();
        (Self(dir), Arc::new(db))
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Every column but `id` and `k` holds the group of the row in some form.
const TABLE: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, h BIGINT, k BIGINT, f DOUBLE, \
                     b BOOLEAN, x TEXT, s TEXT, d JSONB, e JSONB, v TSVECTOR)";

const INDEXES: [&str; 10] = [
    "CREATE INDEX ig ON t (g)",
    "CREATE INDEX ih ON t (h, k)",
    "CREATE INDEX i_f ON t (f)",
    "CREATE INDEX ib ON t (b)",
    "CREATE INDEX ix ON t (x)",
    "CREATE INDEX i_s ON t USING fts (s)",
    "CREATE INDEX id ON t USING gin (d)",
    "CREATE INDEX ie ON t ((e->>'g'))",
    "CREATE INDEX ip ON t (g) WHERE k = 2",
    "CREATE INDEX iv ON t USING gin (v)",
];

fn values(g: i64) -> [String; 9] {
    [
        format!("{g}"),
        format!("{g}"),
        format!("{g}.5"),
        format!("{}", g % 2 == 0),
        format!("'x{g}'"),
        format!("'all grp{g}'"),
        format!("'{{\"g\": \"{g}\", \"k{g}\": 1}}'"),
        format!("'{{\"g\": \"{g}\"}}'"),
        format!("'all:1 grp{g}:2'"),
    ]
}

fn insert(id: i64, g: i64) -> String {
    let [a, h, f, b, x, s, d, e, v] = values(g);
    format!("INSERT INTO t VALUES ({id}, {a}, {h}, 1, {f}, {b}, {x}, {s}, {d}, {e}, {v})")
}

fn update(id: i64, g: i64) -> String {
    let [a, h, f, b, x, s, d, e, v] = values(g);
    format!(
        "UPDATE t SET g = {a}, h = {h}, f = {f}, b = {b}, x = {x}, s = {s}, d = {d}, e = {e}, v = {v} \
         WHERE id = {id}"
    )
}

/// Conditions that use an index, each with one for the same rows that does not.
fn conditions(g: i64) -> Vec<(String, String)> {
    let plain = format!("g + 0 = {g}");
    let mut out: Vec<(String, String)> = [
        format!("g = {g}"),
        format!("h = {g} AND k = 1"),
        format!("f = {g}.5"),
        format!("x = 'x{g}'"),
        format!("fts_match(s, 'grp{g}')"),
        format!("fts_match(s, 'all grp{g}')"),
        format!("fts_match(s, '\"all grp{g}\"')"),
        format!("d @> '{{\"g\": \"{g}\"}}'"),
        format!("d ? 'k{g}'"),
        format!("e->>'g' = '{g}'"),
        format!("v @@ 'grp{g}'"),
        format!("'grp{g}'::tsquery @@ v"),
        format!("v @@ 'all & grp{g}'"),
        format!("v @@ 'all <-> grp{g} & !z'"),
    ]
    .into_iter()
    .map(|c| (c, plain.clone()))
    .collect();
    out.push((format!("g >= {g} AND g <= {}", g + 2), format!("g + 0 >= {g} AND g + 0 <= {}", g + 2)));
    out.push((format!("g > {g}"), format!("g + 0 > {g}")));
    out.push((format!("b = {}", g % 2 == 0), format!("(g + 0) % 2 = {}", g % 2)));
    out.push(("fts_match(s, 'grp1*')".into(), "(g + 0 = 1 OR g + 0 >= 10)".into()));
    out.push(("v @@ 'grp1:*'".into(), "(g + 0 = 1 OR g + 0 >= 10)".into()));
    out.push((format!("v @@ '!grp{g}'"), format!("g + 0 <> {g}")));
    out.push((format!("v @@ 'grp{g} | grp5'"), format!("(g + 0 = {g} OR g + 0 = 5)")));
    out.push((format!("fts_match(s, 'all -grp{g}')"), format!("g + 0 <> {g}")));
    out.push((format!("fts_match(s, 'grp{g} OR grp5')"), format!("(g + 0 = {g} OR g + 0 = 5)")));
    out
}

fn ids(c: &mut Connection, condition: &str) -> Vec<i64> {
    let result = c.execute_sql(&format!("SELECT id FROM t WHERE {condition}")).unwrap();
    let mut ids: Vec<i64> = result
        .rows
        .iter()
        .map(|r| match r[0] {
            Value::Int64(v) => v,
            ref other => panic!("{other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn indexes_agree_with_scans_for_every_snapshot() {
    let (_tmp, db) = TempDb::new("old_versions_random");
    db.execute_sql(TABLE).unwrap();
    for sql in INDEXES {
        db.execute_sql(sql).unwrap();
    }
    for id in 0..40 {
        db.execute_sql(&insert(id, id % 14)).unwrap();
    }
    let mut seed = 7u64;
    let mut random = |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((seed >> 33) % n) as i64
    };
    // The last connection never opens a transaction; the first two write.
    let mut conns: Vec<Connection> = (0..5).map(|_| Connection::new(db.clone())).collect();
    let mut open = [false; 5];
    let mut compared_non_empty = 0;
    for step in 0..3000 {
        let who = random(5) as usize;
        match random(12) {
            0 if who < 4 && !open[who] => {
                conns[who].execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
                open[who] = true;
            }
            1 if open[who] => {
                conns[who].commit().unwrap();
                open[who] = false;
            }
            2 if open[who] => {
                conns[who].rollback().unwrap();
                open[who] = false;
            }
            _ if who < 2 || who == 4 => {
                let (id, g) = (random(40), random(14));
                let sql = match random(4) {
                    0 => format!("DELETE FROM t WHERE id = {id}"),
                    1 => insert(id, g),
                    _ => update(id, g),
                };
                // Conflicts and duplicate keys are fine, but end the transaction.
                if conns[who].execute_sql(&sql).is_err() && open[who] {
                    conns[who].rollback().unwrap();
                    open[who] = false;
                }
            }
            _ => {}
        }
        if step % 500 == 499 {
            // An index created now must cover the old versions as well.
            if open.iter().all(|o| !o) {
                db.execute_sql("DROP INDEX ix").unwrap();
                db.execute_sql("CREATE INDEX ix ON t (x)").unwrap();
            }
        }
        if step % 2 == 0 {
            let reader = random(5) as usize;
            for (indexed, plain) in conditions(random(14)) {
                let expected = ids(&mut conns[reader], &plain);
                let got = ids(&mut conns[reader], &indexed);
                assert_eq!(got, expected, "step {step}, connection {reader}: {indexed}");
                compared_non_empty += !expected.is_empty() as usize;
            }
        }
    }
    assert!(compared_non_empty > 5000, "{compared_non_empty}");
}

#[test]
fn index_queries_stay_fast_while_old_versions_pile_up() {
    const ROWS: i64 = 10_000;
    let (_tmp, db) = TempDb::new("old_versions_speed");
    db.execute_sql(TABLE).unwrap();
    let mut writer = Connection::new(db.clone());
    writer.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    for id in 0..ROWS {
        writer.execute_sql(&insert(id, id)).unwrap();
    }
    writer.commit().unwrap();
    for sql in INDEXES {
        db.execute_sql(sql).unwrap();
    }
    let mut old_reader = Connection::new(db.clone());
    let time = |c: &mut Connection, condition: fn(i64) -> String| {
        let mut times: Vec<Duration> = (0..60)
            .map(|i| {
                let g = 100 + i * 37;
                let start = Instant::now();
                let found = ids(c, &condition(g));
                let elapsed = start.elapsed();
                assert_eq!(found, [g]);
                elapsed
            })
            .collect();
        times.sort_unstable();
        times[times.len() / 2]
    };
    let conditions: [(&str, fn(i64) -> String); 4] = [
        ("btree", |g| format!("g = {g}")),
        ("path", |g| format!("e->>'g' = '{g}'")),
        ("gin", |g| format!("d @> '{{\"g\": \"{g}\"}}'")),
        ("fts", |g| format!("fts_match(s, 'grp{g}')")),
    ];
    old_reader.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    old_reader.execute_sql("SELECT id FROM t WHERE id = 0").unwrap();
    let before: Vec<Duration> = conditions.iter().map(|c| time(&mut old_reader, c.1)).collect();
    writer.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    for id in 0..ROWS {
        writer.execute_sql(&update(id, id + 20_000)).unwrap();
    }
    writer.commit().unwrap();
    for ((name, condition), before) in conditions.iter().zip(before) {
        let after = time(&mut old_reader, *condition);
        assert!(after < before * 25, "{name}: {before:?} before, {after:?} with {ROWS} old versions");
    }
}

/// `ALTER TABLE` writes the rows in a new layout, but the old versions keep theirs.
#[test]
fn index_queries_survive_alter_table_next_to_old_versions() {
    let (_tmp, db) = TempDb::new("old_versions_alter");
    let run = |sql: &str| db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    run("CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, s TEXT, d JSONB)");
    run("CREATE INDEX ig ON t (g)");
    run("CREATE INDEX i_s ON t USING fts (s)");
    run("CREATE INDEX id ON t USING gin (d)");
    for id in 0..50 {
        run(&format!("INSERT INTO t VALUES ({id}, {id}, 'some text grp{id}', '{{\"g\": \"{id}\"}}')"));
    }
    let set = |g: i64| format!("g = {g}, s = 'some text grp{g}', d = '{{\"g\": \"{g}\"}}'");
    let mut old_reader = Connection::new(db.clone());
    old_reader.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    old_reader.execute_sql("SELECT id FROM t WHERE id = 0").unwrap();
    for id in 0..50 {
        run(&format!("UPDATE t SET {} WHERE id = {id}", set(id + 100)));
    }
    run("ALTER TABLE t ADD COLUMN z BIGINT DEFAULT 5");
    run("CREATE INDEX later ON t (z)");
    run(&format!("UPDATE t SET {} WHERE id = 7", set(300)));
    let mut reader = Connection::new(db.clone());
    for (g, id) in [(100, 0), (149, 49), (300, 7)] {
        for condition in [
            format!("g = {g}"),
            format!("fts_match(s, 'grp{g}')"),
            format!("d @> '{{\"g\": \"{g}\"}}'"),
        ] {
            assert_eq!(ids(&mut reader, &condition), [id], "{condition}");
        }
    }
    assert_eq!(ids(&mut reader, "z = 5").len(), 50);
}

/// Searches use the index if it can answer them, and the index holds words of any length.
#[test]
fn searches_use_the_index_on_words() {
    let (_tmp, db) = TempDb::new("tsvector_index");
    let mut c = Connection::new(db.clone());
    c.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, s TEXT, v TSVECTOR GENERATED ALWAYS AS (to_tsvector('turkish', s)) STORED)").unwrap();
    for id in 0..300 {
        c.execute_sql(&format!("INSERT INTO t (id, s) VALUES ({id}, 'numara{id} siparişler')")).unwrap();
    }
    // One index reads the rows that are there, and then both follow the changes.
    c.execute_sql("CREATE INDEX iv ON t USING gin (v)").unwrap();
    let long = "x".repeat(2000);
    c.execute_sql(&format!("INSERT INTO t (id, s) VALUES (300, '{long}a'), (301, '{long}b')")).unwrap();
    let plan = |c: &mut Connection, condition: &str| {
        let result = c.execute_sql(&format!("EXPLAIN SELECT id FROM t WHERE {condition}")).unwrap();
        format!("{:?}", result.rows)
    };
    for (condition, rows) in [
        ("v @@ to_tsquery('turkish', 'numara7')", 1),
        ("v @@ to_tsquery('turkish', 'siparişlerimizden')", 300),
        ("v @@ 'numara1:*'", 111),
    ] {
        assert!(plan(&mut c, condition).contains("Index Scan using iv"), "{condition}: {}", plan(&mut c, condition));
        assert_eq!(ids(&mut c, condition).len(), rows, "{condition}");
    }
    assert_eq!(ids(&mut c, &format!("v @@ '{long}b'")), [301]);
    assert_eq!(ids(&mut c, &format!("v @@ '{long}:*'")), [300, 301]);
    c.execute_sql("DELETE FROM t WHERE v @@ 'numara1:*'").unwrap();
    assert_eq!(ids(&mut c, "v @@ 'numara1:*'"), [] as [i64; 0]);
    let check = c.execute_sql("PRAGMA integrity_check").unwrap().rows;
    assert_eq!(format!("{check:?}"), "[[Text(\"ok\")]]");
}
