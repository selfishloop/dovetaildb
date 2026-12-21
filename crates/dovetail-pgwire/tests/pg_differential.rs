//! Permanent PostgreSQL 18 Differential Wire-Protocol Regression Suite (#52 + #47 regressions).
//!
//! Runs automatically in `cargo test -p dovetail-pgwire` and `cargo test --workspace` using
//! strict PostgreSQL 18 protocol invariants (message sequence, message type, SQLSTATE,
//! ReadyForQuery I/T/E, CommandComplete tags, RowDescription column OIDs, portal cleanup,
//! and logical side effects).
//!
//! When `DOVETAIL_PG_REF_ADDR` is set (e.g. `127.0.0.1:15432`, with optional
//! `DOVETAIL_PG_REF_USER`, `DOVETAIL_PG_REF_PASS`, `DOVETAIL_PG_REF_DB`), EVERY wire trace
//! is ALSO executed live against real PostgreSQL and asserted byte/token-for-token identical!

use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dovetail_db::{Database, DatabaseOptions};
use dovetail_pgwire::wire::{
    read_cstr, read_i16, read_i32, OID_INT4, OID_INT8, PG_PROTOCOL_V3,
};
use dovetail_pgwire::{PgServerConfig, PgWireServer};

struct MiniPgClient {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
}

impl MiniPgClient {
    fn connect(addr: SocketAddr, user: &str, pass: Option<&str>, db: &str) -> Result<Self, String> {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .map_err(|e| format!("connect {}: {}", addr, e))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let rstream = stream.try_clone().map_err(|e| e.to_string())?;
        let mut cli = Self {
            reader: BufReader::new(rstream),
            writer: BufWriter::new(stream),
        };
        // StartupMessage
        let mut body = Vec::new();
        body.extend_from_slice(&PG_PROTOCOL_V3.to_be_bytes());
        for (k, v) in [("user", user), ("database", db)] {
            body.extend_from_slice(k.as_bytes());
            body.push(0);
            body.extend_from_slice(v.as_bytes());
            body.push(0);
        }
        body.push(0);
        let total = (body.len() + 4) as i32;
        cli.writer.write_all(&total.to_be_bytes()).map_err(|e| e.to_string())?;
        cli.writer.write_all(&body).map_err(|e| e.to_string())?;
        cli.writer.flush().map_err(|e| e.to_string())?;

        loop {
            let (tag, msg) = cli.read_msg()?;
            match tag {
                b'R' => {
                    let mut p = 0;
                    let auth = read_i32(&msg, &mut p).map_err(|e| e.to_string())?;
                    if auth == 3 {
                        let pw = pass.unwrap_or("");
                        let mut pb = Vec::from(pw.as_bytes());
                        pb.push(0);
                        cli.send_msg(b'p', &pb)?;
                        cli.flush()?;
                    } else if auth != 0 {
                        return Err(format!("unsupported auth code {}", auth));
                    }
                }
                b'E' => return Err(format!("startup error: {:?}", String::from_utf8_lossy(&msg))),
                b'Z' => return Ok(cli),
                _ => {}
            }
        }
    }

    fn send_msg(&mut self, tag: u8, body: &[u8]) -> Result<(), String> {
        self.writer.write_all(&[tag]).map_err(|e| e.to_string())?;
        let len = (body.len() + 4) as i32;
        self.writer.write_all(&len.to_be_bytes()).map_err(|e| e.to_string())?;
        self.writer.write_all(body).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), String> {
        self.writer.flush().map_err(|e| e.to_string())
    }

    fn read_msg(&mut self) -> Result<(u8, Vec<u8>), String> {
        let mut hdr = [0u8; 5];
        self.reader.read_exact(&mut hdr).map_err(|e| e.to_string())?;
        let tag = hdr[0];
        let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        if len < 4 {
            return Err(format!("bad message len {}", len));
        }
        let mut body = vec![0u8; len - 4];
        self.reader.read_exact(&mut body).map_err(|e| e.to_string())?;
        Ok((tag, body))
    }

