use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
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

/// #48 — Long-Running Soak Test (configurable duration, 32 conns, 70R/20W/10A + churn + reopen integrity)
pub fn run_48_soak(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_48_soak.dtdb");
    cleanup_db(&db_path);
    let n_rows = match cfg.profile {
        Profile::Quick => 50_000i64,
        Profile::Full | Profile::Soak => 200_000i64,
    };
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE soak_t (id BIGINT PRIMARY KEY, grp BIGINT, val BIGINT, txt TEXT);").unwrap();
        let batch = 5_000i64;
        let mut id = 1i64;
        while id <= n_rows {
            let end = (id + batch - 1).min(n_rows);
            let mut sql = String::with_capacity(200_000);
            sql.push_str("INSERT INTO soak_t VALUES ");
            for k in id..=end {
                if k > id {
                    sql.push(',');
                }
                sql.push_str(&format!("({},{},{},'s_{}')", k, k % 100, k, k));
            }
            sql.push(';');
            conn.execute_sql(&sql).unwrap();
            id = end + 1;
        }
        db.checkpoint().unwrap();
    }

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #48");
    let dur = Duration::from_secs(cfg.soak_secs.max(5));
    let n_clients = if cfg.profile == Profile::Quick { 16usize } else { 32usize };
    let stop = Arc::new(AtomicBool::new(false));
    let addr = srv.addr;
    let t_start = Instant::now();
    let m0 = srv.metrics();

    let mut joins = Vec::with_capacity(n_clients);
    for cid in 0..n_clients {
        let st = stop.clone();
        joins.push(thread::spawn(move || {
            let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
            let mut rng = Rng64::new(0x4800 + cid as u64);
            let mut ops = 0u64;
            let mut errs = 0u64;
            let mut lats = Vec::with_capacity(4096);
            while !st.load(Ordering::Relaxed) {
                let roll = rng.range_u64(100);
                let t0 = Instant::now();
                let ok = if roll < 70 {
                    let k = rng.skewed_id(n_rows);
                    c.simple_query(&format!("SELECT id, val FROM soak_t WHERE id = {};", k))
                        .map(|r| r.errors.is_empty())
                        .unwrap_or(false)
                } else if roll < 90 {
                    let k = rng.skewed_id(n_rows);
                    match c.simple_query(&format!("UPDATE soak_t SET val = val + 1 WHERE id = {};", k)) {
                        Ok(r) if r.errors.is_empty() => true,
                        Ok(r) if r.first_error().map(|e| e.sqlstate.as_str()) == Some("40001") => true,
                        _ => false,
                    }
                } else {
                    let g = rng.range_u64(100);
                    c.simple_query(&format!("SELECT COUNT(*), SUM(val) FROM soak_t WHERE grp = {};", g))
                        .map(|r| r.errors.is_empty())
                        .unwrap_or(false)
                };
                if ok {
                    ops += 1;
                    if lats.len() < 4096 {
                        lats.push(t0.elapsed().as_secs_f64() * 1e6);
                    }
                } else {
                    errs += 1;
                }
                // Periodic connection renewal
                if ops % 250 == 0 && ops > 0 {
                    c.terminate();
                    c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
                }
            }
            c.terminate();
            (ops, errs, lats)
        }));
    }

    // Sample periodic time-series telemetry every 5s (or 10s for longer runs)
    let sample_step = if dur.as_secs() >= 30 {
        Duration::from_secs(10)
    } else {
        Duration::from_secs(5)
    };
    let mut series = Vec::new();
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        let sleep_for = sample_step.min(deadline.saturating_duration_since(Instant::now()));
        thread::sleep(sleep_for);
        let ms = srv.metrics();
        series.push(format!(
            "t={}s:{:.1}M/p{:.1}M/t{}/h{}",
            t_start.elapsed().as_secs(),
            mib(ms.rss_bytes),
            mib(ms.private_bytes),
            ms.threads,
            ms.handles_or_fds
        ));
    }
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
    let m1 = srv.metrics();
    srv.stop();

    // Reopen + integrity check
    let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).expect("reopen #48"));
    let mut vc = Connection::new(db.clone());
    let ic = vc.execute_sql("PRAGMA integrity_check;").unwrap();
    let ic_ok = matches!(ic.rows.first().and_then(|r| r.first()), Some(dovetail_common::Value::Text(s)) if s == "ok");
    drop(vc);
    drop(db);
    cleanup_db(&db_path);

    let s = summarize_us(&mut all_lats);
    let tps = ops_sum as f64 / (elapsed_ms / 1000.0).max(1e-6);

    let label = if dur.as_secs() < 60 {
        "Soak Smoke (<60s)"
    } else {
        "Long-Running Soak"
    };

    ScenarioReport {
        id: 48,
        name: label.into(),
        category: "reliability".into(),
        status: if err_sum == 0 && ic_ok { Status::Pass } else { Status::Fail },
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
            "ops={} err={} integrity={} | rss {:.1}->{:.1}M thr {}->{} hnd {}->{} | series=[{}]",
            ops_sum,
            err_sum,
            if ic_ok { "OK" } else { "FAIL" },
            mib(m0.rss_bytes),
            mib(m1.rss_bytes),
            m0.threads,
            m1.threads,
            m0.handles_or_fds,
            m1.handles_or_fds,
            series.join(" ")
        ),
    }
}
