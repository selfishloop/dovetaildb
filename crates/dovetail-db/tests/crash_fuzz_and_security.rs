use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dovetail_common::{crc32c, parse_hex_key_32, Value};
use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_storage::{Pager, PAGE_SIZE};
use dovetail_wal::SyncMode;

fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_os_string();
    s.push(".dtwal");
    PathBuf::from(s)
}

fn lock_path_for(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_os_string();
    s.push(".lock");
    PathBuf::from(s)
}

fn cleanup(db_path: &Path) {
    let _ = std::fs::remove_file(db_path);
    let _ = std::fs::remove_file(wal_path_for(db_path));
    let _ = std::fs::remove_file(lock_path_for(db_path));
    let _ = std::fs::remove_file(Pager::doublewrite_path_for(db_path));
}

struct XorShift64(u64);
impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

#[derive(Clone, Debug, PartialEq)]
struct OracleRow {
    tag: String,
    score: i64,
    group: String,
    payload_len: usize,
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn deterministic_crash_fuzz_with_torn_wal_writes_and_oracle() {
    let mut db_path = std::env::temp_dir();
    db_path.push(format!("dovetail_crash_fuzz_{}.dtdb", std::process::id()));
    cleanup(&db_path);

    let mut rng = XorShift64(0xCAFE_BABE_1234_5678);
    let mut oracle: BTreeMap<i64, OracleRow> = BTreeMap::new();
    let tags = ["alpha", "beta", "gamma", "delta"];
    let groups = ["core", "edge", "ml"];

    // Initialize schema + persistent Scalar & GIN indexes once
    {
        let db = Database::open(
            &db_path,
            DatabaseOptions {
                buffer_pool_pages: 256,
                sync_mode: SyncMode::Normal,
                wal_prealloc_bytes: 512 * 1024,
                wal_checkpoint_threshold_bytes: 0, // control checkpoints manually to stress WAL replay!
                ..DatabaseOptions::default()
            },
        )
        .unwrap();

        db.execute_sql(
            "CREATE TABLE items (
                id BIGINT PRIMARY KEY,
                tag TEXT NOT NULL,
                score BIGINT NOT NULL,
                doc JSONB NOT NULL
            )",
        )
        .unwrap();
        db.execute_sql("CREATE INDEX idx_tag ON items (tag)").unwrap();
        db.execute_sql("CREATE INDEX idx_score ON items (score)")
            .unwrap();
        db.execute_sql("CREATE INDEX idx_doc_gin ON items USING GIN (doc)")
            .unwrap();
        db.checkpoint().unwrap();
    }

