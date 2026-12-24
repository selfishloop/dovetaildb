//! Recovery applies long runs of logged rows at once. The result has to be the database that crashed,
//! with every kind of index, also when keys come twice, out of order, or replace older rows.
use dovetail_common::Value::{self, *};
use dovetail_db::{Database, DatabaseOptions};
use dovetail_wal::SyncMode;
use std::path::Path;

fn options(key: Option<[u8; 32]>) -> DatabaseOptions {
    DatabaseOptions {
        sync_mode: SyncMode::Normal,
        wal_checkpoint_threshold_bytes: 0,
        encryption_key: key,
        ..Default::default()
    }
}

fn row(id: i64, version: i64) -> (i64, Vec<Value>) {
    let n = (id * 31 + version) % 97;
    (id, vec![Int64(id), Int64(n), Text(format!("grp{n} text{} v{version}", id % 7))])
}

fn state(db: &Database) -> Vec<String> {
    let mut out = db.verify_integrity(false);
    for sql in [
        "SELECT * FROM t ORDER BY id",
        "SELECT * FROM plain ORDER BY id",
        "SELECT id FROM t WHERE n = 13 ORDER BY id",
        "SELECT id FROM t WHERE s = 'grp13 text3 v1' ORDER BY id",
        "SELECT id FROM t WHERE fts_match(s, 'grp13') ORDER BY id",
        "SELECT id FROM docs WHERE d @> '{\"g\": 3}' ORDER BY id",
    ] {
        out.push(format!("{sql}: {:?}", db.execute_sql(sql).unwrap().rows));
    }
    out
}

fn check(dir: &Path, key: Option<[u8; 32]>) {
    let path = dir.join("db");
    let db = Database::open(&path, options(key)).unwrap();
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT, s TEXT)",
        "CREATE TABLE plain (id BIGINT PRIMARY KEY, n BIGINT, s TEXT)",
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, d JSONB)",
        "CREATE INDEX i_n ON t (n)",
        "CREATE INDEX i_s ON t (s)",
        "CREATE INDEX i_ns ON t (n, s)",
        "CREATE UNIQUE INDEX i_u ON t (id, n)",
        "CREATE INDEX i_f ON t USING fts (s)",
        "CREATE INDEX i_g ON docs USING gin (d)",
    ] {
        db.execute_sql(sql).unwrap();
    }
    let tables = [db.table_id("t").unwrap(), db.table_id("plain").unwrap()];
    let insert = |ids: &mut dyn Iterator<Item = i64>, version: i64| {
        let rows: Vec<_> = ids.map(|id| row(id, version)).collect();
        for t in tables {
            db.insert_batch_i64(t, &rows).unwrap();
        }
    };
    let docs = |from: i64, to: i64, add: i64| {
        let values: Vec<_> =
            (from..to).map(|i| format!("({i}, '{{\"g\": {}, \"k\": [{i}]}}')", (i + add) % 11)).collect();
        db.execute_sql(&format!("INSERT INTO docs VALUES {}", values.join(","))).unwrap();
    };
    insert(&mut (0..1500), 0);
    docs(0, 300, 0);
    db.checkpoint().unwrap();

    // Only in the log from here on: new rows in and out of order, and new versions of old rows.
    insert(&mut (1500..7000), 0);
    insert(&mut (0..3000).map(|i| 7000 + i * 1009 % 3000), 0);
    insert(&mut (0..900).map(|i| i * 7 % 2000), 1);
    docs(300, 700, 0);
    for t in ["t", "plain"] {
        for sql in [
            format!("DELETE FROM {t} WHERE id >= 200 AND id < 500"),
            format!("UPDATE {t} SET n = n + 1, s = 'grp13 text3 v1' WHERE id >= 400 AND id < 800"),
            format!("INSERT INTO {t} VALUES (250, 13, 'back')"),
            format!("UPDATE {t} SET n = 13 WHERE id = 250"),
        ] {
            db.execute_sql(&sql).unwrap();
        }
    }
    insert(&mut (300..420), 2);
    db.execute_sql("UPDATE docs SET d = '{\"g\": 3}' WHERE id >= 100 AND id < 200").unwrap();
    db.execute_sql("DELETE FROM docs WHERE id >= 150 AND id < 250").unwrap();

    let expected = state(&db);
    let copy = dir.join("copy");
    std::fs::copy(&path, &copy).unwrap();
    std::fs::copy(dir.join("db.dtwal"), dir.join("copy.dtwal")).unwrap();
    // Recovery leaves the log as it is, so the second time it finds the same.
    for round in 0..2 {
        let recovered = Database::open(&copy, options(key)).unwrap();
        for (was, is) in expected.iter().zip(state(&recovered)) {
            assert!(*was == is, "round {round}: {:.200} became {:.200}", was, is);
        }
        assert_eq!(expected.len(), state(&recovered).len(), "integrity errors in round {round}");
        if round == 1 {
            recovered.checkpoint().unwrap();
            assert_eq!(expected, state(&recovered));
        }
    }
}

#[test]
fn recovery_in_batches_restores_tables_and_indexes() {
    for (name, key) in [("plain", None), ("encrypted", Some([7u8; 32]))] {
        let dir = std::env::temp_dir().join(format!("dt_replay_batches_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        check(&dir, key);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