    fn send_query(&mut self, sql: &str) -> Result<(), String> {
        let mut b = Vec::from(sql.as_bytes());
        b.push(0);
        self.send_msg(b'Q', &b)
    }

    fn send_parse(&mut self, name: &str, sql: &str, oids: &[i32]) -> Result<(), String> {
        let mut b = Vec::new();
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        b.extend_from_slice(sql.as_bytes());
        b.push(0);
        b.extend_from_slice(&(oids.len() as i16).to_be_bytes());
        for &o in oids {
            b.extend_from_slice(&o.to_be_bytes());
        }
        self.send_msg(b'P', &b)
    }

    fn send_bind(
        &mut self,
        portal: &str,
        stmt: &str,
        pfmts: &[i16],
        params: &[Option<&[u8]>],
        rfmts: &[i16],
    ) -> Result<(), String> {
        let mut b = Vec::new();
        b.extend_from_slice(portal.as_bytes());
        b.push(0);
        b.extend_from_slice(stmt.as_bytes());
        b.push(0);
        b.extend_from_slice(&(pfmts.len() as i16).to_be_bytes());
        for &f in pfmts {
            b.extend_from_slice(&f.to_be_bytes());
        }
        b.extend_from_slice(&(params.len() as i16).to_be_bytes());
        for p in params {
            match p {
                None => b.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(bytes) => {
                    b.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                    b.extend_from_slice(bytes);
                }
            }
        }
        b.extend_from_slice(&(rfmts.len() as i16).to_be_bytes());
        for &f in rfmts {
            b.extend_from_slice(&f.to_be_bytes());
        }
        self.send_msg(b'B', &b)
    }

    fn send_describe(&mut self, kind: u8, name: &str) -> Result<(), String> {
        let mut b = Vec::new();
        b.push(kind);
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        self.send_msg(b'D', &b)
    }

    fn send_execute(&mut self, portal: &str, max_rows: i32) -> Result<(), String> {
        let mut b = Vec::new();
        b.extend_from_slice(portal.as_bytes());
        b.push(0);
        b.extend_from_slice(&max_rows.to_be_bytes());
        self.send_msg(b'E', &b)
    }

    fn send_close(&mut self, kind: u8, name: &str) -> Result<(), String> {
        let mut b = Vec::new();
        b.push(kind);
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        self.send_msg(b'C', &b)
    }

    fn send_flush(&mut self) -> Result<(), String> {
        self.send_msg(b'H', &[])
    }

    fn send_sync(&mut self) -> Result<(), String> {
        self.send_msg(b'S', &[])
    }

    fn terminate(&mut self) {
        let _ = self.send_msg(b'X', &[]);
        let _ = self.flush();
    }