    // Run 4 crash-restart cycles with random DML, explicit commits/rollbacks, overflow JSONs, and torn WAL tails!
    for cycle in 0..4u32 {
        let do_checkpoint = cycle % 2 == 1;
        {
            let db = Arc::new(
                Database::open(
                    &db_path,
                    DatabaseOptions {
                        buffer_pool_pages: 256,
                        sync_mode: SyncMode::Normal,
                        wal_prealloc_bytes: 512 * 1024,
                        wal_checkpoint_threshold_bytes: 0,
                        ..DatabaseOptions::default()
                    },
                )
                .unwrap(),
            );
            let mut conn = Connection::new(db.clone());

            for _step in 0..80 {
                let id = (rng.range(60) + 1) as i64;
                let op = rng.range(100);
                let tag = tags[rng.range(tags.len() as u64) as usize];
                let score = (rng.range(500) + 1) as i64;
                let grp = groups[rng.range(groups.len() as u64) as usize];
                // 10% of writes create large ~8KB overflow JSON docs (exercising LZ overflow compression!)
                let pad_len = if rng.range(10) == 0 { 8000 } else { 16 };
                let pad = "Z".repeat(pad_len);
                let doc = format!(r#"{{"group":"{}","pad":"{}"}}"#, grp, pad);

                if op < 45 {
                    // Explicit COMMITted transaction (INSERT or UPDATE)
                    conn.begin().unwrap();
                    if oracle.contains_key(&id) {
                        conn.execute_sql(&format!(
                            "UPDATE items SET tag = '{}', score = {}, doc = '{}' WHERE id = {}",
                            tag, score, doc, id
                        ))
                        .unwrap();
                    } else {
                        conn.execute_sql(&format!(
                            "INSERT INTO items VALUES ({}, '{}', {}, '{}')",
                            id, tag, score, doc
                        ))
                        .unwrap();
                    }
                    conn.commit().unwrap();
                    oracle.insert(
                        id,
                        OracleRow {
                            tag: tag.to_string(),
                            score,
                            group: grp.to_string(),
                            payload_len: pad_len,
                        },
                    );
                } else if op < 65 {
                    // Explicit ROLLBACK transaction -> MUST leave oracle untouched!
                    conn.begin().unwrap();
                    if oracle.contains_key(&id) {
                        conn.execute_sql(&format!(
                            "UPDATE items SET tag = 'rolled_back', score = 99999 WHERE id = {}",
                            id
                        ))
                        .unwrap();
                    } else {
                        conn.execute_sql(&format!(
                            "INSERT INTO items VALUES ({}, 'rolled_back', 99999, '{{\"group\":\"ghost\"}}')",
                            id
                        ))
                        .unwrap();
                    }
                    conn.rollback().unwrap();
                } else if op < 85 {
                    // Autocommit DELETE
                    if oracle.contains_key(&id) {
                        db.execute_sql(&format!("DELETE FROM items WHERE id = {}", id))
                            .unwrap();
                        oracle.remove(&id);
                    }
                } else {
                    // Autocommit UPSERT / UPDATE
                    if oracle.contains_key(&id) {
                        db.execute_sql(&format!(
                            "UPDATE items SET score = {}, doc = '{}' WHERE id = {}",
                            score, doc, id
                        ))
                        .unwrap();
                        if let Some(o) = oracle.get_mut(&id) {
                            o.score = score;
                            o.group = grp.to_string();
                            o.payload_len = pad_len;
                        }
                    } else {
                        db.execute_sql(&format!(
                            "INSERT INTO items VALUES ({}, '{}', {}, '{}')",
                            id, tag, score, doc
                        ))
                        .unwrap();
                        oracle.insert(
                            id,
                            OracleRow {
                                tag: tag.to_string(),
                                score,
                                group: grp.to_string(),
                                payload_len: pad_len,
                            },
                        );
                    }
                }
            }

            if do_checkpoint {
                db.checkpoint().unwrap();
            }
            // Drop db abruptly without checkpoint on even cycles!
        }

        // Simulate a hard power-loss TORN WRITE right at the WAL tail!
        // Scan to the end of valid WAL records and inject a half-written corrupted frame.
        {
            let wal_p = wal_path_for(&db_path);
            let mut f = OpenOptions::new().read(true).write(true).open(&wal_p).unwrap();
            let scan = dovetail_wal::scan_wal_file(&mut f, 1).unwrap();
            let torn_offset = scan.valid_end_offset;
            f.seek(SeekFrom::Start(torn_offset)).unwrap();
            // Fake torn WAL record header (bad CRC + plausible length + garbage)
            let torn_garbage = [
                0xDE, 0xAD, 0xBE, 0xEF, // invalid CRC32C
                0x40, 0x00, 0x00, 0x00, // total_len = 64
                0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // high LSN
                0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // half-written body
            ];
            f.write_all(&torn_garbage).unwrap();
            f.sync_data().unwrap();
        }

        // Reopen database -> ARIES-lite recovery MUST ignore the torn tail and match oracle 100%!
        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();

            // 1. Primary table full scan vs oracle
            let res = db
                .execute_sql("SELECT id, tag, score, doc ->> 'group', doc ->> 'pad' FROM items ORDER BY id ASC")
                .unwrap();
            assert_eq!(
                res.rows.len(),
                oracle.len(),
                "Cycle {}: row count mismatch after crash recovery",
                cycle
            );
            for (row, (&expected_id, expected)) in res.rows.iter().zip(oracle.iter()) {
                assert_eq!(row[0], Value::Int64(expected_id));
                assert_eq!(row[1], Value::Text(expected.tag.clone()));
                assert_eq!(row[2], Value::Int64(expected.score));
                assert_eq!(row[3], Value::Text(expected.group.clone()));
                if let Value::Text(ref pad) = row[4] {
                    assert_eq!(pad.len(), expected.payload_len);
                } else {
                    panic!("Expected text pad for id {}", expected_id);
                }
            }

            // 2. Scalar B+Tree index consistency vs oracle
            for &t in &tags {
                let expected_cnt = oracle.values().filter(|r| r.tag == t).count();
                let idx_res = db
                    .execute_sql(&format!("SELECT id FROM items WHERE tag = '{}'", t))
                    .unwrap();
                assert_eq!(
                    idx_res.rows.len(),
                    expected_cnt,
                    "Cycle {}: Scalar B+Tree index mismatch for tag='{}'",
                    cycle,
                    t
                );
            }

            // 3. JSONB GIN index consistency vs oracle
            for &g in &groups {
                let expected_cnt = oracle.values().filter(|r| r.group == g).count();
                let gin_res = db
                    .execute_sql(&format!(
                        r#"SELECT id FROM items WHERE doc @> '{{"group":"{}"}}'"#,
                        g
                    ))
                    .unwrap();
                assert_eq!(
                    gin_res.rows.len(),
                    expected_cnt,
                    "Cycle {}: JSONB GIN index mismatch for group='{}'",
                    cycle,
                    g
                );
            }
        }
    }

