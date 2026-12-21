//! Regression tests for persistent narrow PostgreSQL column OID metadata (§12).
//!
//! Verifies that `INT2 (21)`, `INT4 (23)`, `FLOAT4 (700)`, `OID (26)` — alongside
//! standard `INT8 (20)`, `FLOAT8 (701)`, `TEXT (25)`, `BOOL (16)` — remain
//! identical across:
//! 1. Immediately after `CREATE TABLE`
//! 2. New PG Wire session
//! 3. PG Wire server restart (same open DB)
//! 4. Full `Database::open` reopen from disk (clean & after `ALTER TABLE`)
//! Both `RowDescription` wire OIDs and `pg_catalog.pg_attribute` are checked.

use dovetail_db::{Database, DatabaseOptions};
use dovetail_pgwire::{PgServerConfig, PgWireServer};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_db_path(tag: &str) -> std::path::PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("dt_meta_persist_{}_{}.dtdb", tag, ts))
}

fn cleanup_db(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{}.dtwal", path.display()));
    let _ = std::fs::remove_file(format!("{}.dtdwb", path.display()));
    let _ = std::fs::remove_file(format!("{}.lock", path.display()));
}

struct MiniPgClient {
    stream: TcpStream,
}

impl MiniPgClient {
    fn connect(addr: SocketAddr) -> Self {
        let mut stream = TcpStream::connect(addr).expect("connect pgwire");
        stream.set_nodelay(true).unwrap();

        // StartupMessage v3.0
        let mut payload = Vec::new();
        payload.extend_from_slice(&196608i32.to_be_bytes());
        payload.extend_from_slice(b"user\0postgres\0database\0dovetail\0\0");
        let len = (payload.len() + 4) as i32;
        stream.write_all(&len.to_be_bytes()).unwrap();
        stream.write_all(&payload).unwrap();
        stream.flush().unwrap();

        let mut c = Self { stream };
        c.read_until_rfq();
        c
    }

    fn read_msg(&mut self) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 5];
        self.stream.read_exact(&mut hdr).expect("read header");
        let tag = hdr[0];
        let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut body = vec![0u8; len - 4];
        if !body.is_empty() {
            self.stream.read_exact(&mut body).expect("read body");
        }
        (tag, body)
    }

    fn read_until_rfq(&mut self) {
        loop {
            let (tag, body) = self.read_msg();
            if tag == b'E' {
                panic!("unexpected error during startup: {:?}", String::from_utf8_lossy(&body));
            }
            if tag == b'Z' {
                break;
            }
        }
    }

    /// Runs Simple Query and returns `(Vec<(col_name, type_oid, type_size)>, Vec<Vec<Option<String>>>)`.
    fn simple_query(&mut self, sql: &str) -> (Vec<(String, i32, i16)>, Vec<Vec<Option<String>>>) {
        let mut msg = Vec::with_capacity(sql.len() + 6);
        msg.push(b'Q');
        msg.extend_from_slice(&((sql.len() + 5) as i32).to_be_bytes());
        msg.extend_from_slice(sql.as_bytes());
        msg.push(0);
        self.stream.write_all(&msg).unwrap();
        self.stream.flush().unwrap();

        let mut cols = Vec::new();
        let mut rows = Vec::new();
        loop {
            let (tag, body) = self.read_msg();
            match tag {
                b'T' => {
                    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
                    let mut pos = 2usize;
                    for _ in 0..count {
                        let end = body[pos..].iter().position(|&b| b == 0).unwrap() + pos;
                        let name = String::from_utf8(body[pos..end].to_vec()).unwrap();
                        pos = end + 1;
                        // table_oid(4), col_attr(2), type_oid(4), type_size(2), type_mod(4), fmt(2)
                        let type_oid = i32::from_be_bytes(body[pos + 6..pos + 10].try_into().unwrap());
                        let type_size = i16::from_be_bytes(body[pos + 10..pos + 12].try_into().unwrap());
                        pos += 18;
                        cols.push((name, type_oid, type_size));
                    }
                }
                b'D' => {
                    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
                    let mut pos = 2usize;
                    let mut row = Vec::with_capacity(count);
                    for _ in 0..count {
                        let flen = i32::from_be_bytes(body[pos..pos + 4].try_into().unwrap());
                        pos += 4;
                        if flen < 0 {
                            row.push(None);
                        } else {
                            let s = String::from_utf8(body[pos..pos + flen as usize].to_vec()).unwrap();
                            pos += flen as usize;
                            row.push(Some(s));
                        }
                    }
                    rows.push(row);
                }
                b'E' => {
                    panic!(
                        "query '{}' returned error: {}",
                        sql,
                        String::from_utf8_lossy(&body)
                    );
                }
                b'Z' => break,
                _ => {}
            }
        }
        (cols, rows)
    }

    fn close(mut self) {
        let _ = self.stream.write_all(&[b'X', 0, 0, 0, 4]);
        let _ = self.stream.flush();
    }
}

