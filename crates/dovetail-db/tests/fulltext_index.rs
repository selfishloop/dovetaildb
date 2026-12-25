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
