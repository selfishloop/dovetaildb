use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_pgwire::wire::OID_INT8;

use crate::client::PgClient;
use crate::proc_metrics::{cleanup_db, mib, summarize_us};
use crate::server_proc::ServerProcess;
use crate::types::{BenchConfig, Profile, ScenarioReport, Status};

/// #49 — Streaming vs Materialized Aggregation (A/B without cancel + C/D with cancel + CancelGuard overhead)
pub fn run_49_streaming_vs_materialized(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_49_stream_mat.dtdb");
    cleanup_db(&db_path);
    let side = match cfg.profile {
        Profile::Quick => 1_000i64, // 1,000 x 1,000 = 1.0M pairs (fits cleanly in RAM for Materialized!)
        Profile::Full | Profile::Soak => 1_500i64, // 2.25M pairs
    };
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE cj (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT);").unwrap();
        let mut sql = String::with_capacity(64 * 1024);
        sql.push_str("INSERT INTO cj VALUES ");
        for i in 1..=side {
            if i > 1 {
                sql.push(',');
            }
            sql.push_str(&format!("({},{},{})", i, i % 25, i % 100));
        }
        sql.push(';');
        conn.execute_sql(&sql).unwrap();
        db.checkpoint().unwrap();
    }

    let query = "SELECT a.grp, COUNT(*), SUM(b.v) FROM cj a CROSS JOIN cj b GROUP BY a.grp ORDER BY a.grp;";
    let t_total = Instant::now();

    // Run A: Materialized, NO cancel (isolated server process with env toggle)
    let (a_ms, a_base_rss, a_peak_rss, a_rows) = {
        let mut srv = ServerProcess::spawn_with_env(
            &cfg.server_bin,
            &db_path,
            &[],
            &[("DOVETAIL_DISABLE_STREAMING_CROSS_JOIN", "1")],
        )
        .expect("spawn #49A");
        let base_rss = srv.baseline_metrics.rss_bytes;
        let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
        let t0 = Instant::now();
        let rep = c.simple_query(query).unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let m = srv.metrics();
        c.terminate();
        srv.stop();
        assert!(rep.errors.is_empty(), "Run A error: {:?}", rep.errors);
        (ms, base_rss, m.peak_rss_bytes, rep.rows)
    };

    // Run B: Streaming, NO cancel (isolated server process, exact same binary & data!)
    let (b_ms, b_base_rss, b_peak_rss, b_rows, b_cpu, b_thr, b_hnd) = {
        let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn #49B");
        let base_rss = srv.baseline_metrics.rss_bytes;
        let cpu0 = srv.metrics().cpu_ms;
        let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
        let t0 = Instant::now();
        let rep = c.simple_query(query).unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let m = srv.metrics();
        c.terminate();
        srv.stop();
        assert!(rep.errors.is_empty(), "Run B error: {:?}", rep.errors);
        (
            ms,
            base_rss,
            m.peak_rss_bytes,
            rep.rows,
            (m.cpu_ms - cpu0).max(0.0),
            m.threads,
            m.handles_or_fds,
        )
    };

    // Run C & D: Both Materialized & Streaming canceled at 60ms on 4000x4000 (isolated processes)
    let big_path = cfg.work_dir.join("pgw_49_big.dtdb");
    cleanup_db(&big_path);
    {
        let db = Arc::new(Database::open(&big_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE cj (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT);").unwrap();
        let mut sql = String::with_capacity(200_000);
        sql.push_str("INSERT INTO cj VALUES ");
        for i in 1..=4_000 {
            if i > 1 {
                sql.push(',');
            }
            sql.push_str(&format!("({},{},{})", i, i % 25, i % 100));
        }
        sql.push(';');
        conn.execute_sql(&sql).unwrap();
        db.checkpoint().unwrap();
    }

    let run_cancel = |envs: &[(&str, &str)]| -> (bool, f64, f64) {
        let mut srv = ServerProcess::spawn_with_env(&cfg.server_bin, &big_path, &[], envs).unwrap();
        let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
        let _ = c.set_read_timeout(Some(Duration::from_secs(4)));
        let (pid, sec) = (c.backend_pid, c.backend_secret);
        c.send_simple_query_noflush(query).unwrap();
        c.flush().unwrap();
        thread::sleep(Duration::from_millis(60));
        let tc = Instant::now();
        let _ = PgClient::send_cancel_request(srv.addr, pid, sec);
        let rep = c.read_until_ready(true);
        let cms = tc.elapsed().as_secs_f64() * 1000.0;
        let peak = mib(srv.metrics().peak_rss_bytes);
        drop(c);
        srv.stop();
        let ok = rep
            .ok()
            .and_then(|r| r.first_error().map(|e| e.sqlstate == "57014"))
            .unwrap_or(false);
        (ok, cms, peak)
    };
    let (c_ok, c_ms, c_peak) = run_cancel(&[("DOVETAIL_DISABLE_STREAMING_CROSS_JOIN", "1")]);
    let (d_ok, d_ms, d_peak) = run_cancel(&[]);

    // QueryCancelGuard overhead check (uncancelled native execution with vs without guard)
    let (guard_off_ms, guard_on_ms) = {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        let t0 = Instant::now();
        let r0 = conn.execute_sql(query).unwrap();
        let off = t0.elapsed().as_secs_f64() * 1000.0;

        let flag = Arc::new(AtomicBool::new(false));
        let t1 = Instant::now();
        let _g = dovetail_common::QueryCancelGuard::enter(flag);
        let r1 = conn.execute_sql(query).unwrap();
        let on = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(r0.rows, r1.rows);
        (off, on)
    };

    cleanup_db(&db_path);
    cleanup_db(&big_path);

    let results_match = a_rows == b_rows && a_rows.len() == 25;
    let a_delta_mib = mib(a_peak_rss.saturating_sub(a_base_rss));
    let b_delta_mib = mib(b_peak_rss.saturating_sub(b_base_rss));
    let mem_ratio = if b_delta_mib > 0.05 {
        a_delta_mib / b_delta_mib
    } else {
        a_delta_mib / 0.05
    };

    ScenarioReport {
        id: 49,
        name: "Stream vs Mat Aggregate".into(),
        category: "reliability".into(),
        status: if results_match && c_ok && d_ok && b_peak_rss < a_peak_rss {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        primary_metric: format!(
            "A:{:.1}M({:.0}ms) vs B:{:.1}M({:.0}ms)",
            mib(a_peak_rss),
            a_ms,
            mib(b_peak_rss),
            b_ms
        ),
        p50_us: d_ms * 1000.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: mib(b_peak_rss),
        server_peak_rss_mib: mib(a_peak_rss),
        server_cpu_ms: b_cpu,
        server_threads: b_thr,
        server_handles: b_hnd,
        details: format!(
            "pairs={}M eq={} | noCancel deltaRSS Mat=+{:.1}M Strm=+{:.1}M ({:.1}x) | cancel@60ms Mat={}/{:.1}ms({:.1}M) Strm={}/{:.1}ms({:.1}M) | guardCost={:.1}->{:.1}ms",
            (side * side) as f64 / 1e6,
            results_match,
            a_delta_mib,
            b_delta_mib,
            mem_ratio,
            c_ok,
            c_ms,
            c_peak,
            d_ok,
            d_ms,
            d_peak,
            guard_off_ms,
            guard_on_ms
        ),
    }
}

/// #50 — High-Cardinality GROUP BY (10 / 1K / 100K / 500K groups, balanced + skewed)
pub fn run_50_high_cardinality_group_by(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_50_high_card.dtdb");
    cleanup_db(&db_path);
    let n_rows = match cfg.profile {
        Profile::Quick => 200_000i64,
        Profile::Full | Profile::Soak => 500_000i64,
    };
    let cards: &[i64] = match cfg.profile {
        Profile::Quick => &[10, 1_000, 100_000, 200_000],
        Profile::Full | Profile::Soak => &[10, 1_000, 100_000, 500_000],
    };

    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql(
            "CREATE TABLE hc (id BIGINT PRIMARY KEY, g10 BIGINT, g1k BIGINT, g100k BIGINT, gmax BIGINT, gskew BIGINT, v BIGINT);",
        )
        .unwrap();
        let batch = 5_000i64;
        let mut id = 1i64;
        while id <= n_rows {
            let end = (id + batch - 1).min(n_rows);
            let mut sql = String::with_capacity(300_000);
            sql.push_str("INSERT INTO hc VALUES ");
            for k in id..=end {
                if k > id {
                    sql.push(',');
                }
                let skew = if k % 10 < 8 { 1 } else { k % 10_000 };
                sql.push_str(&format!(
                    "({},{},{},{},{},{},{})",
                    k,
                    k % 10,
                    k % 1_000,
                    k % 100_000,
                    k % cards[3],
                    skew,
                    1
                ));
            }
            sql.push(';');
            conn.execute_sql(&sql).unwrap();
            id = end + 1;
        }
        db.checkpoint().unwrap();
    }

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn #50");
    let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
    let t_start = Instant::now();
    let base_rss = srv.baseline_metrics.rss_bytes;
    let cpu0 = srv.metrics().cpu_ms;

    let cols = [
        ("g10", cards[0]),
        ("g1k", cards[1]),
        ("g100k", cards[2]),
        ("gmax", cards[3]),
        ("gskew", 10_000),
    ];
    let mut notes = Vec::new();
    let mut all_ok = true;
    let mut last_b_per_grp = 0.0f64;

    for (col, exp_groups) in cols {
        let r0 = srv.metrics().rss_bytes;
        let tq = Instant::now();
        let (rows_n, sum_v, ok) = {
            c.send_simple_query_noflush(&format!(
                "SELECT {}, SUM(v) FROM hc GROUP BY {};",
                col, col
            ))
            .unwrap();
            c.flush().unwrap();
            let mut rc = 0i64;
            let mut sv = 0i64;
            let mut had_err = false;
            loop {
                let (tag, body) = c.read_msg().unwrap().expect("eof #50");
                match tag {
                    b'D' => {
                        rc += 1;
                        let mut pos = 0usize;
                        let _nc = dovetail_pgwire::wire::read_i16(&body, &mut pos).unwrap();
                        let l0 = dovetail_pgwire::wire::read_i32(&body, &mut pos).unwrap();
                        if l0 > 0 {
                            pos += l0 as usize;
                        }
                        let l1 = dovetail_pgwire::wire::read_i32(&body, &mut pos).unwrap();
                        if l1 > 0 {
                            let s = std::str::from_utf8(&body[pos..pos + l1 as usize]).unwrap_or("0");
                            sv += s.parse::<i64>().unwrap_or(0);
                        }
                    }
                    b'E' => had_err = true,
                    b'Z' => break,
                    _ => {}
                }
            }
            (rc, sv, !had_err)
        };
        let ms = tq.elapsed().as_secs_f64() * 1000.0;
        let r1 = srv.metrics().rss_bytes;
        let delta_b = r1.saturating_sub(r0);
        let bpg = delta_b as f64 / (rows_n.max(1) as f64);
        if col == "gmax" {
            last_b_per_grp = (r1.saturating_sub(base_rss)) as f64 / (rows_n.max(1) as f64);
        }
        let check_ok = ok && sum_v == n_rows && (col == "gskew" || rows_n == exp_groups);
        if !check_ok {
            all_ok = false;
        }
        notes.push(format!(
            "{}:{}g/{:.0}ms(RSS={:.1}M,{:.0}B/g)",
            col,
            rows_n,
            ms,
            mib(r1),
            bpg
        ));
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    c.terminate();
    srv.stop();
    cleanup_db(&db_path);

    ScenarioReport {
        id: 50,
        name: "High-Card GROUP BY".into(),
        category: "reliability".into(),
        status: if all_ok { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!("max {}g (~{:.0} B/grp)", cards[3], last_b_per_grp),
        p50_us: 0.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!("rows={} sumOK={} | {}", n_rows, all_ok, notes.join(" ")),
    }
}

/// #51 — Query Cancellation During Active CHECKPOINT (with concurrent durable writer + reopen integrity)
pub fn run_51_cancel_during_checkpoint(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_51_cancel_ckpt.dtdb");
    cleanup_db(&db_path);
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE cj (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT);").unwrap();
        conn.execute_sql("CREATE TABLE durable_log (id BIGINT PRIMARY KEY, tag TEXT);").unwrap();
        let mut sql = String::with_capacity(200_000);
        sql.push_str("INSERT INTO cj VALUES ");
        for i in 1..=5_000 {
            if i > 1 {
                sql.push(',');
            }
            sql.push_str(&format!("({},{},{})", i, i % 50, i));
        }
        sql.push(';');
        conn.execute_sql(&sql).unwrap();
        db.checkpoint().unwrap();
    }

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn #51");
    let addr = srv.addr;
    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;

    let stop = Arc::new(AtomicBool::new(false));
    let ckpt_active = Arc::new(AtomicBool::new(false));
    let ckpt_done = Arc::new(AtomicU64::new(0));
    let writer_committed = Arc::new(AtomicU64::new(0));
    let writer_errs = Arc::new(AtomicU64::new(0));

    // Thread 1: Durable writer continuously inserting rows
    let st_w = stop.clone();
    let wc = writer_committed.clone();
    let we = writer_errs.clone();
    let w_handle = thread::spawn(move || {
        let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
        let mut id = 1i64;
        let mut lats = Vec::new();
        while !st_w.load(Ordering::Relaxed) {
            let t0 = Instant::now();
            match c.simple_query(&format!("INSERT INTO durable_log VALUES ({}, 'w_{}');", id, id)) {
                Ok(r) if r.errors.is_empty() => {
                    wc.fetch_add(1, Ordering::AcqRel);
                    id += 1;
                    lats.push(t0.elapsed().as_secs_f64() * 1e6);
                }
                _ => {
                    we.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
        c.terminate();
        lats
    });

    // Thread 2: Explicit CHECKPOINT trigger loop so we confirm overlap with cancel!
    let st_ck = stop.clone();
    let cka = ckpt_active.clone();
    let ckd = ckpt_done.clone();
    let ck_handle = thread::spawn(move || {
        let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
        let mut ck_lats = Vec::new();
        while !st_ck.load(Ordering::Relaxed) {
            cka.store(true, Ordering::Release);
            let t0 = Instant::now();
            let _ = c.simple_query("CHECKPOINT;");
            ck_lats.push(t0.elapsed().as_secs_f64() * 1000.0);
            cka.store(false, Ordering::Release);
            ckd.fetch_add(1, Ordering::AcqRel);
            thread::sleep(Duration::from_millis(10));
        }
        c.terminate();
        ck_lats
    });

    // Main thread: run 10 long queries, wait until checkpoint has started/run, fire CancelRequest!
    let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
    let _ = c.set_read_timeout(Some(Duration::from_secs(4)));
    let (pid, sec) = (c.backend_pid, c.backend_secret);
    let mut cancel_lats = Vec::new();
    let mut canceled_ok = 0usize;
    let mut overlap_confirmed = 0usize;
    let reps = 8usize;

    for _ in 0..reps {
        let ck_before = ckpt_done.load(Ordering::Acquire);
        c.send_simple_query_noflush(
            "SELECT a.grp, COUNT(*) FROM cj a CROSS JOIN cj b GROUP BY a.grp;",
        )
        .unwrap();
        c.flush().unwrap();
        // Wait until at least one checkpoint is active or completed during this query (up to 150ms)
        let wait_deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < wait_deadline {
            if ckpt_active.load(Ordering::Acquire) || ckpt_done.load(Ordering::Acquire) > ck_before {
                overlap_confirmed += 1;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let tc = Instant::now();
        let _ = PgClient::send_cancel_request(addr, pid, sec);
        if let Ok(rep) = c.read_until_ready(true) {
            let cus = tc.elapsed().as_secs_f64() * 1e6;
            if rep.first_error().map(|e| e.sqlstate.as_str()) == Some("57014") {
                canceled_ok += 1;
                cancel_lats.push(cus);
            }
        }
        // Verify session immediately usable
        let _ = c.simple_query("SELECT 1;");
    }

    stop.store(true, Ordering::Relaxed);
    let mut w_lats = w_handle.join().unwrap();
    let ck_lats = ck_handle.join().unwrap();
    c.terminate();

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    srv.stop();

    // Reopen + verify durable writer rows & integrity_check
    let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
    let mut vc = Connection::new(db.clone());
    let reopen_cnt = match vc.execute_sql("SELECT COUNT(*) FROM durable_log;").unwrap().rows[0][0] {
        dovetail_common::Value::Int64(n) => n as u64,
        _ => 0,
    };
    let ic = vc.execute_sql("PRAGMA integrity_check;").unwrap();
    let ic_ok = matches!(
        ic.rows.first().and_then(|r| r.first()),
        Some(dovetail_common::Value::Text(s)) if s == "ok"
    );
    drop(vc);
    drop(db);
    cleanup_db(&db_path);

    let committed = writer_committed.load(Ordering::Acquire);
    let werr = writer_errs.load(Ordering::Acquire);
    let sc = summarize_us(&mut cancel_lats);
    let sw = summarize_us(&mut w_lats);
    let avg_ck = if ck_lats.is_empty() {
        0.0
    } else {
        ck_lats.iter().sum::<f64>() / ck_lats.len() as f64
    };

    let pass = canceled_ok == reps
        && overlap_confirmed >= 1
        && werr == 0
        && reopen_cnt == committed
        && ic_ok;

    ScenarioReport {
        id: 51,
        name: "Cancel During Checkpoint".into(),
        category: "reliability".into(),
        status: if pass { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!(
            "{}/{} 57014 (p99={:.1}ms) ckpt={}",
            canceled_ok,
            reps,
            sc.p99_us / 1000.0,
            ck_lats.len()
        ),
        p50_us: sc.p50_us,
        p95_us: sc.p95_us,
        p99_us: sc.p99_us,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!(
            "overlap={}/{} wCommit={}/{} wErr={} wP99={:.1}ms avgCkpt={:.1}ms integrity={}",
            overlap_confirmed,
            reps,
            reopen_cnt,
            committed,
            werr,
            sw.p99_us / 1000.0,
            avg_ck,
            if ic_ok { "OK" } else { "FAIL" }
        ),
    }
}

/// Normalized wire trace token for message-level PostgreSQL diffing (#52).
fn run_wire_trace_suite(
    addr: SocketAddr,
    user: &str,
    pass: Option<&str>,
    db_name: &str,
) -> Result<Vec<(String, Vec<String>)>, String> {
    let mut results: Vec<(String, Vec<String>)> = Vec::new();
    let mut c = PgClient::connect_with_timeout(addr, user, pass, db_name, Duration::from_secs(5))
        .map_err(|e| format!("connect {}: {}", addr, e))?;
    let _ = c.set_read_timeout(Some(Duration::from_secs(5)));

    let drain_one_sync = |cli: &mut PgClient| -> Result<Vec<String>, String> {
        let mut trace = Vec::new();
        loop {
            let Some((tag, body)) = cli.read_msg().map_err(|e| e.to_string())? else {
                return Err("EOF".into());
            };
            match tag {
                b'1' => trace.push("1".into()),
                b'2' => trace.push("2".into()),
                b'3' => trace.push("3".into()),
                b'n' => trace.push("n".into()),
                b'I' => trace.push("I".into()),
                b'T' => trace.push("T".into()),
                b't' => trace.push("t".into()),
                b'D' => {
                    // Include cell text for deterministic data equality check
                    let mut pos = 0usize;
                    let nc = dovetail_pgwire::wire::read_i16(&body, &mut pos).unwrap_or(0);
                    let mut cells = Vec::new();
                    for _ in 0..nc {
                        let len = dovetail_pgwire::wire::read_i32(&body, &mut pos).unwrap_or(-1);
                        if len < 0 {
                            cells.push("NULL".into());
                        } else {
                            let u = len as usize;
                            cells.push(String::from_utf8_lossy(&body[pos..pos + u]).into_owned());
                            pos += u;
                        }
                    }
                    trace.push(format!("D({})", cells.join(",")));
                }
                b'C' => {
                    let mut pos = 0usize;
                    let ct = dovetail_pgwire::wire::read_cstr(&body, &mut pos).unwrap_or_default();
                    trace.push(format!("C({})", ct));
                }
                b'E' => {
                    let mut pos = 0usize;
                    let mut code = String::new();
                    while pos < body.len() {
                        let k = body[pos];
                        pos += 1;
                        if k == 0 {
                            break;
                        }
                        if let Ok(v) = dovetail_pgwire::wire::read_cstr(&body, &mut pos) {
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
                _ => {} // Ignore Notice 'N' / ParameterStatus 'S'
            }
        }
    };

    // Setup clean probe table
    let _ = c.simple_query("DROP TABLE IF EXISTS probe;");
    let r = c.simple_query("CREATE TABLE probe (id INTEGER PRIMARY KEY);").map_err(|e| e.to_string())?;
    if !r.errors.is_empty() {
        return Err(format!("setup probe failed: {:?}", r.errors));
    }

    // 4 permutations of the P0 #45 distinguishing test (queued BEFORE reading!)
    let perms = [
        ("p45_H_Q_S", true, true, false),
        ("p45_Q_S_noH", false, true, false),
        ("p45_H_S_noQ", true, false, false),
        ("p45_Q_H_S_swapped", true, true, true),
    ];
    for (name, send_h, send_q, swap_qh) in perms {
        let _ = c.simple_query("DELETE FROM probe;");
        c.send_parse("bad_p", "SELECT * FROM no_such_tbl_52", &[]).map_err(|e| e.to_string())?;
        c.send_bind("", "bad_p", &[], &[], &[0]).map_err(|e| e.to_string())?;
        c.send_execute("", 0).map_err(|e| e.to_string())?;
        if swap_qh {
            if send_q {
                c.send_simple_query_noflush("INSERT INTO probe VALUES (1);").map_err(|e| e.to_string())?;
            }
            if send_h {
                c.send_flush_msg().map_err(|e| e.to_string())?;
            }
        } else {
            if send_h {
                c.send_flush_msg().map_err(|e| e.to_string())?;
            }
            if send_q {
                c.send_simple_query_noflush("INSERT INTO probe VALUES (1);").map_err(|e| e.to_string())?;
            }
        }
        c.send_sync().map_err(|e| e.to_string())?;
        c.flush().map_err(|e| e.to_string())?;

        let mut tr = drain_one_sync(&mut c)?;
        // Step 6: SELECT COUNT(*) FROM probe -> MUST be 0!
        c.send_simple_query_noflush("SELECT COUNT(*) FROM probe;").map_err(|e| e.to_string())?;
        c.flush().map_err(|e| e.to_string())?;
        tr.extend(drain_one_sync(&mut c)?);
        // Step 7: SELECT 1 -> MUST be 1!
        c.send_simple_query_noflush("SELECT 1;").map_err(|e| e.to_string())?;
        c.flush().map_err(|e| e.to_string())?;
        tr.extend(drain_one_sync(&mut c)?);
        results.push((name.into(), tr));
    }

    // Aborted txn recovery variants: ROLLBACK, COMMIT, END (must all leave probe empty & Ready 'I'!)
    for (name, end_cmd) in [
        ("txn_abort_ROLLBACK", "ROLLBACK;"),
        ("txn_abort_COMMIT", "COMMIT;"),
        ("txn_abort_END", "END;"),
    ] {
        let _ = c.simple_query("DELETE FROM probe;");
        let mut tr = Vec::new();
        for sql in [
            "BEGIN;",
            "INSERT INTO probe VALUES (10);",
            "SELECT * FROM no_such_tbl_52;",
            "SELECT 1;",
            end_cmd,
            "SELECT COUNT(*) FROM probe;",
        ] {
            c.send_simple_query_noflush(sql).map_err(|e| e.to_string())?;
            c.flush().map_err(|e| e.to_string())?;
            tr.extend(drain_one_sync(&mut c)?);
        }
        results.push((name.into(), tr));
    }

    // Duplicate named prepared statement (42P05)
    {
        c.send_parse("dup52", "SELECT 1", &[]).map_err(|e| e.to_string())?;
        c.send_parse("dup52", "SELECT 2", &[]).map_err(|e| e.to_string())?;
        c.send_sync().map_err(|e| e.to_string())?;
        c.flush().map_err(|e| e.to_string())?;
        let tr = drain_one_sync(&mut c)?;
        let _ = c.simple_query("DEALLOCATE dup52;");
        results.push(("dup_stmt_42P05".into(), tr));
    }

    // Bind wrong param count (08P01) + skip until Sync + recovery
    {
        c.send_parse("p52_two", "SELECT id FROM probe WHERE id = $1 OR id = $2", &[OID_INT8, OID_INT8])
            .map_err(|e| e.to_string())?;
        c.send_bind("", "p52_two", &[0], &[Some(b"1")], &[0]).map_err(|e| e.to_string())?; // only 1 param!
        c.send_execute("", 0).map_err(|e| e.to_string())?;
        c.send_sync().map_err(|e| e.to_string())?;
        c.flush().map_err(|e| e.to_string())?;
        let tr = drain_one_sync(&mut c)?;
        let _ = c.simple_query("DEALLOCATE p52_two;");
        results.push(("bind_wrong_count_08P01".into(), tr));
    }

    // Execute PK duplicate (23505) in Extended Query + recovery
    {
        let _ = c.simple_query("DELETE FROM probe;");
        let _ = c.simple_query("INSERT INTO probe VALUES (7);");
        c.send_parse("p52_ins", "INSERT INTO probe VALUES ($1)", &[OID_INT8]).map_err(|e| e.to_string())?;
        c.send_bind("", "p52_ins", &[0], &[Some(b"7")], &[0]).map_err(|e| e.to_string())?;
        c.send_execute("", 0).map_err(|e| e.to_string())?;
        c.send_sync().map_err(|e| e.to_string())?;
        c.flush().map_err(|e| e.to_string())?;
        let tr = drain_one_sync(&mut c)?;
        let _ = c.simple_query("DEALLOCATE p52_ins;");
        results.push(("exec_pk_dup_23505".into(), tr));
    }

    c.terminate();
    Ok(results)
}

/// #52 — Message-Level Wire Trace Diff against Real PostgreSQL (or spec oracle when `--pg-addr` omitted)
pub fn run_52_pg_wire_diff(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_52_diff.dtdb");
    cleanup_db(&db_path);
    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn #52");
    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;

    let dt_traces = run_wire_trace_suite(srv.addr, "postgres", None, "dovetail");
    let m = srv.metrics();
    srv.stop();
    cleanup_db(&db_path);

    let dt_traces = match dt_traces {
        Ok(t) => t,
        Err(e) => {
            return ScenarioReport {
                id: 52,
                name: "PG Wire Trace Diff".into(),
                category: "reliability".into(),
                status: Status::Fail,
                elapsed_ms: t_start.elapsed().as_secs_f64() * 1000.0,
                primary_metric: "DT trace failed".into(),
                p50_us: 0.0,
                p95_us: 0.0,
                p99_us: 0.0,
                server_rss_mib: mib(m.rss_bytes),
                server_peak_rss_mib: mib(m.peak_rss_bytes),
                server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
                server_threads: m.threads,
                server_handles: m.handles_or_fds,
                details: e,
            };
        }
    };

    let mut diffs = Vec::new();
    let mode_label: String;

    if let Some(pg_addr) = cfg.pg_ref_addr {
        mode_label = format!("vs PostgreSQL @{}", pg_addr);
        match run_wire_trace_suite(
            pg_addr,
            &cfg.pg_ref_user,
            cfg.pg_ref_pass.as_deref(),
            &cfg.pg_ref_db,
        ) {
            Ok(pg_traces) => {
                for ((name, dt_t), (_, pg_t)) in dt_traces.iter().zip(pg_traces.iter()) {
                    if dt_t != pg_t {
                        diffs.push(format!("{}: DT={:?} != PG={:?}", name, dt_t, pg_t));
                    }
                }
            }
            Err(e) => {
                diffs.push(format!("PG ref conn err: {}", e));
            }
        }
    } else {
        mode_label = "spec-oracle (pass --pg-addr for live PG diff)".into();
        // Verify exact PostgreSQL spec invariants directly!
        let exp_p45 = vec![
            "E(42P01)", "Z(I)",
            "T", "D(0)", "C(SELECT 1)", "Z(I)",
            "T", "D(1)", "C(SELECT 1)", "Z(I)",
        ];
        for (name, tr) in &dt_traces {
            if name.starts_with("p45_") && tr.iter().map(|s| s.as_str()).collect::<Vec<_>>() != exp_p45 {
                diffs.push(format!("{}: got {:?}", name, tr));
            }
            if name.starts_with("txn_abort_") {
                let s = tr.join(",");
                if !s.contains("E(42P01),Z(E),E(25P02),Z(E),C(ROLLBACK),Z(I),T,D(0)") {
                    diffs.push(format!("{}: got {}", name, s));
                }
            }
            if name == "dup_stmt_42P05" && !tr.iter().any(|x| x == "E(42P05)") {
                diffs.push(format!("{}: {:?}", name, tr));
            }
            if name == "bind_wrong_count_08P01" && !tr.iter().any(|x| x == "E(08P01)") {
                diffs.push(format!("{}: {:?}", name, tr));
            }
            if name == "exec_pk_dup_23505" && !tr.iter().any(|x| x == "E(23505)") {
                diffs.push(format!("{}: {:?}", name, tr));
            }
        }
    }

    ScenarioReport {
        id: 52,
        name: "PG Wire Trace Diff".into(),
        category: "reliability".into(),
        status: if diffs.is_empty() { Status::Pass } else { Status::Fail },
        elapsed_ms: t_start.elapsed().as_secs_f64() * 1000.0,
        primary_metric: format!(
            "{}/{} traces identical",
            dt_traces.len().saturating_sub(diffs.len()),
            dt_traces.len()
        ),
        p50_us: 0.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: if diffs.is_empty() {
            format!("{} | 0 diffs across 10 wire-level flows", mode_label)
        } else {
            format!("{} | DIFFS: {}", mode_label, diffs.join(" ; "))
        },
    }
}

/// #53 — Repeated Query Cancellation Stress (true-cancel vs late vs timeout + zero leaks + canary)
pub fn run_53_repeated_cancellation(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_53_rep_cancel.dtdb");
    cleanup_db(&db_path);
    let reps = cfg.cancel_reps.unwrap_or(match cfg.profile {
        Profile::Quick => 100usize,
        Profile::Full | Profile::Soak => 1_000usize,
    });
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE cj (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT);").unwrap();
        let mut sql = String::with_capacity(200_000);
        sql.push_str("INSERT INTO cj VALUES ");
        for i in 1..=5_000 {
            if i > 1 {
                sql.push(',');
            }
            sql.push_str(&format!("({},{},{})", i, i % 50, i));
        }
        sql.push(';');
        conn.execute_sql(&sql).unwrap();
        db.checkpoint().unwrap();
    }

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn #53");
    let addr = srv.addr;
    let t_start = Instant::now();
    let m0 = srv.metrics();

    // Separate canary session continuously running SELECT 1 (must NEVER be canceled!)
    let stop_canary = Arc::new(AtomicBool::new(false));
    let canary_errs = Arc::new(AtomicU64::new(0));
    let canary_ok = Arc::new(AtomicU64::new(0));
    let sc_flag = stop_canary.clone();
    let ce = canary_errs.clone();
    let co = canary_ok.clone();
    let canary_h = thread::spawn(move || {
        let mut cc = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
        while !sc_flag.load(Ordering::Relaxed) {
            match cc.simple_query("SELECT 1;") {
                Ok(r) if r.errors.is_empty() && r.text_cell(0, 0).as_deref() == Some("1") => {
                    co.fetch_add(1, Ordering::Relaxed);
                }
                _ => {
                    ce.fetch_add(1, Ordering::Relaxed);
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        cc.terminate();
    });

    let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
    let _ = c.set_read_timeout(Some(Duration::from_secs(4)));
    let (pid, sec) = (c.backend_pid, c.backend_secret);

    let mut true_cancels = 0usize;
    let mut late_completes = 0usize;
    let mut timeouts = 0usize;
    let mut spillovers = 0usize;
    let mut lats = Vec::with_capacity(reps);

    for _ in 0..reps {
        c.send_simple_query_noflush(
            "SELECT a.grp, COUNT(*) FROM cj a CROSS JOIN cj b GROUP BY a.grp;",
        )
        .unwrap();
        c.flush().unwrap();
        // Give server 12ms to enter query loop so cancel hits mid-execution
        thread::sleep(Duration::from_millis(12));
        let tc = Instant::now();
        let _ = PgClient::send_cancel_request(addr, pid, sec);
        match c.read_until_ready(true) {
            Ok(rep) => {
                let cus = tc.elapsed().as_secs_f64() * 1e6;
                if rep.first_error().map(|e| e.sqlstate.as_str()) == Some("57014") {
                    true_cancels += 1;
                    lats.push(cus);
                } else {
                    late_completes += 1;
                }
            }
            Err(_) => {
                timeouts += 1;
                break;
            }
        }
        // Next query on SAME session must succeed with zero cancel spillover!
        match c.simple_query("SELECT 1;") {
            Ok(r) if r.errors.is_empty() && r.text_cell(0, 0).as_deref() == Some("1") => {}
            _ => spillovers += 1,
        }
    }

    stop_canary.store(true, Ordering::Relaxed);
    canary_h.join().unwrap();
    c.terminate();
    thread::sleep(Duration::from_millis(100));

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m1 = srv.metrics();
    srv.stop();
    cleanup_db(&db_path);

    let s = summarize_us(&mut lats);
    let ce_cnt = canary_errs.load(Ordering::Acquire);
    let co_cnt = canary_ok.load(Ordering::Acquire);
    let thr_d = m1.threads as i64 - m0.threads as i64;
    let hnd_d = m1.handles_or_fds as i64 - m0.handles_or_fds as i64;
    let rss_d = mib(m1.rss_bytes.saturating_sub(m0.rss_bytes));

    let pass = true_cancels == reps
        && timeouts == 0
        && spillovers == 0
        && ce_cnt == 0
        && thr_d <= 2
        && rss_d < 32.0;

    ScenarioReport {
        id: 53,
        name: "Repeated Cancellation".into(),
        category: "reliability".into(),
        status: if pass { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!(
            "{}/{} 57014 (p99={:.1}ms)",
            true_cancels,
            reps,
            s.p99_us / 1000.0
        ),
        p50_us: s.p50_us,
        p95_us: s.p95_us,
        p99_us: s.p99_us,
        server_rss_mib: mib(m1.rss_bytes),
        server_peak_rss_mib: mib(m1.peak_rss_bytes),
        server_cpu_ms: (m1.cpu_ms - m0.cpu_ms).max(0.0),
        server_threads: m1.threads,
        server_handles: m1.handles_or_fds,
        details: format!(
            "late={} timeout={} spillover={} | canary={}/{}err | rss+{:.1}M thr d={:+} hnd d={:+}",
            late_completes, timeouts, spillovers, co_cnt, ce_cnt, rss_d, thr_d, hnd_d
        ),
    }
}
