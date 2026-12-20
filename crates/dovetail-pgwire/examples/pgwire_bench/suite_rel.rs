use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_pgwire::wire::OID_INT8;

use crate::client::PgClient;
use crate::proc_metrics::{cleanup_db, mib, summarize_us, Rng64};
use crate::server_proc::ServerProcess;
use crate::types::{BenchConfig, Profile, ScenarioReport, Status};

/// #44 — Transaction Disconnect (abrupt drop mid-txn before COMMIT + drop after COMMIT sent)
pub fn run_44_transaction_disconnect(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_44_txn_disc.dtdb");
    cleanup_db(&db_path);
    let (n_aborts, n_post_commit) = match cfg.profile {
        Profile::Quick => (200usize, 50usize),
        Profile::Full | Profile::Soak => (1_000usize, 200usize),
    };

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #44");
    {
        let mut s = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
        s.simple_query("CREATE TABLE accounts (id BIGINT PRIMARY KEY, balance BIGINT);").unwrap();
        s.simple_query("INSERT INTO accounts VALUES (1, 10000), (2, 10000);").unwrap();
        s.terminate();
    }

    let t_start = Instant::now();
    let m0 = srv.metrics();
    let mut failures = Vec::new();

    // Part A: BEGIN -> UPDATE balance = balance - 100 -> DROP socket WITHOUT Terminate or COMMIT!
    for i in 0..n_aborts {
        let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("connect #44A");
        let r1 = c.simple_query("BEGIN;").unwrap();
        let r2 = c.simple_query("UPDATE accounts SET balance = balance - 100 WHERE id = 1;").unwrap();
        if r1.ready_state != b'T' || !r2.errors.is_empty() {
            failures.push(format!("iter {} begin/upd failed", i));
            break;
        }
        // Abrupt TCP drop (no 'X' Terminate, no COMMIT/ROLLBACK)
        drop(c);
    }

    // Brief pause for server threads to observe EOF and drop Connections
    thread::sleep(Duration::from_millis(150));

    // Verify account 1 is untouched AND can be updated immediately by a new client!
    {
        let mut v = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
        let bal = v
            .simple_query("SELECT balance FROM accounts WHERE id = 1;")
            .unwrap()
            .text_cell(0, 0)
            .unwrap_or_default();
        if bal != "10000" {
            failures.push(format!("uncommitted leaked! balance={}", bal));
        }
        let upd = v.simple_query("UPDATE accounts SET balance = balance + 1 WHERE id = 1;").unwrap();
        if !upd.errors.is_empty() {
            failures.push(format!("lock stuck after disconnect: {:?}", upd.errors));
        }
        let bal2 = v
            .simple_query("SELECT balance FROM accounts WHERE id = 1;")
            .unwrap()
            .text_cell(0, 0)
            .unwrap_or_default();
        if bal2 != "10001" {
            failures.push(format!("post-recovery update failed: {}", bal2));
        }
        v.terminate();
    }

    // Part B: Send COMMIT and drop socket immediately without reading reply -> must be atomic (all-or-nothing)
    for _ in 0..n_post_commit {
        let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
        let _ = c.simple_query("BEGIN;");
        let _ = c.simple_query("UPDATE accounts SET balance = balance - 10 WHERE id = 1;");
        let _ = c.simple_query("UPDATE accounts SET balance = balance + 10 WHERE id = 2;");
        let _ = c.send_simple_query_noflush("COMMIT;");
        let _ = c.flush();
        drop(c);
    }
    thread::sleep(Duration::from_millis(150));

    let (b1, b2) = {
        let mut v = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
        let s1: i64 = v
            .simple_query("SELECT balance FROM accounts WHERE id = 1;")
            .unwrap()
            .text_cell(0, 0)
            .unwrap_or_default()
            .parse()
            .unwrap_or(-1);
        let s2: i64 = v
            .simple_query("SELECT balance FROM accounts WHERE id = 2;")
            .unwrap()
            .text_cell(0, 0)
            .unwrap_or_default()
            .parse()
            .unwrap_or(-1);
        v.terminate();
        (s1, s2)
    };
    if b1 + b2 != 20_001 {
        failures.push(format!("atomicity broken! b1={} b2={} sum={}", b1, b2, b1 + b2));
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m1 = srv.metrics();
    srv.stop();
    cleanup_db(&db_path);

    let thr_delta = m1.threads as i64 - m0.threads as i64;
    let hnd_delta = m1.handles_or_fds as i64 - m0.handles_or_fds as i64;

    ScenarioReport {
        id: 44,
        name: "Transaction Disconnect".into(),
        category: "reliability".into(),
        status: if failures.is_empty() && thr_delta <= 2 {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms,
        primary_metric: format!(
            "{} aborts + {} postCmt | sum={}",
            n_aborts,
            n_post_commit,
            b1 + b2
        ),
        p50_us: 0.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: mib(m1.rss_bytes),
        server_peak_rss_mib: mib(m1.peak_rss_bytes),
        server_cpu_ms: (m1.cpu_ms - m0.cpu_ms).max(0.0),
        server_threads: m1.threads,
        server_handles: m1.handles_or_fds,
        details: if failures.is_empty() {
            format!(
                "rollback=OK atomic=OK(b1={},b2={}) | thr d={:+} hnd d={:+}",
                b1, b2, thr_delta, hnd_delta
            )
        } else {
            failures.join("; ")
        },
    }
}

/// #45 — Protocol Error Recovery (SQLSTATEs, ReadyForQuery I/T/E, Extended Sync skip, COMMIT in failed txn, Q after ext err)
pub fn run_45_protocol_error_recovery(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_45_err_rec.dtdb");
    cleanup_db(&db_path);
    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #45");
    let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("connect #45");
    let _ = c.set_read_timeout(Some(Duration::from_secs(3)));

    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;
    let mut passed = 0usize;
    let mut failed_checks: Vec<String> = Vec::new();

    let mut check = |name: &str, ok: bool, msg: String| {
        if ok {
            passed += 1;
        } else {
            failed_checks.push(format!("{}:{}", name, msg));
        }
    };

    c.simple_query("CREATE TABLE err_t (id BIGINT PRIMARY KEY, email TEXT UNIQUE);").unwrap();
    c.simple_query("INSERT INTO err_t VALUES (1, 'a@x.com');").unwrap();

    // 1. Syntax error -> 42601 + Ready 'I'
    let r = c.simple_query("SELEC BROKEN SYNTAX;").unwrap();
    let code = r.first_error().map(|e| e.sqlstate.as_str()).unwrap_or("");
    check("syntax", code == "42601" && r.ready_state == b'I', format!("code={} st={}", code, r.ready_state as char));

    // 2. Undefined table -> 42P01 + Ready 'I'
    let r = c.simple_query("SELECT * FROM no_such_tbl_45;").unwrap();
    let code = r.first_error().map(|e| e.sqlstate.as_str()).unwrap_or("");
    check("undef_tbl", code == "42P01" && r.ready_state == b'I', format!("code={} st={}", code, r.ready_state as char));

    // 3. UNIQUE violation -> 23505 + Ready 'I'
    let r = c.simple_query("INSERT INTO err_t VALUES (2, 'a@x.com');").unwrap();
    let code = r.first_error().map(|e| e.sqlstate.as_str()).unwrap_or("");
    check("unique", code == "23505" && r.ready_state == b'I', format!("code={} st={}", code, r.ready_state as char));

    // 4. Wrong Bind param type (invalid integer text for INT8) -> error + skip until Sync + Ready 'I'
    c.send_parse("p_int", "SELECT * FROM err_t WHERE id = $1", &[OID_INT8]).unwrap();
    c.send_bind("", "p_int", &[0], &[Some(b"not_an_int")], &[0]).unwrap();
    c.send_execute("", 0).unwrap(); // MUST be skipped because Bind failed!
    c.send_sync().unwrap();
    c.flush().unwrap();
    let r = c.read_until_ready(true).unwrap();
    check(
        "bad_bind_skip",
        r.errors.len() == 1 && r.rows.is_empty() && r.ready_state == b'I',
        format!("errs={} rows={} st={}", r.errors.len(), r.rows.len(), r.ready_state as char),
    );

    // 5. Failed transaction (PRIMARY KEY duplicate -> 23505!) -> 25P02 -> ROLLBACK -> original row preserved + SELECT 1 works
    let rb = c.simple_query("BEGIN;").unwrap();
    let re = c.simple_query("INSERT INTO err_t VALUES (1, 'dup@x.com');").unwrap();
    let re_code = re.first_error().map(|e| e.sqlstate.as_str()).unwrap_or("");
    let ri = c.simple_query("SELECT 1;").unwrap();
    let rr = c.simple_query("ROLLBACK;").unwrap();
    let rs = c.simple_query("SELECT email FROM err_t WHERE id = 1;").unwrap();
    check(
        "txn_rollback_rec",
        rb.ready_state == b'T'
            && re_code == "23505"
            && re.ready_state == b'E'
            && ri.ready_state == b'E'
            && ri.first_error().map(|e| e.sqlstate.as_str()) == Some("25P02")
            && rr.ready_state == b'I'
            && rs.text_cell(0, 0).as_deref() == Some("a@x.com"),
        format!(
            "code={} states={}/{}/{}/{} row={:?}",
            re_code,
            rb.ready_state as char,
            re.ready_state as char,
            ri.ready_state as char,
            rr.ready_state as char,
            rs.text_cell(0, 0)
        ),
    );

    // 6. PostgreSQL spec: `COMMIT;` inside an aborted ('E') transaction MUST end it with `ROLLBACK` and Ready 'I'!
    let _ = c.simple_query("BEGIN;").unwrap();
    let _ = c.simple_query("SELECT * FROM no_such_tbl_45;").unwrap();
    let r_cmt = c.simple_query("COMMIT;").unwrap();
    let cmt_ok = r_cmt.errors.is_empty()
        && r_cmt.ready_state == b'I'
        && r_cmt.command_tags.first().map(|s| s.as_str()) == Some("ROLLBACK");
    check(
        "commit_ends_aborted_txn",
        cmt_ok,
        format!("st={} tags={:?} errs={:?}", r_cmt.ready_state as char, r_cmt.command_tags, r_cmt.errors.first().map(|e| &e.sqlstate)),
    );
    if !cmt_ok {
        let _ = c.simple_query("ROLLBACK;");
    }

    // 7. PostgreSQL spec P0 #45: Parse(bad) + Bind + Exec + Flush(H) + Simple Query('Q' INSERT) + Sync('S')
    //    ALL messages before Sync (including 'Q' and 'H') MUST be discarded; probe table MUST stay empty!
    c.simple_query("CREATE TABLE probe45 (id INTEGER PRIMARY KEY);").unwrap();
    c.send_parse("bad_ext_p45", "SELECT * FROM no_such_tbl_45", &[]).unwrap();
    c.send_bind("", "bad_ext_p45", &[], &[], &[0]).unwrap();
    c.send_execute("", 0).unwrap();
    c.send_flush_msg().unwrap();
    c.send_simple_query_noflush("INSERT INTO probe45 VALUES (1);").unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let r_p45 = c.read_until_ready(true).unwrap();
    let r_cnt = c.simple_query("SELECT COUNT(*) FROM probe45;").unwrap();
    let r_one = c.simple_query("SELECT 1;").unwrap();
    check(
        "ignore_till_sync_drops_Q_and_H",
        r_p45.errors.len() == 1
            && r_p45.first_error().map(|e| e.sqlstate.as_str()) == Some("42P01")
            && r_p45.command_tags.is_empty()
            && r_p45.ready_state == b'I'
            && r_cnt.text_cell(0, 0).as_deref() == Some("0")
            && r_one.text_cell(0, 0).as_deref() == Some("1"),
        format!(
            "errs={} tags={:?} st={} probe_cnt={:?} sel1={:?}",
            r_p45.errors.len(),
            r_p45.command_tags,
            r_p45.ready_state as char,
            r_cnt.text_cell(0, 0),
            r_one.text_cell(0, 0)
        ),
    );

    // 8. Bind wrong parameter count -> 08P01 + skip until Sync + Ready 'I'
    c.send_bind("", "p_int", &[], &[], &[0]).unwrap(); // expects 1 param, got 0!
    c.send_execute("", 0).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let r_bc = c.read_until_ready(true).unwrap();
    check(
        "bind_wrong_param_count_08P01",
        r_bc.first_error().map(|e| e.sqlstate.as_str()) == Some("08P01") && r_bc.ready_state == b'I',
        format!("code={:?} st={}", r_bc.first_error().map(|e| &e.sqlstate), r_bc.ready_state as char),
    );

    // 9. Duplicate named prepared statement without Close must return 42P05
    let mut c2 = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
    c2.send_parse("dup_s", "SELECT 1", &[]).unwrap();
    c2.send_parse("dup_s", "SELECT 2", &[]).unwrap();
    c2.send_sync().unwrap();
    c2.flush().unwrap();
    let r_dup = c2.read_until_ready(true).unwrap();
    let dup_code = r_dup.first_error().map(|e| e.sqlstate.as_str()).unwrap_or("");
    check("dup_stmt_42P05", dup_code == "42P05", format!("code='{}' (overwrote silently)", dup_code));
    c2.terminate();

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    c.terminate();
    srv.stop();
    cleanup_db(&db_path);

    let total_checks = passed + failed_checks.len();
    ScenarioReport {
        id: 45,
        name: "Protocol Error Recovery".into(),
        category: "reliability".into(),
        status: if failed_checks.is_empty() {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms,
        primary_metric: format!("{}/{} checks passed", passed, total_checks),
        p50_us: 0.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: if failed_checks.is_empty() {
            "all SQLSTATEs, 25P02, COMMIT-on-abort, Sync skip, 42P05 verified".into()
        } else {
            format!("FAILS: {}", failed_checks.join(" | "))
        },
    }
}

/// #46 — Query Cancellation (`CancelRequest` on long query from separate TCP connection)
pub fn run_46_query_cancellation(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_46_cancel.dtdb");
    cleanup_db(&db_path);
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE big_c (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT);").unwrap();
        let mut sql = String::with_capacity(200_000);
        sql.push_str("INSERT INTO big_c VALUES ");
        for i in 1..=5_000 {
            if i > 1 {
                sql.push(',');
            }
            sql.push_str(&format!("({},{},{})", i, i % 50, i * 17));
        }
        sql.push(';');
        conn.execute_sql(&sql).unwrap();
        db.checkpoint().unwrap();
    }

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #46");
    let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("connect #46");
    let _ = c.set_read_timeout(Some(Duration::from_secs(4)));
    let pid = c.backend_pid;
    let secret = c.backend_secret;

    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;

    // Cross-join 5000 x 5000 = 25M rows aggregation -> takes seconds unless cancelled!
    c.send_simple_query_noflush(
        "SELECT a.grp, COUNT(*) FROM big_c a CROSS JOIN big_c b GROUP BY a.grp;",
    )
    .unwrap();
    c.flush().unwrap();

    // Wait 150ms for server to start heavy execution, then fire CancelRequest from a separate TCP conn
    thread::sleep(Duration::from_millis(150));
    let t_cancel = Instant::now();
    let _ = PgClient::send_cancel_request(srv.addr, pid, secret);

    let cancel_res = c.read_until_ready(true);
    let cancel_ms = t_cancel.elapsed().as_secs_f64() * 1000.0;

    let (cancelled_ok, detail) = match cancel_res {
        Ok(rep) => {
            let code = rep.first_error().map(|e| e.sqlstate.as_str()).unwrap_or("");
            if code == "57014" {
                // Verify same session still works after cancel!
                let after = c.simple_query("SELECT 1;").ok().and_then(|r| r.text_cell(0, 0));
                if after.as_deref() == Some("1") {
                    (true, format!("SQLSTATE 57014 in {:.1}ms, session reusable=OK", cancel_ms))
                } else {
                    (false, format!("cancelled (57014) but session broken: {:?}", after))
                }
            } else {
                (
                    false,
                    format!(
                        "NOT cancelled! got code='{}' rows={} in {:.0}ms (CancelRequest ignored)",
                        code,
                        rep.rows.len(),
                        cancel_ms
                    ),
                )
            }
        }
        Err(e) => (
            false,
            format!("timed out ({:.0}ms) — CancelRequest did NOT abort query ({})", cancel_ms, e),
        ),
    };

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    drop(c);
    srv.stop();
    cleanup_db(&db_path);

    ScenarioReport {
        id: 46,
        name: "Query Cancellation".into(),
        category: "reliability".into(),
        status: if cancelled_ok { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: if cancelled_ok {
            format!("cancel {:.1} ms (57014)", cancel_ms)
        } else {
            "UNSUPPORTED / TIMEOUT".into()
        },
        p50_us: cancel_ms * 1000.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: detail,
    }
}

fn query_soak_stats(cli: &mut PgClient, sql: &str) -> HashMap<String, i64> {
    let mut map = HashMap::new();
    if let Ok(rep) = cli.simple_query(sql) {
        for r in &rep.rows {
            if r.len() >= 2 {
                if let (Some(k), Some(v)) = (r[0].as_deref(), r[1].as_deref()) {
                    let ks = String::from_utf8_lossy(k).into_owned();
                    let vs = String::from_utf8_lossy(v).parse::<i64>().unwrap_or(0);
                    map.insert(ks, vs);
                }
            }
        }
    }
    map
}

/// #48 — Long-Running Soak Test
/// Profiles: smoke(15s), quick(5m), medium(30m), extended(2h), overnight(8h), endurance(24h)
/// Workloads:
///   - `fixed`:   100K rows, 70% SELECT / 30% UPDATE, zero net INSERT growth, 16 or 32 clients
///   - `growing`: 1M initial rows, 70% SELECT / 20% INSERT/UPDATE/DELETE / 10% analytical + ~10%/min churn, 32 clients
pub fn run_48_soak(cfg: &BenchConfig) -> ScenarioReport {
    let is_growing = cfg.soak_workload == "growing";
    let n_rows: i64 = if is_growing { 1_000_000 } else { 100_000 };
    let n_clients: usize = cfg
        .soak_clients
        .unwrap_or(if is_growing { 32 } else { 16 });
    let dur = Duration::from_secs(cfg.soak_secs.max(5));

    let db_path = cfg.work_dir.join(format!(
        "pgw_48_soak_{}_{}_{}c.dtdb",
        cfg.soak_workload, cfg.soak_profile, n_clients
    ));
    cleanup_db(&db_path);
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql(
            "CREATE TABLE soak_t (id BIGINT PRIMARY KEY, grp BIGINT, val BIGINT, txt TEXT);",
        )
        .unwrap();
        let batch = 10_000i64;
        let mut id = 1i64;
        while id <= n_rows {
            let end = (id + batch - 1).min(n_rows);
            let mut sql = String::with_capacity(420_000);
            sql.push_str("INSERT INTO soak_t VALUES ");
            for k in id..=end {
                if k > id {
                    sql.push(',');
                }
                sql.push_str(&format!("({},{},{},'s_{}')", k, k % 1000, k, k));
            }
            sql.push(';');
            conn.execute_sql(&sql).unwrap();
            id = end + 1;
        }
        db.checkpoint().unwrap();
    }

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #48");
    let stop = Arc::new(AtomicBool::new(false));
    let addr = srv.addr;
    let t_start = Instant::now();
    let m0 = srv.metrics();

    let total_ops = Arc::new(AtomicU64::new(0));
    let total_errs = Arc::new(AtomicU64::new(0));
    let net_row_delta = Arc::new(AtomicI64::new(0));
    let next_ins_id = Arc::new(AtomicI64::new(n_rows + 1));
    let interval_read_lats = Arc::new(Mutex::new(Vec::<f64>::with_capacity(4096)));
    let interval_write_lats = Arc::new(Mutex::new(Vec::<f64>::with_capacity(4096)));

    let mut joins = Vec::with_capacity(n_clients);
    for cid in 0..n_clients {
        let st = stop.clone();
        let tops = total_ops.clone();
        let terrs = total_errs.clone();
        let ndelta = net_row_delta.clone();
        let nid = next_ins_id.clone();
        let rlats = interval_read_lats.clone();
        let wlats = interval_write_lats.clone();
        joins.push(thread::spawn(move || {
            let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
            let mut rng = Rng64::new(0x4800_0000 + cid as u64);
            let mut local_ops = 0u64;
            let mut local_errs = 0u64;
            let mut all_lats = Vec::with_capacity(4096);
            let mut own_inserted: Vec<i64> = Vec::with_capacity(256);
            let mut last_churn = Instant::now();
            // ~10% per minute connection churn per worker -> reconnect every ~600s / (0.10*n) -> staggered ~60s on 10% of clients
            let churn_period = Duration::from_secs(60);

            while !st.load(Ordering::Relaxed) {
                let roll = rng.range_u64(100);
                let t0 = Instant::now();
                let is_write: bool;
                let ok = if !is_growing {
                    // Workload A: Fixed Dataset (70% SELECT, 30% UPDATE, zero net INSERT growth)
                    if roll < 70 {
                        is_write = false;
                        let k = rng.skewed_id(n_rows);
                        c.simple_query(&format!("SELECT id, val FROM soak_t WHERE id = {};", k))
                            .map(|r| r.errors.is_empty())
                            .unwrap_or(false)
                    } else {
                        is_write = true;
                        let k = rng.skewed_id(n_rows);
                        match c.simple_query(&format!(
                            "UPDATE soak_t SET val = val + 1 WHERE id = {};",
                            k
                        )) {
                            Ok(r) if r.errors.is_empty() => true,
                            Ok(r) if r.first_error().map(|e| e.sqlstate.as_str()) == Some("40001") => true,
                            _ => false,
                        }
                    }
                } else {
                    // Workload B: Growing Dataset (70% SELECT, 20% INSERT/UPDATE/DELETE, 10% analytical)
                    if roll < 70 {
                        is_write = false;
                        let k = rng.skewed_id(n_rows);
                        c.simple_query(&format!("SELECT id, val FROM soak_t WHERE id = {};", k))
                            .map(|r| r.errors.is_empty())
                            .unwrap_or(false)
                    } else if roll < 90 {
                        is_write = true;
                        let sub = roll - 70;
                        if sub < 8 {
                            // INSERT new row
                            let new_id = nid.fetch_add(1, Ordering::AcqRel);
                            match c.simple_query(&format!(
                                "INSERT INTO soak_t VALUES ({},{},{},'g_{}');",
                                new_id,
                                new_id % 1000,
                                new_id,
                                new_id
                            )) {
                                Ok(r) if r.errors.is_empty() => {
                                    ndelta.fetch_add(1, Ordering::AcqRel);
                                    if own_inserted.len() < 1024 {
                                        own_inserted.push(new_id);
                                    }
                                    true
                                }
                                _ => false,
                            }
                        } else if sub < 17 {
                            // UPDATE existing row
                            let k = rng.skewed_id(n_rows);
                            match c.simple_query(&format!(
                                "UPDATE soak_t SET val = val + 1 WHERE id = {};",
                                k
                            )) {
                                Ok(r) if r.errors.is_empty() => true,
                                Ok(r) if r.first_error().map(|e| e.sqlstate.as_str()) == Some("40001") => true,
                                _ => false,
                            }
                        } else {
                            // DELETE previously inserted row (keeps net growth controlled & verifiable!)
                            if let Some(del_id) = own_inserted.pop() {
                                match c.simple_query(&format!(
                                    "DELETE FROM soak_t WHERE id = {};",
                                    del_id
                                )) {
                                    Ok(r) if r.errors.is_empty() => {
                                        ndelta.fetch_sub(1, Ordering::AcqRel);
                                        true
                                    }
                                    _ => false,
                                }
                            } else {
                                let k = rng.skewed_id(n_rows);
                                match c.simple_query(&format!(
                                    "UPDATE soak_t SET val = val + 1 WHERE id = {};",
                                    k
                                )) {
                                    Ok(r) if r.errors.is_empty() => true,
                                    Ok(r) if r.first_error().map(|e| e.sqlstate.as_str()) == Some("40001") => true,
                                    _ => false,
                                }
                            }
                        }
                    } else {
                        // 10% analytical query (bounded range so 1M dataset stays responsive)
                        is_write = false;
                        let lo = (rng.range_u64(990) as i64) * 1000 + 1;
                        let hi = lo + 500;
                        c.simple_query(&format!(
                            "SELECT COUNT(*), SUM(val) FROM soak_t WHERE id >= {} AND id <= {};",
                            lo, hi
                        ))
                        .map(|r| r.errors.is_empty())
                        .unwrap_or(false)
                    }
                };
                let lat_us = t0.elapsed().as_secs_f64() * 1e6;
                if ok {
                    local_ops += 1;
                    tops.fetch_add(1, Ordering::Relaxed);
                    if all_lats.len() < 4096 {
                        all_lats.push(lat_us);
                    }
                    if is_write {
                        if let Ok(mut v) = wlats.try_lock() {
                            if v.len() < 4096 {
                                v.push(lat_us);
                            }
                        }
                    } else if let Ok(mut v) = rlats.try_lock() {
                        if v.len() < 4096 {
                            v.push(lat_us);
                        }
                    }
                } else {
                    local_errs += 1;
                    terrs.fetch_add(1, Ordering::Relaxed);
                }
                // Connection churn: ~10% of clients per minute on growing workload
                if is_growing && last_churn.elapsed() >= churn_period {
                    last_churn = Instant::now();
                    if (rng.range_u64(10)) == 0 {
                        c.terminate();
                        c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
                    }
                }
            }
            c.terminate();
            (local_ops, local_errs, all_lats)
        }));
    }

    // Telemetry probe connection sampling every 10s (or 5s for 15s smoke)
    let mut probe = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
    let sample_step = if dur.as_secs() >= 30 {
        Duration::from_secs(10)
    } else {
        Duration::from_secs(5)
    };
    let mut csv = String::from("elapsed_s,live_rss_mib,peak_rss_mib,private_mib,bp_used_pages,bp_cap_pages,wal_bytes,wal_delta_bytes,vs_bytes,vs_entries,active_snapshots,txn_statuses_len,last_ckpt_us,threads,handles_or_fds,active_conns,interval_tps,read_p99_us,write_p99_us,cpu_ms,errors\n");
    let mut series = Vec::new();
    let mut prev_ops = 0u64;
    let mut prev_wal = 0i64;
    let mut prev_sample_t = Instant::now();
    let deadline = Instant::now() + dur;

    while Instant::now() < deadline {
        let sleep_for = sample_step.min(deadline.saturating_duration_since(Instant::now()));
        thread::sleep(sleep_for);
        let dt_s = prev_sample_t.elapsed().as_secs_f64().max(0.001);
        prev_sample_t = Instant::now();
        let cur_ops = total_ops.load(Ordering::Relaxed);
        let itps = (cur_ops.saturating_sub(prev_ops)) as f64 / dt_s;
        prev_ops = cur_ops;
        let cur_errs = total_errs.load(Ordering::Relaxed);

        let mut rv = interval_read_lats.lock().unwrap();
        let rp99 = summarize_us(&mut rv).p99_us;
        rv.clear();
        drop(rv);
        let mut wv = interval_write_lats.lock().unwrap();
        let wp99 = summarize_us(&mut wv).p99_us;
        wv.clear();
        drop(wv);

        let ms = srv.metrics();
        let ds = query_soak_stats(&mut probe, "PRAGMA dovetail_stats;");
        let ps = query_soak_stats(&mut probe, "SHOW dovetail_pgwire_stats;");
        let wal_b = *ds.get("wal_bytes").unwrap_or(&0);
        let wal_d = wal_b - prev_wal;
        prev_wal = wal_b;

        let el_s = t_start.elapsed().as_secs();
        csv.push_str(&format!(
            "{},{:.2},{:.2},{:.2},{},{},{},{},{},{},{},{},{},{},{},{},{:.1},{:.1},{:.1},{:.1},{}\n",
            el_s,
            mib(ms.rss_bytes),
            mib(ms.peak_rss_bytes),
            mib(ms.private_bytes),
            *ds.get("buffer_pool_used_pages").unwrap_or(&0),
            *ds.get("buffer_pool_capacity_pages").unwrap_or(&0),
            wal_b,
            wal_d,
            *ds.get("version_store_bytes").unwrap_or(&0),
            *ds.get("version_store_entries").unwrap_or(&0),
            *ds.get("active_snapshots").unwrap_or(&0),
            *ds.get("txn_statuses_len").unwrap_or(&0),
            *ds.get("last_checkpoint_us").unwrap_or(&0),
            ms.threads,
            ms.handles_or_fds,
            *ps.get("active_sessions").unwrap_or(&0),
            itps,
            rp99,
            wp99,
            (ms.cpu_ms - m0.cpu_ms).max(0.0),
            cur_errs
        ));
        series.push(format!(
            "t={}s:{:.1}M/p{:.1}M/tps{:.0}/t{}/h{}",
            el_s,
            mib(ms.rss_bytes),
            mib(ms.private_bytes),
            itps,
            ms.threads,
            ms.handles_or_fds
        ));
    }

    // End-of-test mandatory 8-step drain, checkpoint, reclamation, reopen & integrity sequence:
    // 1. Stop load & join all worker threads
    stop.store(true, Ordering::Relaxed);
    let mut ops_sum = 0u64;
    let mut err_sum = 0u64;
    let mut all_lats = Vec::new();
    for j in joins {
        let (o, e, mut l) = j.join().unwrap();
        ops_sum += o;
        err_sum += e;
        all_lats.append(&mut l);
    }
    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    thread::sleep(Duration::from_millis(150));

    // 2. Check open transactions & active connections (only `probe` should remain)
    let post_load_ds = query_soak_stats(&mut probe, "PRAGMA dovetail_stats;");
    let post_load_ps = query_soak_stats(&mut probe, "SHOW dovetail_pgwire_stats;");
    let open_snaps_after_drain = *post_load_ds.get("active_snapshots").unwrap_or(&-1);
    let active_conns_after_drain = *post_load_ps.get("active_sessions").unwrap_or(&-1);
    let m_pre_ckpt = srv.metrics();

    // 3-4. Checkpoint & observe resource reclamation
    let t_ck = Instant::now();
    let _ = probe.simple_query("CHECKPOINT;");
    let ckpt_ms = t_ck.elapsed().as_secs_f64() * 1000.0;
    let post_ckpt_ds = query_soak_stats(&mut probe, "PRAGMA dovetail_stats;");
    let m_post_ckpt = srv.metrics();
    probe.terminate();
    thread::sleep(Duration::from_millis(100));
    let m1 = srv.metrics();
    srv.stop();

    // 6-8. Reopen + deep integrity_check + exact logical row count verification
    let t_reopen = Instant::now();
    let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).expect("reopen #48"));
    let reopen_ms = t_reopen.elapsed().as_secs_f64() * 1000.0;
    let mut vc = Connection::new(db.clone());
    let ic = vc.execute_sql("PRAGMA integrity_check;").unwrap();
    let ic_ok = matches!(
        ic.rows.first().and_then(|r| r.first()),
        Some(dovetail_common::Value::Text(s)) if s == "ok"
    );
    let actual_rows = match vc.execute_sql("SELECT COUNT(*) FROM soak_t;").unwrap().rows[0][0] {
        dovetail_common::Value::Int64(n) => n,
        _ => -1,
    };
    let expected_rows = n_rows + net_row_delta.load(Ordering::Acquire);
    let logical_ok = actual_rows == expected_rows;
    drop(vc);
    drop(db);
    cleanup_db(&db_path);

    let csv_path = cfg.telemetry_dir.join(format!(
        "soak_48_{}_{}_{}c.csv",
        cfg.soak_workload, cfg.soak_profile, n_clients
    ));
    let _ = fs::write(&csv_path, &csv);

    let s = summarize_us(&mut all_lats);
    let tps = ops_sum as f64 / (elapsed_ms / 1000.0).max(1e-6);

    let label = format!("Soak {} ({})", cfg.soak_profile, cfg.soak_workload);
    let pass = err_sum == 0 && ic_ok && logical_ok && open_snaps_after_drain == 0;

    ScenarioReport {
        id: 48,
        name: label,
        category: "reliability".into(),
        status: if pass { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!("{:.0} ops/s ({}s, {}c)", tps, dur.as_secs(), n_clients),
        p50_us: s.p50_us,
        p95_us: s.p95_us,
        p99_us: s.p99_us,
        server_rss_mib: mib(m1.rss_bytes),
        server_peak_rss_mib: mib(m1.peak_rss_bytes),
        server_cpu_ms: (m1.cpu_ms - m0.cpu_ms).max(0.0),
        server_threads: m1.threads,
        server_handles: m1.handles_or_fds,
        details: format!(
            "wk={} rows={}/{} ops={} err={} drainSnaps={} drainConns={} ckpt={:.1}ms walAfterCkpt={}B vsAfterCkpt={}B reopen={:.1}ms ic={} | rss {:.1}->{:.1}->postCkpt {:.1}M thr {}->{} hnd {}->{} | csv={}",
            cfg.soak_workload,
            actual_rows,
            expected_rows,
            ops_sum,
            err_sum,
            open_snaps_after_drain,
            active_conns_after_drain,
            ckpt_ms,
            *post_ckpt_ds.get("wal_bytes").unwrap_or(&0),
            *post_ckpt_ds.get("version_store_bytes").unwrap_or(&0),
            reopen_ms,
            if ic_ok { "OK" } else { "FAIL" },
            mib(m0.rss_bytes),
            mib(m_pre_ckpt.rss_bytes),
            mib(m_post_ckpt.rss_bytes),
            m0.threads,
            m1.threads,
            m0.handles_or_fds,
            m1.handles_or_fds,
            csv_path.display()
        ),
    }
}
