//! Changes wait in the transaction before they are written into GIN and full-text indexes. Every statement
//! that uses such an index must find them, also after a part of the transaction was undone.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

const WORDS: [&str; 5] = ["steel", "pipe", "screw", "valve", "gasket"];

/// Runs a statement on the table with the indexes and on the one without.
fn both(c: &mut Connection, sql: &str) {
    let [a, b] = ["a", "b"].map(|t| {
        let sql = sql.replace("$t", t);
        let result = c.execute_sql(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let mut rows: Vec<_> = result.rows.iter().map(|row| format!("{row:?}")).collect();
        rows.sort();
        (result.rows_affected, rows)
    });
    assert_eq!(a, b, "{sql}");
}

#[test]
fn statements_find_the_changes_before_them() {
    let dir = std::env::temp_dir().join(format!("dovetail_waiting_changes_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    let mut c = Connection::new(db.clone());
    for sql in [
        "CREATE TABLE $t (id INT PRIMARY KEY, body TEXT, doc JSONB, n INT)",
        "CREATE TABLE found_$t (n BIGSERIAL PRIMARY KEY, id INT)",
        "CREATE TABLE calls_$t (id BIGSERIAL PRIMARY KEY, word TEXT)",
        // It looks for rows that the same transaction may just have changed.
        "CREATE TRIGGER t_$t AFTER INSERT ON calls_$t FOR EACH ROW BEGIN
             INSERT INTO found_$t (id) SELECT id FROM $t WHERE doc @> jsonb_build_object('w', NEW.word) ORDER BY id; END",
    ] {
        both(&mut c, sql);
    }
    for sql in ["USING gin (doc)", "USING fts (body)", "USING gin (to_tsvector('english', body))"] {
        c.execute_sql(&format!("CREATE INDEX ON a {sql}")).unwrap();
    }
    for sql in ["doc @> '{\"w\": \"pipe\"}'", "fts_match(body, 'pipe')", "to_tsvector('english', body) @@ 'pipe'::tsquery"] {
        let plan = format!("{:?}", c.execute_sql(&format!("EXPLAIN SELECT id FROM a WHERE {sql}")).unwrap().rows);
        assert!(plan.contains("a_"), "{plan}");
    }
    let mut random = Random(0x5EED_1234_5678_9ABC);
    let mut id = 0;
    for round in 0..300 {
        let in_transaction = random.below(8) > 0;
        if in_transaction {
            c.execute_sql("BEGIN").unwrap();
        }
        let mut has_savepoint = false;
        for _ in 0..1 + random.below(12) {
            let word = WORDS[random.below(5) as usize];
            let other = WORDS[random.below(5) as usize];
            let at = 1 + random.below(id as u64 + 1);
            let test = match random.below(3) {
                0 => format!("doc @> '{{\"w\": \"{word}\"}}'"),
                1 => format!("fts_match(body, '{word}')"),
                _ => format!("to_tsvector('english', body) @@ '{word}'::tsquery"),
            };
            match random.below(15) {
                0..=3 => {
                    id += 1;
                    let returning = if id % 3 == 0 { " RETURNING id, body" } else { "" };
                    both(&mut c, &format!("INSERT INTO $t VALUES ({id}, '{word} and {other}', '{{\"w\": \"{word}\"}}', 0){returning}"));
                }
                4 | 5 => both(&mut c, &format!("UPDATE $t SET body = '{word}', doc = '{{\"w\": \"{word}\"}}' WHERE id = {at}")),
                6 => both(&mut c, &format!("DELETE FROM $t WHERE id = {at}")),
                7 => both(&mut c, &format!("UPDATE $t SET n = n + 1, body = body || ' {other}' WHERE {test}")),
                8 if round % 5 == 0 => both(&mut c, &format!("DELETE FROM $t WHERE {test}")),
                9 => both(&mut c, &format!("INSERT INTO found_$t (id) SELECT id FROM $t WHERE {test} ORDER BY id")),
                10 => both(&mut c, &format!("UPDATE $t SET n = (SELECT count(*) FROM $t x WHERE {}) WHERE id = {at}", test.replace("body", "x.body").replace("doc", "x.doc"))),
                11 => both(&mut c, &format!("INSERT INTO calls_$t (word) VALUES ('{word}')")),
                12 if in_transaction => {
                    c.execute_sql("SAVEPOINT s").unwrap();
                    has_savepoint = true;
                }
                13 if has_savepoint => {
                    c.execute_sql("ROLLBACK TO s").unwrap();
                }
                _ => both(&mut c, &format!("SELECT id, n, body FROM $t WHERE {test}")),
            }
        }
        if in_transaction {
            c.execute_sql(if random.below(4) == 0 { "ROLLBACK" } else { "COMMIT" }).unwrap();
        }
        for word in WORDS {
            for test in [format!("doc @> '{{\"w\": \"{word}\"}}'"), format!("fts_match(body, '{word}')"), format!("to_tsvector('english', body) @@ '{word}'::tsquery")] {
                both(&mut c, &format!("SELECT id, n, body FROM $t WHERE {test}"));
            }
        }
        both(&mut c, "SELECT id FROM found_$t ORDER BY n");
    }
    assert_eq!(c.execute_sql("PRAGMA integrity_check").unwrap().rows, [[Value::Text("ok".into())]]);
    // More than what may wait at once, with one statement for each row.
    let insert = c.prepare("INSERT INTO a VALUES ($1, $2, '{\"w\": \"many\"}', 0)").unwrap();
    c.execute_sql("BEGIN").unwrap();
    for i in 0..10_000i64 {
        c.execute_prepared(&insert, &[Value::Int64(1_000_000 + i), Value::Text(format!("many {}", i % 10))]).unwrap();
    }
    for test in ["doc @> '{\"w\": \"many\"}'", "fts_match(body, 'many')"] {
        assert_eq!(c.execute_sql(&format!("SELECT count(*) FROM a WHERE {test}")).unwrap().rows, [[Value::Int64(10_000)]]);
    }
    c.execute_sql("ROLLBACK").unwrap();
    assert_eq!(c.execute_sql("SELECT count(*) FROM a WHERE doc @> '{\"w\": \"many\"}'").unwrap().rows, [[Value::Int64(0)]]);
    assert_eq!(c.execute_sql("PRAGMA integrity_check").unwrap().rows, [[Value::Text("ok".into())]]);
    drop((c, db));
    let _ = std::fs::remove_dir_all(&dir);
}