    cleanup(&db_path);
}

#[test]
fn encrypted_database_zero_plaintext_compression_and_tamper_detection() {
    let mut db_path = std::env::temp_dir();
    db_path.push(format!("dovetail_encrypted_{}.dtdb", std::process::id()));
    cleanup(&db_path);

    let key_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let key = parse_hex_key_32(key_hex).unwrap();
    let wrong_key =
        parse_hex_key_32("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff")
            .unwrap();

    let secret_marker = "TOP_SECRET_DOVETAIL_PAYLOAD_999";
    let big_repetitive_json = format!(
        r#"{{"secret":"{}","blob":"{}"}}"#,
        secret_marker,
        "CONFIDENTIAL_SEGMENT_".repeat(3000) // ~63 KB JSON -> exercises LZ compression + overflow!
    );

    // 1. Write encrypted data WITHOUT checkpointing so BOTH .dtdb and .dtwal hold live data
    {
        let db = Database::open(
            &db_path,
            DatabaseOptions {
                encryption_key: Some(key),
                ..DatabaseOptions::default()
            },
        )
        .unwrap();
        db.execute_sql(
            "CREATE TABLE vault (id BIGINT PRIMARY KEY, label TEXT NOT NULL, doc JSONB NOT NULL)",
        )
        .unwrap();
        db.execute_sql(&format!(
            "INSERT INTO vault VALUES (1, '{}', '{}')",
            secret_marker, big_repetitive_json
        ))
        .unwrap();
        // Flush a second row after checkpoint so .dtdb pages also contain encrypted user rows!
        db.checkpoint().unwrap();
        db.execute_sql(&format!(
            "INSERT INTO vault VALUES (2, 'UNCHECKPOINTED_{}', '{{\"secret\":\"{}\"}}')",
            secret_marker, secret_marker
        ))
        .unwrap();
    }

    // 2. Inspect raw bytes on disk: ZERO plaintext leaks in .dtdb OR .dtwal!
    let mut dtdb_bytes = Vec::new();
    std::fs::File::open(&db_path)
        .unwrap()
        .read_to_end(&mut dtdb_bytes)
        .unwrap();
    let mut wal_bytes = Vec::new();
    std::fs::File::open(wal_path_for(&db_path))
        .unwrap()
        .read_to_end(&mut wal_bytes)
        .unwrap();

    assert!(
        !find_bytes(&dtdb_bytes, secret_marker.as_bytes()),
        "Plaintext secret leaked into encrypted .dtdb!"
    );
    assert!(
        !find_bytes(&dtdb_bytes, b"CONFIDENTIAL_SEGMENT_"),
        "Plaintext JSON leaked into encrypted .dtdb!"
    );
    assert!(
        !find_bytes(&wal_bytes, secret_marker.as_bytes()),
        "Plaintext secret leaked into encrypted .dtwal!"
    );

    // 3. Opening without key or with wrong key MUST fail immediately!
    assert!(
        Database::open(&db_path, DatabaseOptions::default()).is_err(),
        "Opening encrypted DB without key must fail"
    );
    assert!(
        Database::open(
            &db_path,
            DatabaseOptions {
                encryption_key: Some(wrong_key),
                ..DatabaseOptions::default()
            }
        )
        .is_err(),
        "Opening encrypted DB with wrong key must fail"
    );

    // 4. Opening with correct key recovers BOTH checkpointed AND uncheckpointed encrypted WAL rows!
    {
        let db = Database::open(
            &db_path,
            DatabaseOptions {
                encryption_key: Some(key),
                ..DatabaseOptions::default()
            },
        )
        .unwrap();
        let res = db
            .execute_sql("SELECT id, label, doc ->> 'secret', doc ->> 'blob' FROM vault ORDER BY id ASC")
            .unwrap();
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][1], Value::Text(secret_marker.into()));
        assert_eq!(res.rows[0][2], Value::Text(secret_marker.into()));
        if let Value::Text(ref blob) = res.rows[0][3] {
            assert_eq!(blob.len(), "CONFIDENTIAL_SEGMENT_".len() * 3000);
        } else {
            panic!("Expected decompressed 63KB JSON blob");
        }
        assert_eq!(
            res.rows[1][1],
            Value::Text(format!("UNCHECKPOINTED_{}", secret_marker))
        );
        db.checkpoint().unwrap();
    }

    // 5. Tamper with 1 single byte in Page 1 ciphertext -> ChaCha20-Poly1305 MUST reject it!
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&db_path)
            .unwrap();
        // Page 1 starts at byte 16384; ciphertext starts at 16384 + 12
        let tamper_pos = 16384 + 12 + 100;
        let mut b = [0u8; 1];
        f.seek(SeekFrom::Start(tamper_pos)).unwrap();
        f.read_exact(&mut b).unwrap();
        b[0] ^= 0xFF;
        f.seek(SeekFrom::Start(tamper_pos)).unwrap();
        f.write_all(&b).unwrap();
        f.sync_data().unwrap();
    }
    let tampered_open = Database::open(
        &db_path,
        DatabaseOptions {
            encryption_key: Some(key),
            ..DatabaseOptions::default()
        },
    );
    assert!(
        tampered_open.is_err(),
        "Tampered encrypted page MUST be rejected by ChaCha20-Poly1305!"
    );

    cleanup(&db_path);
}