    fn drain_until_ready(&mut self, record_row_oids: bool) -> Result<Vec<String>, String> {
        let mut trace = Vec::new();
        loop {
            let (tag, body) = self.read_msg()?;
            match tag {
                b'1' => trace.push("1".into()),
                b'2' => trace.push("2".into()),
                b'3' => trace.push("3".into()),
                b'n' => trace.push("n".into()),
                b'I' => trace.push("I".into()),
                b's' => trace.push("s".into()),
                b't' => {
                    if record_row_oids {
                        let mut p = 0;
                        let n = read_i16(&body, &mut p).unwrap_or(0);
                        let mut oids = Vec::new();
                        for _ in 0..n {
                            oids.push(read_i32(&body, &mut p).unwrap_or(0).to_string());
                        }
                        trace.push(format!("t({})", oids.join(",")));
                    } else {
                        trace.push("t".into());
                    }
                }
                b'T' => {
                    if record_row_oids {
                        let mut p = 0;
                        let nc = read_i16(&body, &mut p).unwrap_or(0);
                        let mut meta = Vec::new();
                        for _ in 0..nc {
                            let cname = read_cstr(&body, &mut p).unwrap_or_default();
                            let _tbl = read_i32(&body, &mut p).unwrap_or(0);
                            let _att = read_i16(&body, &mut p).unwrap_or(0);
                            let oid = read_i32(&body, &mut p).unwrap_or(0);
                            let _sz = read_i16(&body, &mut p).unwrap_or(0);
                            let _mod = read_i32(&body, &mut p).unwrap_or(0);
                            let fmt = read_i16(&body, &mut p).unwrap_or(0);
                            meta.push(format!("{}:{}:{}", cname, oid, fmt));
                        }
                        trace.push(format!("T({})", meta.join(",")));
                    } else {
                        trace.push("T".into());
                    }
                }
                b'D' => {
                    let mut p = 0;
                    let nc = read_i16(&body, &mut p).unwrap_or(0);
                    let mut cells = Vec::new();
                    for _ in 0..nc {
                        let len = read_i32(&body, &mut p).unwrap_or(-1);
                        if len < 0 {
                            cells.push("NULL".into());
                        } else {
                            let u = len as usize;
                            let slice = &body[p..p + u];
                            // If valid UTF-8 printable, emit string; else hex for binary checks
                            if record_row_oids {
                                let hex: String = slice.iter().map(|b| format!("{:02x}", b)).collect();
                                cells.push(format!("0x{}", hex));
                            } else {
                                cells.push(String::from_utf8_lossy(slice).into_owned());
                            }
                            p += u;
                        }
                    }
                    trace.push(format!("D({})", cells.join(",")));
                }
                b'C' => {
                    let mut p = 0;
                    let ct = read_cstr(&body, &mut p).unwrap_or_default();
                    trace.push(format!("C({})", ct));
                }
                b'E' => {
                    let mut p = 0;
                    let mut code = String::new();
                    while p < body.len() {
                        let k = body[p];
                        p += 1;
                        if k == 0 {
                            break;
                        }
                        if let Ok(v) = read_cstr(&body, &mut p) {
                            if k == b'C' {
                                code = v;
                            }
                        }
                    }
                    trace.push(format!("E({})", code));
                }
                b'Z' => {
                    let st = *body.first().unwrap_or(&b'?') as char;
                    trace.push(format!("Z({})", st));
                    return Ok(trace);
                }
                _ => {}
            }
        }
    }

    fn exec_simple(&mut self, sql: &str) -> Result<Vec<String>, String> {
        self.send_query(sql)?;
        self.flush()?;
        self.drain_until_ready(false)
    }
}

