//! Writers changing different rows at the same time must not lose each other's index entries.

use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

#[test]
fn concurrent_writers_keep_all_gin_and_full_text_entries() {
    let dir = std::env::temp_dir().join(format!("dovetail_index_writes_{}", std::process::id()));
    for mode in ["autocommit", "transaction", "rollback"] {
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let opts = DatabaseOptions {
            sync_mode: dovetail_wal::SyncMode::Normal,
            ..Default::default()
        };
        let db = Arc::new(Database::open(dir.join("a.dtdb"), opts).unwrap());
        let (gin, fts) =
            ("CREATE INDEX gi ON t USING gin (d)", "CREATE INDEX fi ON t USING fts (s)");
        db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, s TEXT, d JSONB)").unwrap();
        db.execute_sql(gin).unwrap();
        db.execute_sql(fts).unwrap();
        let writers: Vec<_> = (0..4)
            .map(|w| {
                let db = db.clone();
                std::thread::spawn(move || {
                    let mut c = Connection::new(db);
                    for i in 0..100 {
                        let id = i * 4 + w;
                        let pad = " pad".repeat(i % 5);
                        let explicit = mode != "autocommit";
                        if explicit {
                            c.begin().unwrap();
                        }
                        c.execute_sql(&format!(
                            "INSERT INTO t VALUES ({id}, 'all{pad}', '{{\"k\": 1}}')"
                        ))
                        .unwrap();
                        if i % 3 == 0 {
                            c.execute_sql(&format!("DELETE FROM t WHERE id = {id}")).unwrap();
                        }
                        // The query makes the transaction apply its deferred index changes.
                        c.execute_sql(&format!("SELECT id FROM t WHERE id = {id}")).unwrap();
                        if mode == "rollback" && i % 2 == 0 {
                            c.rollback().unwrap();
                        } else if explicit {
                            c.commit().unwrap();
                        }
                    }
                })
            })
            .collect();
        writers.into_iter().for_each(|w| w.join().unwrap());

        let t = db.table_id("t").unwrap();
        let answers = || {
            let mut json = db.query_json_contains_gin(t, "gi", "{\"k\": 1}").unwrap();
            json.sort_unstable();
            (json, format!("{:.9?}", db.query_fts(t, "fi", "all").unwrap()))
        };
        let maintained = answers();
        db.execute_sql("DROP INDEX gi").unwrap();
        db.execute_sql("DROP INDEX fi").unwrap();
        db.execute_sql(gin).unwrap();
        db.execute_sql(fts).unwrap();
        let rebuilt = answers();
        assert_eq!(maintained.0.len(), rebuilt.0.len(), "{mode}");
        assert_eq!(maintained, rebuilt, "{mode}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
