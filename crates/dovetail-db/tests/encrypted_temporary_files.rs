//! What does not fit in memory goes to temporary files. Those of an encrypted database are encrypted too.
//! In a file of its own, because it looks at all files that the process has open.

use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::Path;
use std::sync::Arc;

const SECRET: &[u8] = b"VERY_SECRET_NAME";

fn has_secret(bytes: &[u8]) -> bool {
    bytes.windows(SECRET.len()).any(|w| w == SECRET)
}

/// Whether the text can be read in the files with pages of open transactions, and in those with their rows.
fn leaks(path: &Path) -> (bool, bool) {
    let mut spilled = vec![];
    for end in [".dtspill", ".dtspill2"] {
        spilled.extend(std::fs::read(format!("{}{end}", path.display())).unwrap_or_default());
    }
    assert!(spilled.len() > 1 << 20, "no pages were moved to a file");
    let mut rows = vec![];
    // They have no name anymore, but Linux still shows them.
    for entry in std::fs::read_dir("/proc/self/fd").into_iter().flatten().flatten() {
        if std::fs::read_link(entry.path()).is_ok_and(|to| to.to_string_lossy().contains("/dovetail_") && to.to_string_lossy().contains(".tmp")) {
            rows.extend(std::fs::read(entry.path()).unwrap_or_default());
        }
    }
    assert!(cfg!(not(target_os = "linux")) || rows.len() > 1 << 20, "no rows were moved to a file");
    (has_secret(&spilled), has_secret(&rows))
}

fn run(dir: &Path, key: Option<[u8; 32]>) -> (Vec<String>, (bool, bool)) {
    let path = dir.join(if key.is_some() { "encrypted.dtdb" } else { "plain.dtdb" });
    let options = || DatabaseOptions { buffer_pool_pages: 64, encryption_key: key, ..DatabaseOptions::default() };
    let db = Arc::new(Database::open(&path, options()).unwrap());
    let mut c = Connection::new(db.clone());
    let mut answers = vec![];
    let mut ask = |c: &mut Connection, sql: &str| answers.push(format!("{:?}", c.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows));
    c.execute_sql("CREATE TABLE t (id INT PRIMARY KEY, name TEXT, n INT)").unwrap();
    c.execute_sql("CREATE INDEX t_name ON t (name)").unwrap();
    c.execute_sql("BEGIN").unwrap();
    let insert = |c: &mut Connection, from: i32, to: i32| {
        c.execute_sql(&format!("INSERT INTO t SELECT i, 'VERY_SECRET_NAME ' || i * 7919 % 100003, i % 1000 FROM generate_series({from}, {to}) i")).unwrap();
    };
    insert(&mut c, 1, 30_000);
    let sum = "SELECT count(*), sum(n), sum(length(name)), min(name), max(name) FROM t";
    // The place of these rows in the files is written again.
    for from in [30_001, 40_001] {
        c.execute_sql("SAVEPOINT s").unwrap();
        insert(&mut c, from, from + 29_999);
        ask(&mut c, sum);
        c.execute_sql("ROLLBACK TO s").unwrap();
        insert(&mut c, from, from + 9_999);
        c.execute_sql("UPDATE t SET n = n + 1 WHERE id % 3 = 0").unwrap();
    }
    ask(&mut c, sum);
    let leaks = leaks(&path);
    c.execute_sql("COMMIT").unwrap();
    c.execute_sql("SET work_mem = '64kB'").unwrap();
    for sql in [
        sum,
        "SELECT md5(string_agg(name, ',')) FROM (SELECT name FROM t ORDER BY name DESC, id) s",
        "SELECT count(*), max(c) FROM (SELECT name, count(*) c FROM t GROUP BY name) s",
        "SELECT count(*), sum(a.n) FROM t a JOIN t b ON a.name = b.name",
        "PRAGMA integrity_check",
    ] {
        ask(&mut c, sql);
    }
    drop((c, db));
    // The rows also went through the log.
    let mut c = Connection::new(Arc::new(Database::open(&path, options()).unwrap()));
    ask(&mut c, sum);
    (answers, leaks)
}

#[test]
fn nothing_can_be_read_in_them() {
    let dir = std::env::temp_dir().join(format!("dt_encrypted_files_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (right, plain) = run(&dir, None);
    // Otherwise the test would find nothing anyway.
    assert_eq!(plain, (true, cfg!(target_os = "linux")));
    let (answers, encrypted) = run(&dir, Some([42; 32]));
    assert_eq!(answers, right);
    assert_eq!(encrypted, (false, false));
    let _ = std::fs::remove_dir_all(&dir);
}