#[test]
fn database_os_file_lock_prevents_concurrent_open() {
    let mut db_path = std::env::temp_dir();
    db_path.push(format!("dovetail_dblock_{}.dtdb", std::process::id()));
    cleanup(&db_path);

    {
        let _db1 = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        let second = Database::open(&db_path, DatabaseOptions::default());
        assert!(
            second.is_err(),
            "Opening an already-locked database must fail immediately"
        );
    }

    // Once _db1 is dropped, reopening succeeds cleanly!
    let _db2 = Database::open(&db_path, DatabaseOptions::default()).unwrap();
    drop(_db2);
    cleanup(&db_path);
}

#[test]
fn persisted_serial_default_unique_and_read_only_shared_readers() {
    let mut db_path = std::env::temp_dir();
    db_path.push(format!("dovetail_persist_ro_{}.dtdb", std::process::id()));
    cleanup(&db_path);

    // 1. Create table with SERIAL, DEFAULT, UNIQUE and insert 2 rows WITHOUT checkpoint
    {
        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        db.execute_sql(
            "CREATE TABLE accounts (
                id SERIAL PRIMARY KEY,
                email TEXT UNIQUE,
                country TEXT DEFAULT 'TR',
                active BOOL DEFAULT TRUE
            )",
        )
        .unwrap();
        db.execute_sql("INSERT INTO accounts (email) VALUES ('a@dt.io'), ('b@dt.io')")
            .unwrap();
    }

    // 2. Reopen -> SERIAL must continue at 3, DEFAULTs must apply, UNIQUE must still reject duplicates!
    {
        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        db.execute_sql("INSERT INTO accounts (email) VALUES ('c@dt.io')")
            .unwrap();

        let dup = db.execute_sql("INSERT INTO accounts (email) VALUES ('a@dt.io')");
        assert!(
            matches!(dup, Err(ref e) if e.sqlstate() == "23505"),
            "UNIQUE constraint must persist across reopen, got {:?}",
            dup
        );

        let rows = db
            .execute_sql("SELECT id, email, country, active FROM accounts ORDER BY id ASC")
            .unwrap();
        assert_eq!(rows.rows.len(), 3);
        assert_eq!(
            rows.rows[2],
            vec![
                Value::Int64(3),
                Value::Text("c@dt.io".into()),
                Value::Text("TR".into()),
                Value::Bool(true),
            ]
        );
        db.checkpoint().unwrap();
    }

    // 3. Multiple concurrent read-only readers (shared OS lock) succeed; writer is blocked; writes fail cleanly!
    {
        let ro_opts = DatabaseOptions {
            read_only: true,
            ..DatabaseOptions::default()
        };
        let r1 = Database::open(&db_path, ro_opts.clone()).unwrap();
        let r2 = Database::open(&db_path, ro_opts).unwrap();
        assert!(r1.is_read_only());

        assert_eq!(
            r1.execute_sql("SELECT COUNT(*) FROM accounts").unwrap().rows[0][0],
            Value::Int64(3)
        );
        assert_eq!(
            r2.execute_sql("SELECT email FROM accounts WHERE id = 3")
                .unwrap()
                .rows[0][0],
            Value::Text("c@dt.io".into())
        );

        // Mutations on read-only DB must fail cleanly
        assert!(r1
            .execute_sql("INSERT INTO accounts (email) VALUES ('ro@dt.io')")
            .is_err());

        // Exclusive writer MUST be blocked while shared readers are open
        assert!(Database::open(&db_path, DatabaseOptions::default()).is_err());
    }

    // Once all shared readers close, exclusive writer succeeds again
    let rw = Database::open(&db_path, DatabaseOptions::default()).unwrap();
    assert!(!rw.is_read_only());
    drop(rw);
    cleanup(&db_path);
}

