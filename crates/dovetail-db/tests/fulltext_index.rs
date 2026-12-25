//! A GIN index on `to_tsvector(...)` finds the same rows as reading the whole table, also after changes,
//! a rollback, changes of the table and a restart.

use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

const WORDS: [&str; 12] =
    ["çelik", "borular", "vidaları", "DN-100/PN16", "kitaplardan", "ve", "somun", "somunlar", "a@b.com", "İstanbul'da", "3x2,5", "conta"];

fn text(n: usize) -> String {
    (0..n % 7).map(|i| WORDS[(n * 7 + i * i * 5 + n / 11) % WORDS.len()]).collect::<Vec<_>>().join(" ").replace('\'', "''")
}

fn rows(c: &mut Connection, sql: &str) -> String {
    format!("{:?}", c.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows)
}

/// `a` has the index, `b` does not.
fn compare(c: &mut Connection, column: &str) {
    for query in ["çelik", "boru & !somun", "somun | conta", "(çelik | vida) & kitap", "so:*", "çelik <-> boru", "!çelik", "dn", "istanbul"] {
        let of = |table: &str| {
            format!("SELECT id FROM {table} WHERE to_tsvector('turkish', {column}) @@ to_tsquery('turkish', '{query}') ORDER BY id")
        };
        assert_eq!(rows(c, &of("a")), rows(c, &of("b")), "{query}");
    }
    assert!(rows(c, "PRAGMA integrity_check").contains("ok"));
}