fn assert_expected_oids(addr: SocketAddr, stage: &str) {
    let mut c = MiniPgClient::connect(addr);
    let (cols, rows) = c.simple_query(
        "SELECT id, c_i2, c_i4, c_i8, c_f4, c_f8, c_oid, c_txt, c_bool FROM oid_persist_t ORDER BY id",
    );
    assert_eq!(rows.len(), 1, "[{}] expected 1 row", stage);
    let expected: Vec<(&str, i32, i16)> = vec![
        ("id", 23, 4),      // INT4 / SERIAL
        ("c_i2", 21, 2),    // INT2 / SMALLINT
        ("c_i4", 23, 4),    // INT4 / INTEGER
        ("c_i8", 20, 8),    // INT8 / BIGINT
        ("c_f4", 700, 4),   // FLOAT4 / REAL
        ("c_f8", 701, 8),   // FLOAT8 / DOUBLE PRECISION
        ("c_oid", 26, 4),   // OID
        ("c_txt", 25, -1),  // TEXT
        ("c_bool", 16, 1),  // BOOL
    ];
    assert_eq!(cols.len(), expected.len(), "[{}] column count mismatch", stage);
    for (got, exp) in cols.iter().zip(expected.iter()) {
        assert_eq!(
            (got.0.as_str(), got.1, got.2),
            *exp,
            "[{}] RowDescription mismatch for column {}",
            stage,
            exp.0
        );
    }

    // Also verify pg_catalog.pg_attribute reflects the persisted narrow OIDs!
    let (_, attr_rows) = c.simple_query(
        "SELECT attname, atttypid, attlen FROM pg_catalog.pg_attribute WHERE attname IN ('c_i2','c_i4','c_i8','c_f4','c_f8','c_oid') ORDER BY attname",
    );
    let attr_map: std::collections::HashMap<String, (i64, i64)> = attr_rows
        .into_iter()
        .map(|r| {
            let name = r[0].clone().unwrap();
            let oid: i64 = r[1].as_deref().unwrap().parse().unwrap();
            let len: i64 = r[2].as_deref().unwrap().parse().unwrap();
            (name, (oid, len))
        })
        .collect();
    assert_eq!(attr_map.get("c_i2"), Some(&(21, 2)), "[{}] pg_attribute c_i2", stage);
    assert_eq!(attr_map.get("c_i4"), Some(&(23, 4)), "[{}] pg_attribute c_i4", stage);
    assert_eq!(attr_map.get("c_i8"), Some(&(20, 8)), "[{}] pg_attribute c_i8", stage);
    assert_eq!(attr_map.get("c_f4"), Some(&(700, 4)), "[{}] pg_attribute c_f4", stage);
    assert_eq!(attr_map.get("c_f8"), Some(&(701, 8)), "[{}] pg_attribute c_f8", stage);
    assert_eq!(attr_map.get("c_oid"), Some(&(26, 4)), "[{}] pg_attribute c_oid", stage);
    c.close();
}