#[test]
fn torn_meta_page_ab_slot_recovery() {
    let mut db_path = std::env::temp_dir();
    db_path.push(format!("dovetail_torn_meta_{}.dtdb", std::process::id()));
    cleanup(&db_path);

    let active_slot_offset: u64;
    {
        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        db.execute_sql("CREATE TABLE items (id BIGINT PRIMARY KEY, val TEXT NOT NULL)")
            .unwrap();
        for i in 1..=200i64 {
            db.execute_sql(&format!("INSERT INTO items VALUES ({}, 'v_{}')", i, i))
                .unwrap();
        }
        db.checkpoint().unwrap();
        // Perform a second checkpoint so BOTH Slot A and Slot B hold up-to-date catalog/table state,
        // then append 50 more committed rows in WAL!
        db.checkpoint().unwrap();
        active_slot_offset = db.active_meta_slot_offset();
        for i in 201..=250i64 {
            db.execute_sql(&format!("INSERT INTO items VALUES ({}, 'v_{}')", i, i))
                .unwrap();
        }
    }

    // Simulate power failure tearing the active 8KB meta slot halfway through!
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&db_path)
            .unwrap();
        f.seek(SeekFrom::Start(active_slot_offset)).unwrap();
        f.write_all(&[0xDE; 4096]).unwrap();
        f.sync_all().unwrap();
    }

    // Reopen MUST seamlessly fall back to the surviving A/B slot + replay WAL -> all 250 rows intact!
    {
        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        let cnt = db
            .execute_sql("SELECT COUNT(*) FROM items")
            .unwrap()
            .rows[0][0]
            .clone();
        assert_eq!(cnt, Value::Int64(250));
        let check = db.execute_sql("PRAGMA integrity_check").unwrap();
        assert_eq!(check.rows, vec![vec![Value::Text("ok".into())]]);
    }

    cleanup(&db_path);
}