#[test]
fn an_index_on_to_tsvector_finds_the_same_rows() {
    let dir = std::env::temp_dir().join(format!("dovetail_fulltext_index_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let open = || Connection::new(Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap()));
    let mut c = open();
    let both = |c: &mut Connection, sql: &str| {
        for table in ["a", "b"] {
            c.execute_sql(&sql.replace("$t", table)).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    };
    both(&mut c, "CREATE TABLE $t (id INT PRIMARY KEY, other INT, body TEXT)");
    let insert = |c: &mut Connection, from: usize, to: usize| {
        for n in from..to {
            let value = if n % 13 == 0 { "NULL".to_owned() } else { format!("'{}'", text(n)) };
            both(c, &format!("INSERT INTO $t VALUES ({n}, {n}, {value})"));
        }
    };
    insert(&mut c, 0, 700);
    c.execute_sql("CREATE INDEX a_body ON a USING gin (to_tsvector('turkish', body))").unwrap();
    compare(&mut c, "body");
    let plan = rows(&mut c, "EXPLAIN SELECT * FROM a WHERE to_tsvector('turkish', body) @@ to_tsquery('turkish', 'çelik')");
    assert!(plan.contains("a_body"), "{plan}");
    let plan = rows(&mut c, "EXPLAIN SELECT * FROM a WHERE to_tsvector('english', body) @@ to_tsquery('turkish', 'çelik')");
    assert!(!plan.contains("a_body"), "{plan}");
    let definition = rows(&mut c, "SELECT indexdef FROM pg_indexes WHERE indexname = 'a_body'");
    assert!(definition.contains("USING gin (to_tsvector('turkish'::regconfig, body))"), "{definition}");

    // The shown definition makes the same index.
    let Some(dovetail_common::Value::Text(sql)) = c.execute_sql("SELECT pg_get_indexdef('a_body'::regclass)").unwrap().rows[0].first().cloned() else { panic!() };
    c.execute_sql(&sql.replace("a_body", "again")).unwrap();
    c.execute_sql("DROP INDEX again").unwrap();

    insert(&mut c, 700, 1500);
    both(&mut c, "UPDATE $t SET body = body || ' çelik borular' WHERE id % 5 = 0");
    both(&mut c, "UPDATE $t SET other = other + 1");
    both(&mut c, "DELETE FROM $t WHERE id % 7 = 0");
    compare(&mut c, "body");
    c.execute_sql("BEGIN").unwrap();
    insert(&mut c, 2000, 2100);
    both(&mut c, "UPDATE $t SET body = 'somun' WHERE id % 3 = 0");
    both(&mut c, "DELETE FROM $t WHERE id % 11 = 0");
    compare(&mut c, "body");
    c.execute_sql("ROLLBACK").unwrap();
    compare(&mut c, "body");

    both(&mut c, "ALTER TABLE $t DROP COLUMN other");
    both(&mut c, "ALTER TABLE $t RENAME COLUMN body TO govde");
    compare(&mut c, "govde");
    drop(c);
    let mut c = open();
    compare(&mut c, "govde");
    c.execute_sql("VACUUM").unwrap();
    compare(&mut c, "govde");

    // A row that the index cannot hold is not written.
    let stable = c.execute_sql("CREATE INDEX ON a USING gin (to_tsvector(govde))").unwrap_err();
    assert_eq!(stable.sqlstate(), "42P17", "{stable}");
    c.execute_sql("CREATE TABLE d (id INT PRIMARY KEY, x INT)").unwrap();
    c.execute_sql("CREATE INDEX ON d USING gin (to_tsvector('simple', (10 / x)::text))").unwrap();
    c.execute_sql("INSERT INTO d VALUES (1, 5)").unwrap();
    assert_eq!(c.execute_sql("INSERT INTO d VALUES (2, 0)").unwrap_err().sqlstate(), "22012");
    assert_eq!(c.execute_sql("UPDATE d SET x = 0").unwrap_err().sqlstate(), "22012");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM d WHERE x = 5"), rows(&mut c, "SELECT 1::bigint"));
    drop(c);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The index answers most searches without looking at the texts. Rows that others change meanwhile must
/// still be those of the snapshot.
#[test]
fn searches_next_to_writers_see_their_snapshot() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = std::env::temp_dir().join(format!("dovetail_fulltext_writers_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    let mut c = Connection::new(db.clone());
    c.execute_sql("CREATE TABLE a (id INT PRIMARY KEY, body TEXT)").unwrap();
    c.execute_sql("CREATE INDEX a_body ON a USING gin (to_tsvector('turkish', body))").unwrap();
    for n in 0..400 {
        c.execute_sql(&format!("INSERT INTO a VALUES ({n}, '{}')", text(n))).unwrap();
    }
    let is_done = AtomicBool::new(false);
    let searches = std::thread::scope(|s| {
        for w in 0..3usize {
            let (db, is_done) = (db.clone(), &is_done);
            s.spawn(move || {
                let mut c = Connection::new(db);
                let mut n = w * 1000;
                while !is_done.load(Ordering::Relaxed) {
                    n += 1;
                    let own = |k: usize| (n * k % 133) * 3 + w;
                    c.execute_sql("BEGIN").unwrap();
                    c.execute_sql(&format!("UPDATE a SET body = '{}' WHERE id = {}", text(n * 31), own(7))).unwrap();
                    if n % 3 == 0 {
                        c.execute_sql("SAVEPOINT s").unwrap();
                        c.execute_sql(&format!("DELETE FROM a WHERE id = {}", own(11))).unwrap();
                        c.execute_sql("SELECT count(*) FROM a WHERE to_tsvector('turkish', body) @@ to_tsquery('turkish', 'conta')").unwrap();
                        c.execute_sql(if n % 2 == 0 { "ROLLBACK TO s" } else { "RELEASE s" }).unwrap();
                    }
                    let id = own(13);
                    c.execute_sql(&format!("INSERT INTO a VALUES ({id}, 'conta') ON CONFLICT (id) DO UPDATE SET body = 'çelik ' || a.id")).unwrap();
                    c.execute_sql(if n % 4 == 0 { "ROLLBACK" } else { "COMMIT" }).unwrap();
                }
            });
        }
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let db = db.clone();
                s.spawn(move || {
                    let mut c = Connection::new(db);
                    let (start, mut count) = (std::time::Instant::now(), 0);
                    let mut result = Ok(());
                    while start.elapsed().as_secs() < 3 && result.is_ok() {
                        c.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
                        for query in ["çelik", "somun | conta", "boru & çelik", "boru & !somun", "so:*"] {
                            let search = |c: &mut Connection, body: &str| {
                                let sql = format!("SELECT id, body FROM a WHERE to_tsvector('turkish', {body}) @@ to_tsquery('turkish', '{query}') AND id % 5 <> 1 ORDER BY id");
                                c.execute_sql(&sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows
                            };
                            let (found, right) = (search(&mut c, "body"), search(&mut c, "body || ''"));
                            if found != right {
                                let only = |a: &[Vec<_>], b: &[Vec<_>]| format!("{:?}", a.iter().filter(|r| !b.contains(r)).collect::<Vec<_>>());
                                result = Err(format!("{query}: too many {}, missing {}", only(&found, &right), only(&right, &found)));
                            }
                            count += 1;
                        }
                        c.execute_sql("COMMIT").unwrap();
                    }
                    (result, count)
                })
            })
            .collect();
        let results: Vec<_> = readers.into_iter().map(|r| r.join()).collect();
        is_done.store(true, Ordering::Relaxed);
        results.into_iter().map(|r| r.unwrap()).map(|(result, count)| result.map(|()| count).unwrap_or_else(|e| panic!("{e}"))).sum::<i32>()
    });
    assert!(searches > 50, "{searches}");
    assert!(rows(&mut c, "PRAGMA integrity_check").contains("ok"));
    drop((c, db));
    let _ = std::fs::remove_dir_all(&dir);
}