fn run_differential_suite(
    addr: SocketAddr,
    user: &str,
    pass: Option<&str>,
    db: &str,
) -> Result<Vec<(String, Vec<String>)>, String> {
    let mut c = MiniPgClient::connect(addr, user, pass, db)?;
    let mut out = Vec::new();

    // 13: TIMESTAMP vs TIMESTAMPTZ differential parity + Java JDBC +00/+03:00/-05:00 + invalid rejection!
    {
        let _ = c.exec_simple("SET TIME ZONE 'UTC';");
        let _ = c.exec_simple("DROP TABLE IF EXISTS diff_ts;");
        let _ = c.exec_simple(
            "CREATE TABLE diff_ts (id INT PRIMARY KEY, ts TIMESTAMP, tstz TIMESTAMPTZ);",
        );
        let mut tr = Vec::new();
        // JDBC-style text parameters (OID 0 unspecified, exact +00 / +03:00 / -05:00 suffixes)
        c.send_parse(
            "ts_ins",
            "INSERT INTO diff_ts (id, ts, tstz) VALUES ($1, $2, $3)",
            &[],
        )?;
        c.send_bind(
            "",
            "ts_ins",
            &[0, 0, 0],
            &[
                Some(b"1"),
                Some(b"2026-06-15 12:34:56+00"),
                Some(b"2026-06-15 12:34:56+00"),
            ],
            &[],
        )?;
        c.send_execute("", 0)?;
        c.send_bind(
            "",
            "ts_ins",
            &[0, 0, 0],
            &[
                Some(b"2"),
                Some(b"2026-06-15 12:34:56+03:00"),
                Some(b"2026-06-15 12:34:56+03:00"),
            ],
            &[],
        )?;
        c.send_execute("", 0)?;
        c.send_bind(
            "",
            "ts_ins",
            &[0, 0, 0],
            &[
                Some(b"3"),
                Some(b"2026-06-15 12:34:56-05:00"),
                Some(b"2026-06-15 12:34:56-05:00"),
            ],
            &[],
        )?;
        c.send_execute("", 0)?;
        c.send_sync()?;
        c.flush()?;
        tr.extend(c.drain_until_ready(false)?);
        let _ = c.exec_simple("DEALLOCATE ts_ins;");

        // Verify OIDs (1114 vs 1184) and exact values including seconds `56`!
        c.send_parse("ts_sel", "SELECT id, ts, tstz FROM diff_ts ORDER BY id", &[])?;
        c.send_describe(b'S', "ts_sel")?;
        c.send_bind("", "ts_sel", &[], &[], &[])?;
        c.send_execute("", 0)?;
        c.send_sync()?;
        c.flush()?;
        tr.extend(c.drain_until_ready(true)?);
        let _ = c.exec_simple("DEALLOCATE ts_sel;");

        // Verify invalid timestamps are rejected (22008 / 22007) and never silently become 0!
        tr.extend(c.exec_simple("SELECT CAST('2026-02-30 12:34:56' AS TIMESTAMP);")?);
        tr.extend(c.exec_simple("SELECT CAST('2026-06-15 12:34:xx' AS TIMESTAMP);")?);
        let _ = c.exec_simple("DROP TABLE IF EXISTS diff_ts;");
        out.push(("13_timestamp_and_timestamptz_parity".into(), tr));
    }

    let _ = c.exec_simple("DROP TABLE IF EXISTS diff_probe;");
    let r = c.exec_simple("CREATE TABLE diff_probe (id INTEGER PRIMARY KEY, big_v BIGINT);")?;
    if r.iter().any(|t| t.starts_with("E(")) {
        return Err(format!("setup failed: {:?}", r));
    }

    // 1-4: Extended query error recovery, skip-until-Sync, Flush ('H') & Simple Query ('Q') during failed cycle
    for (name, send_h, send_q, swap_qh) in [
        ("01_p45_H_Q_S", true, true, false),
        ("02_p45_Q_S_noH", false, true, false),
        ("03_p45_H_S_noQ", true, false, false),
        ("04_p45_Q_H_S_swapped", true, true, true),
    ] {
        let _ = c.exec_simple("DELETE FROM diff_probe;");
        c.send_parse("bad_p", "SELECT * FROM no_such_tbl_diff52", &[])?;
        c.send_bind("", "bad_p", &[], &[], &[0])?;
        c.send_execute("", 0)?;
        if swap_qh {
            if send_q {
                c.send_query("INSERT INTO diff_probe VALUES (1, 100);")?;
            }
            if send_h {
                c.send_flush()?;
            }
        } else {
            if send_h {
                c.send_flush()?;
            }
            if send_q {
                c.send_query("INSERT INTO diff_probe VALUES (1, 100);")?;
            }
        }
        c.send_sync()?;
        c.flush()?;
        let mut tr = c.drain_until_ready(false)?;
        tr.extend(c.exec_simple("SELECT COUNT(*) FROM diff_probe;")?);
        tr.extend(c.exec_simple("SELECT 1;")?);
        out.push((name.into(), tr));
    }

    // 5-7: Aborted transaction COMMIT / END / ROLLBACK + ReadyForQuery I/T/E
    for (name, end_cmd) in [
        ("05_txn_abort_ROLLBACK", "ROLLBACK;"),
        ("06_txn_abort_COMMIT", "COMMIT;"),
        ("07_txn_abort_END", "END;"),
    ] {
        let _ = c.exec_simple("DELETE FROM diff_probe;");
        let mut tr = Vec::new();
        for sql in [
            "BEGIN;",
            "INSERT INTO diff_probe VALUES (10, 1000);",
            "SELECT * FROM no_such_tbl_diff52;",
            "SELECT 1;",
            end_cmd,
            "SELECT COUNT(*) FROM diff_probe;",
        ] {
            tr.extend(c.exec_simple(sql)?);
        }
        out.push((name.into(), tr));
    }

    // 8: Duplicate prepared statement (42P05)
    {
        c.send_parse("dup_diff52", "SELECT 1", &[])?;
        c.send_parse("dup_diff52", "SELECT 2", &[])?;
        c.send_sync()?;
        c.flush()?;
        let tr = c.drain_until_ready(false)?;
        let _ = c.exec_simple("DEALLOCATE dup_diff52;");
        out.push(("08_dup_stmt_42P05".into(), tr));
    }

    // 9: Invalid Bind parameter count (08P01)
    {
        c.send_parse(
            "two_diff52",
            "SELECT id FROM diff_probe WHERE id = $1 OR id = $2",
            &[OID_INT4, OID_INT4],
        )?;
        c.send_bind("", "two_diff52", &[0], &[Some(b"1")], &[0])?;
        c.send_execute("", 0)?;
        c.send_sync()?;
        c.flush()?;
        let tr = c.drain_until_ready(false)?;
        let _ = c.exec_simple("DEALLOCATE two_diff52;");
        out.push(("09_bind_wrong_count_08P01".into(), tr));
    }

    // 10: Duplicate PRIMARY KEY (23505) + preserved value
    {
        let _ = c.exec_simple("DELETE FROM diff_probe;");
        let _ = c.exec_simple("INSERT INTO diff_probe VALUES (7, 777);");
        c.send_parse("ins_diff52", "INSERT INTO diff_probe VALUES ($1, $2)", &[OID_INT4, OID_INT8])?;
        c.send_bind("", "ins_diff52", &[0, 0], &[Some(b"7"), Some(b"999")], &[0])?;
        c.send_execute("", 0)?;
        c.send_sync()?;
        c.flush()?;
        let mut tr = c.drain_until_ready(false)?;
        tr.extend(c.exec_simple("SELECT big_v FROM diff_probe WHERE id = 7;")?);
        let _ = c.exec_simple("DEALLOCATE ins_diff52;");
        out.push(("10_exec_pk_dup_23505".into(), tr));
    }

    // 11: Portal cleanup on Close ('C'/'P') and COMMIT/ROLLBACK
    {
        let _ = c.exec_simple("DELETE FROM diff_probe;");
        let _ = c.exec_simple("INSERT INTO diff_probe VALUES (1, 10), (2, 20), (3, 30);");
        c.send_parse("p_cur", "SELECT id FROM diff_probe ORDER BY id", &[])?;
        c.send_bind("my_portal", "p_cur", &[], &[], &[0])?;
        c.send_execute("my_portal", 1)?; // PortalSuspended ('s')
        c.send_close(b'P', "my_portal")?; // CloseComplete ('3')
        c.send_execute("my_portal", 1)?; // Portal no longer exists -> 34000
        c.send_sync()?;
        c.flush()?;
        let tr = c.drain_until_ready(false)?;
        let _ = c.exec_simple("DEALLOCATE p_cur;");
        out.push(("11_portal_cleanup_34000".into(), tr));
    }

    // 12: Describe('S') metadata OIDs for COUNT(*), INT4, BIGINT + binary wire encoding (#47 regression!)
    {
        c.send_parse("oid_cnt", "SELECT COUNT(*) AS cnt FROM diff_probe", &[])?;
        c.send_describe(b'S', "oid_cnt")?;
        c.send_sync()?;
        c.flush()?;
        let mut tr = c.drain_until_ready(true)?;
        let _ = c.exec_simple("DEALLOCATE oid_cnt;");

        c.send_parse("oid_cols", "SELECT id, big_v FROM diff_probe WHERE id = $1", &[])?;
        c.send_describe(b'S', "oid_cols")?;
        let p_id: i32 = 2;
        c.send_bind("", "oid_cols", &[1], &[Some(&p_id.to_be_bytes())], &[1, 1])?;
        c.send_execute("", 0)?;
        c.send_sync()?;
        c.flush()?;
        tr.extend(c.drain_until_ready(true)?);
        let _ = c.exec_simple("DEALLOCATE oid_cols;");
        out.push(("12_metadata_oids_and_binary_int4_int8".into(), tr));
    }

    // 13: TIMESTAMP vs TIMESTAMPTZ differential parity + Java JDBC +00/+03:00/-05:00 + invalid rejection!
    {
        let _ = c.exec_simple("SET TIME ZONE 'UTC';");
        let _ = c.exec_simple("DROP TABLE IF EXISTS diff_ts;");
        let _ = c.exec_simple(
            "CREATE TABLE diff_ts (id INT PRIMARY KEY, ts TIMESTAMP, tstz TIMESTAMPTZ);",
        );
        let mut tr = Vec::new();
        // JDBC-style text parameters (OID 0 unspecified, exact +00 / +03:00 / -05:00 suffixes)
        c.send_parse(
            "ts_ins",
            "INSERT INTO diff_ts (id, ts, tstz) VALUES ($1, $2, $3)",
            &[],
        )?;
        c.send_bind(
            "",
            "ts_ins",
            &[0, 0, 0],
            &[
                Some(b"1"),
                Some(b"2026-06-15 12:34:56+00"),
                Some(b"2026-06-15 12:34:56+00"),
            ],
            &[],
        )?;
        c.send_execute("", 0)?;
        c.send_bind(
            "",
            "ts_ins",
            &[0, 0, 0],
            &[
                Some(b"2"),
                Some(b"2026-06-15 12:34:56+03:00"),
                Some(b"2026-06-15 12:34:56+03:00"),
            ],
            &[],
        )?;
        c.send_execute("", 0)?;
        c.send_bind(
            "",
            "ts_ins",
            &[0, 0, 0],
            &[
                Some(b"3"),
                Some(b"2026-06-15 12:34:56-05:00"),
                Some(b"2026-06-15 12:34:56-05:00"),
            ],
            &[],
        )?;
        c.send_execute("", 0)?;
        c.send_sync()?;
        c.flush()?;
        tr.extend(c.drain_until_ready(false)?);
        let _ = c.exec_simple("DEALLOCATE ts_ins;");

        // Verify OIDs (1114 vs 1184) and exact values including seconds `56`!
        c.send_parse("ts_sel", "SELECT id, ts, tstz FROM diff_ts ORDER BY id", &[])?;
        c.send_describe(b'S', "ts_sel")?;
        c.send_bind("", "ts_sel", &[], &[], &[])?;
        c.send_execute("", 0)?;
        c.send_sync()?;
        c.flush()?;
        tr.extend(c.drain_until_ready(true)?);
        let _ = c.exec_simple("DEALLOCATE ts_sel;");

        // Verify invalid timestamps are rejected (22008 / 22007) and never silently become 0!
        tr.extend(c.exec_simple("SELECT CAST('2026-02-30 12:34:56' AS TIMESTAMP);")?);
        tr.extend(c.exec_simple("SELECT CAST('2026-06-15 12:34:xx' AS TIMESTAMP);")?);
        let _ = c.exec_simple("DROP TABLE IF EXISTS diff_ts;");
        out.push(("13_timestamp_and_timestamptz_parity".into(), tr));
    }

    let _ = c.exec_simple("DROP TABLE IF EXISTS diff_probe;");
    c.terminate();
    Ok(out)
}