#[test]
fn torn_16kb_data_page_recovered_via_doublewrite_buffer() {
    let mut db_path = std::env::temp_dir();
    db_path.push(format!("dovetail_torn_dwb_{}.dtdb", std::process::id()));
    cleanup(&db_path);

    {
        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        db.execute_sql("CREATE TABLE docs (id BIGINT PRIMARY KEY, payload TEXT NOT NULL)")
            .unwrap();
        db.execute_sql("CREATE INDEX idx_payload ON docs (payload)")
            .unwrap();
        for i in 1..=250i64 {
            db.execute_sql(&format!(
                "INSERT INTO docs VALUES ({}, 'payload_record_{:06}_{}')",
                i,
                i,
                "X".repeat(64)
            ))
            .unwrap();
        }
        db.checkpoint().unwrap();
        // Persistent `.dtdwb` may remain open while DB is live, but its magic header MUST be invalidated!
        let dwb_p = Pager::doublewrite_path_for(&db_path);
        if dwb_p.exists() {
            let hdr = std::fs::read(&dwb_p).unwrap();
            assert!(
                hdr.len() < 8 || &hdr[0..8] != b"DTDWB001",
                "Clean checkpoint must invalidate persistent .dtdwb header"
            );
        }
    }
    assert!(
        !Pager::doublewrite_path_for(&db_path).exists(),
        "Clean database close must remove persistent .dtdwb file"
    );

    // Read healthy Page 2 bytes, write a completed .dtdwb containing Page 2, then TEAR Page 2 in .dtdb!
    let target_pid: u32 = 2;
    let target_offset = (target_pid as u64) * (PAGE_SIZE as u64);
    let mut healthy_page = vec![0u8; PAGE_SIZE];
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&db_path)
            .unwrap();
        f.seek(SeekFrom::Start(target_offset)).unwrap();
        f.read_exact(&mut healthy_page).unwrap();

        // Write valid .dtdwb file with DWB_DONE footer (simulating crash after .dtdwb fsync, mid-.dtdb write)
        let mut dwb = Vec::new();
        dwb.extend_from_slice(b"DTDWB001");
        dwb.extend_from_slice(&1u32.to_le_bytes());
        let hdr_crc = crc32c(&dwb[0..12]);
        dwb.extend_from_slice(&hdr_crc.to_le_bytes());
        dwb.extend_from_slice(&target_pid.to_le_bytes());
        dwb.extend_from_slice(&target_offset.to_le_bytes());
        dwb.extend_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
        dwb.extend_from_slice(&crc32c(&healthy_page).to_le_bytes());
        dwb.extend_from_slice(&healthy_page);
        dwb.extend_from_slice(b"DWB_DONE");
        std::fs::write(Pager::doublewrite_path_for(&db_path), &dwb).unwrap();

        // Tear the second half (8KB) of Page 2 in .dtdb with zeros!
        f.seek(SeekFrom::Start(target_offset + (PAGE_SIZE as u64 / 2)))
            .unwrap();
        f.write_all(&vec![0u8; PAGE_SIZE / 2]).unwrap();
        f.sync_all().unwrap();
    }

    // Reopen MUST heal Page 2 from .dtdwb, delete .dtdwb, and pass PRAGMA integrity_check!
    {
        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        assert!(
            !Pager::doublewrite_path_for(&db_path).exists(),
            ".dtdwb must be removed after recovery"
        );
        assert_eq!(
            db.execute_sql("SELECT COUNT(*) FROM docs").unwrap().rows[0][0],
            Value::Int64(250)
        );
        let check = db.execute_sql("PRAGMA integrity_check").unwrap();
        assert_eq!(check.rows, vec![vec![Value::Text("ok".into())]]);
    }

    // Also verify a truncated/incomplete .dtdwb (crash BEFORE DWB_DONE) is safely discarded!
    std::fs::write(Pager::doublewrite_path_for(&db_path), b"DTDWB001\x01\x00\x00\x00TRUNCATED")
        .unwrap();
    {
        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        assert!(!Pager::doublewrite_path_for(&db_path).exists());
        assert_eq!(
            db.execute_sql("SELECT COUNT(*) FROM docs").unwrap().rows[0][0],
            Value::Int64(250)
        );
    }

    cleanup(&db_path);
}