#[test]
fn narrow_pg_oids_persist_across_session_restart_and_reopen() {
    let path = temp_db_path("four_stage");
    cleanup_db(&path);

    let cfg = PgServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        ..PgServerConfig::default()
    };

    // Stage 1 & 2: CREATE TABLE, verify immediately and in a fresh session
    {
        let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
        let srv = PgWireServer::bind(db.clone(), cfg.clone()).unwrap();
        let addr = srv.local_addr().unwrap();
        let mut handle = srv.spawn_background().unwrap();

        {
            let mut c = MiniPgClient::connect(addr);
            c.simple_query(
                "CREATE TABLE oid_persist_t (
                    id INT4 PRIMARY KEY,
                    c_i2 SMALLINT,
                    c_i4 INTEGER,
                    c_i8 BIGINT,
                    c_f4 REAL,
                    c_f8 DOUBLE PRECISION,
                    c_oid OID,
                    c_txt TEXT,
                    c_bool BOOLEAN
                )",
            );
            c.simple_query(
                "INSERT INTO oid_persist_t VALUES (1, 12, 3456, 9876543210, 1.5, 2.75, 42, 'ok', true)",
            );
            // Stage 1: same session immediately after CREATE TABLE
            let (cols, _) = c.simple_query("SELECT c_i2, c_i4, c_f4, c_oid FROM oid_persist_t");
            assert_eq!(cols[0].1, 21);
            assert_eq!(cols[1].1, 23);
            assert_eq!(cols[2].1, 700);
            assert_eq!(cols[3].1, 26);
            c.close();
        }

        // Stage 2: new session against same running server
        assert_expected_oids(addr, "stage2_new_session");
        handle.stop();

        // Stage 3: server restart against same already-open Database
        let srv2 = PgWireServer::bind(db.clone(), cfg.clone()).unwrap();
        let addr2 = srv2.local_addr().unwrap();
        let mut handle2 = srv2.spawn_background().unwrap();
        assert_expected_oids(addr2, "stage3_server_restart");
        handle2.stop();
        db.checkpoint().unwrap();
    }

    // Stage 4: full Database::open reopen from disk + new PgWireServer
    {
        let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
        let srv = PgWireServer::bind(db.clone(), cfg.clone()).unwrap();
        let addr = srv.local_addr().unwrap();
        let mut handle = srv.spawn_background().unwrap();
        assert_expected_oids(addr, "stage4_database_reopen");

        // Also test ALTER TABLE ADD COLUMN with narrow FLOAT4 + reopen!
        {
            let mut c = MiniPgClient::connect(addr);
            c.simple_query("ALTER TABLE oid_persist_t ADD COLUMN extra_f4 FLOAT4");
            let (cols, _) = c.simple_query("SELECT extra_f4 FROM oid_persist_t");
            assert_eq!(cols[0].1, 700, "ALTER TABLE ADD COLUMN FLOAT4 OID");
            c.close();
        }
        handle.stop();
        db.checkpoint().unwrap();
        db.vacuum().unwrap();
    }

    // Stage 5: verify ALTER TABLE + VACUUM narrow OIDs survive another reopen
    {
        let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
        let srv = PgWireServer::bind(db.clone(), cfg).unwrap();
        let addr = srv.local_addr().unwrap();
        let mut handle = srv.spawn_background().unwrap();
        let mut c = MiniPgClient::connect(addr);
        let (cols, _) = c.simple_query("SELECT c_i2, c_i4, c_f4, extra_f4 FROM oid_persist_t");
        assert_eq!(cols[0].1, 21);
        assert_eq!(cols[1].1, 23);
        assert_eq!(cols[2].1, 700);
        assert_eq!(cols[3].1, 700);
        c.close();
        handle.stop();
    }

    cleanup_db(&path);
}

#[test]
fn embedded_created_table_preserves_narrow_oids_in_pgwire() {
    let path = temp_db_path("embedded_to_pgwire");
    cleanup_db(&path);

    {
        let db = Database::open(&path, DatabaseOptions::default()).unwrap();
        db.execute_sql(
            "CREATE TABLE emb_t (id INT4 PRIMARY KEY, s SMALLINT, r REAL)",
        )
        .unwrap();
        db.execute_sql("INSERT INTO emb_t VALUES (1, 7, 3.25)").unwrap();
        db.checkpoint().unwrap();
    }

    {
        let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
        let cfg = PgServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            ..PgServerConfig::default()
        };
        let srv = PgWireServer::bind(db, cfg).unwrap();
        let addr = srv.local_addr().unwrap();
        let mut handle = srv.spawn_background().unwrap();

        let mut c = MiniPgClient::connect(addr);
        let (cols, rows) = c.simple_query("SELECT id, s, r FROM emb_t");
        assert_eq!(rows.len(), 1);
        assert_eq!(cols[0].1, 23);
        assert_eq!(cols[1].1, 21);
        assert_eq!(cols[2].1, 700);
        c.close();
        handle.stop();
    }

    cleanup_db(&path);
}