#[test]
fn pg_differential_protocol_regression() {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("dt_pgdiff_{}_{}", std::process::id(), ts));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("diff.dtdb");

    let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
    let mut cfg = PgServerConfig::default();
    cfg.port = 0;
    let srv = PgWireServer::bind(db.clone(), cfg).unwrap();
    let mut handle = srv.spawn_background().unwrap();
    let addr = handle.local_addr();

    let dt_traces = run_differential_suite(addr, "postgres", None, "dovetail")
        .expect("DovetailDB wire trace suite failed");

    // 1. Always verify strict PostgreSQL 18 protocol invariants (offline regression gate)
    let exp_p45 = vec![
        "E(42P01)", "Z(I)",
        "T", "D(0)", "C(SELECT 1)", "Z(I)",
        "T", "D(1)", "C(SELECT 1)", "Z(I)",
    ];
    for (name, tr) in &dt_traces {
        let flat: Vec<&str> = tr.iter().map(|s| s.as_str()).collect();
        if name.contains("_p45_") {
            assert_eq!(flat, exp_p45, "failed {}", name);
        } else if name.contains("_txn_abort_") {
            let joined = tr.join(",");
            assert!(
                joined.contains("C(BEGIN),Z(T),C(INSERT 0 1),Z(T),E(42P01),Z(E),E(25P02),Z(E),C(ROLLBACK),Z(I),T,D(0),C(SELECT 1),Z(I)"),
                "failed {}: {}",
                name,
                joined
            );
        } else if name == "08_dup_stmt_42P05" {
            assert_eq!(flat, vec!["1", "E(42P05)", "Z(I)"], "failed {}", name);
        } else if name == "09_bind_wrong_count_08P01" {
            assert_eq!(flat, vec!["1", "E(08P01)", "Z(I)"], "failed {}", name);
        } else if name == "10_exec_pk_dup_23505" {
            assert_eq!(
                flat,
                vec!["1", "2", "E(23505)", "Z(I)", "T", "D(777)", "C(SELECT 1)", "Z(I)"],
                "failed {}",
                name
            );
        } else if name == "11_portal_cleanup_34000" {
            assert_eq!(
                flat,
                vec!["1", "2", "D(1)", "s", "3", "E(34000)", "Z(I)"],
                "failed {}",
                name
            );
        } else if name == "12_metadata_oids_and_binary_int4_int8" {
            assert_eq!(
                flat,
                vec![
                    "1",
                    "t()",
                    "T(cnt:20:0)",
                    "Z(I)",
                    "1",
                    "t(23)",
                    "T(id:23:0,big_v:20:0)",
                    "2",
                    "D(0x00000002,0x0000000000000014)",
                    "C(SELECT 1)",
                    "Z(I)",
                ],
                "failed {}",
                name
            );
        } else if name == "13_timestamp_and_timestamptz_parity" {
            assert_eq!(
                flat,
                vec![
                    "1",
                    "2",
                    "C(INSERT 0 1)",
                    "2",
                    "C(INSERT 0 1)",
                    "2",
                    "C(INSERT 0 1)",
                    "Z(I)",
                    "1",
                    "t()",
                    "T(id:23:0,ts:1114:0,tstz:1184:0)",
                    "2",
                    "D(0x31,0x323032362d30362d31352031323a33343a3536,0x323032362d30362d31352031323a33343a35362b3030)",
                    "D(0x32,0x323032362d30362d31352031323a33343a3536,0x323032362d30362d31352030393a33343a35362b3030)",
                    "D(0x33,0x323032362d30362d31352031323a33343a3536,0x323032362d30362d31352031373a33343a35362b3030)",
                    "C(SELECT 3)",
                    "Z(I)",
                    "E(22008)",
                    "Z(I)",
                    "E(22007)",
                    "Z(I)",
                ],
                "failed {}",
                name
            );
        }
    }

    // 2. Also verify Npgsql 9.0 startup pg_type + pg_proc + pg_range correlated CASE query!
    {
        let mut c = MiniPgClient::connect(addr, "postgres", None, "dovetail").unwrap();
        let npgsql_q = "SELECT ns.nspname, t.oid, t.typname, t.typtype, t.typnotnull, t.elemtypoid \
            FROM ( \
                SELECT typ.oid, typ.typnamespace, typ.typname, typ.typtype, typ.typrelid, typ.typnotnull, typ.relkind, \
                    elemtyp.oid AS elemtypoid, elemtyp.typname AS elemtypname, elemcls.relkind AS elemrelkind, \
                    CASE WHEN elemproc.proname='array_recv' THEN 'a' ELSE elemtyp.typtype END AS elemtyptype, typ.typcategory \
                FROM ( \
                    SELECT typ.oid, typnamespace, typname, typrelid, typnotnull, relkind, typelem AS elemoid, \
                        CASE WHEN proc.proname='array_recv' THEN 'a' ELSE typ.typtype END AS typtype, \
                        CASE \
                            WHEN proc.proname='array_recv' THEN typ.typelem \
                            WHEN typ.typtype='r' THEN rngsubtype \
                            WHEN typ.typtype='m' THEN (SELECT rngtypid FROM pg_range WHERE rngmultitypid = typ.oid) \
                            WHEN typ.typtype='d' THEN typ.typbasetype \
                        END AS elemtypoid, typ.typcategory \
                    FROM pg_type AS typ \
                    LEFT JOIN pg_class AS cls ON (cls.oid = typ.typrelid) \
                    LEFT JOIN pg_proc AS proc ON proc.oid = typ.typreceive \
                    LEFT JOIN pg_range ON (pg_range.rngtypid = typ.oid) \
                ) AS typ \
                LEFT JOIN pg_type AS elemtyp ON elemtyp.oid = elemtypoid \
                LEFT JOIN pg_class AS elemcls ON (elemcls.oid = elemtyp.typrelid) \
                LEFT JOIN pg_proc AS elemproc ON elemproc.oid = elemtyp.typreceive \
            ) AS t \
            JOIN pg_namespace AS ns ON (ns.oid = typnamespace) \
            WHERE typtype IN ('b', 'a')";
        let tr = c.exec_simple(npgsql_q).unwrap();
        assert!(
            !tr.iter().any(|m| m.starts_with("E(")),
            "Npgsql startup catalog query failed: {:?}",
            tr
        );
        assert!(
            tr.iter().any(|m| m.contains("_text") && m.contains(",a,")),
            "Npgsql catalog missing _text array classification: {:?}",
            tr
        );
        c.terminate();
    }

    // 3. If live PostgreSQL reference server is provided, assert 12/12 wire traces are IDENTICAL!
    if let Ok(pg_addr_str) = std::env::var("DOVETAIL_PG_REF_ADDR") {
        let pg_addr: SocketAddr = pg_addr_str.parse().expect("valid DOVETAIL_PG_REF_ADDR");
        let pg_user = std::env::var("DOVETAIL_PG_REF_USER").unwrap_or_else(|_| "postgres".into());
        let pg_pass = std::env::var("DOVETAIL_PG_REF_PASS").ok();
        let pg_db = std::env::var("DOVETAIL_PG_REF_DB").unwrap_or_else(|_| "dovetail".into());

        let pg_traces = run_differential_suite(pg_addr, &pg_user, pg_pass.as_deref(), &pg_db)
            .expect("Live PostgreSQL reference trace suite failed");

        assert_eq!(dt_traces.len(), pg_traces.len());
        for ((name, dt_t), (_, pg_t)) in dt_traces.iter().zip(pg_traces.iter()) {
            assert_eq!(
                dt_t, pg_t,
                "LIVE PG DIFFERENTIAL MISMATCH in {}:\n  DovetailDB: {:?}\n  PostgreSQL: {:?}",
                name, dt_t, pg_t
            );
        }
    }

    handle.stop();
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