#[test]
fn no_steal_uncommitted_crash_never_leaks_dirty_pages() {
    let mut db_path = std::env::temp_dir();
    db_path.push(format!("dovetail_nosteal_live_{}.dtdb", std::process::id()));
    let mut crash_path = std::env::temp_dir();
    crash_path.push(format!("dovetail_nosteal_crash_{}.dtdb", std::process::id()));
    cleanup(&db_path);
    cleanup(&crash_path);

    let db = Arc::new(
        Database::open(
            &db_path,
            DatabaseOptions {
                buffer_pool_pages: 32, // Tiny pool to maximize eviction pressure
                ..DatabaseOptions::default()
            },
        )
        .unwrap(),
    );
    db.execute_sql("CREATE TABLE ledger (id BIGINT PRIMARY KEY, bal BIGINT NOT NULL, note TEXT)")
        .unwrap();
    for i in 1..=100i64 {
        db.execute_sql(&format!(
            "INSERT INTO ledger VALUES ({}, 1000, 'committed_{}')",
            i, i
        ))
        .unwrap();
    }
    db.checkpoint().unwrap();

    // Open explicit transaction, modify existing rows & insert new rows WITHOUT committing!
    let mut conn = Connection::new(db.clone());
    conn.execute_sql("BEGIN").unwrap();
    for i in 1..=20i64 {
        conn.execute_sql(&format!(
            "UPDATE ledger SET bal = 999999, note = 'UNCOMMITTED' WHERE id = {}",
            i
        ))
        .unwrap();
    }
    for i in 101..=130i64 {
        conn.execute_sql(&format!(
            "INSERT INTO ledger VALUES ({}, 777777, 'GHOST_ROW')",
            i
        ))
        .unwrap();
    }

    // Even if a checkpoint triggers WHILE this uncommitted transaction is active, NO-STEAL
    // must keep uncommitted dirty pages off disk!
    db.checkpoint().unwrap();

    // Simulate instantaneous power loss (SIGKILL — Connection::drop NEVER runs!) by copying
    // the live on-disk .dtdb and .dtwal files right now while `conn` is still open.
    std::fs::copy(&db_path, &crash_path).unwrap();
    if wal_path_for(&db_path).exists() {
        std::fs::copy(wal_path_for(&db_path), wal_path_for(&crash_path)).unwrap();
    }

    // Reopen the power-cut snapshot: ZERO uncommitted changes and ZERO ghost rows!
    {
        let recovered = Database::open(&crash_path, DatabaseOptions::default()).unwrap();
        let check = recovered.execute_sql("PRAGMA integrity_check").unwrap();
        assert_eq!(check.rows, vec![vec![Value::Text("ok".into())]]);

        let cnt = recovered
            .execute_sql("SELECT COUNT(*), SUM(bal) FROM ledger")
            .unwrap();
        assert_eq!(cnt.rows[0][0], Value::Int64(100));
        assert_eq!(cnt.rows[0][1], Value::Decimal(dovetail_common::Decimal { mantissa: 100_000, scale: 0 }));

        let ghosts = recovered
            .execute_sql("SELECT COUNT(*) FROM ledger WHERE id > 100 OR bal = 999999")
            .unwrap();
        assert_eq!(ghosts.rows[0][0], Value::Int64(0));
    }

    conn.execute_sql("ROLLBACK").unwrap();
    drop(conn);
    drop(db);
    cleanup(&db_path);
    cleanup(&crash_path);
}

#[test]
fn pragma_integrity_check_detects_silent_disk_bit_flip() {
    let mut db_path = std::env::temp_dir();
    db_path.push(format!("dovetail_integrity_bitflip_{}.dtdb", std::process::id()));
    cleanup(&db_path);

    let big_text = "INTEGRITY_OVERFLOW_PAYLOAD_".repeat(900); // ~24KB -> exercises overflow chain!
    {
        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        db.execute_sql("CREATE TABLE files (id BIGINT PRIMARY KEY, name TEXT, body TEXT)")
            .unwrap();
        db.execute_sql("CREATE INDEX idx_files_name ON files (name)")
            .unwrap();
        db.execute_sql(&format!(
            "INSERT INTO files VALUES (1, 'alpha', '{}'), (2, 'beta', 'inline')",
            big_text
        ))
        .unwrap();
        db.checkpoint().unwrap();

        // Healthy DB -> both integrity_check and quick_check return "ok"
        assert_eq!(
            db.execute_sql("PRAGMA integrity_check").unwrap().rows,
            vec![vec![Value::Text("ok".into())]]
        );
        assert_eq!(
            db.execute_sql("PRAGMA quick_check").unwrap().rows,
            vec![vec![Value::Text("ok".into())]]
        );

        // Flip 1 single bit in Page 2 on disk WHILE the DB is still open & cached warm in RAM!
        {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&db_path)
                .unwrap();
            let pos = (2 * PAGE_SIZE + 512) as u64;
            let mut b = [0u8; 1];
            f.seek(SeekFrom::Start(pos)).unwrap();
            f.read_exact(&mut b).unwrap();
            b[0] ^= 0x01;
            f.seek(SeekFrom::Start(pos)).unwrap();
            f.write_all(&b).unwrap();
            f.sync_all().unwrap();
        }

        // PRAGMA integrity_check MUST detect the silent disk bit-flip immediately without panicking!
        let live_res = db.execute_sql("PRAGMA integrity_check").unwrap();
        assert_ne!(
            live_res.rows,
            vec![vec![Value::Text("ok".into())]],
            "Live PRAGMA integrity_check must detect silent disk bit-flip"
        );
        let msg = format!("{:?}", live_res.rows);
        assert!(
            msg.contains("CRC32C") || msg.contains("Checksum") || msg.contains("checksum"),
            "Expected checksum diagnostic, got: {}",
            msg
        );
    }

    // Reopening and checking again must also report corruption cleanly without panicking!
    {
        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        let res = db.execute_sql("PRAGMA integrity_check").unwrap();
        assert_ne!(res.rows, vec![vec![Value::Text("ok".into())]]);
    }

    cleanup(&db_path);
}
