use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_pgwire::wire::{OID_INT8, OID_TEXT};

use crate::client::PgClient;
use crate::proc_metrics::{cleanup_db, mib, summarize_us, total_db_disk_bytes, Rng64};
use crate::server_proc::ServerProcess;
use crate::types::{BenchConfig, Profile, ScenarioReport, Status};

fn seed_users_table(db_path: &std::path::Path, n_rows: i64) {
    let db = Arc::new(Database::open(db_path, DatabaseOptions::default()).expect("seed users"));
    let mut conn = Connection::new(db.clone());
    conn.execute_sql(
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT, score BIGINT, payload TEXT);",
    )
    .unwrap();
    let batch = 5_000i64;
    let mut id = 1i64;
    while id <= n_rows {
        let end = (id + batch - 1).min(n_rows);
        let mut sql = String::with_capacity(300_000);
        sql.push_str("INSERT INTO users VALUES ");
        for k in id..=end {
            if k > id {
                sql.push(',');
            }
            sql.push_str(&format!(
                "({},'user_{}',{},'payload_data_padding_{:012}')",
                k,
                k,
                k * 3,
                k
            ));
        }
        sql.push(';');
        conn.execute_sql(&sql).unwrap();
        id = end + 1;
    }
    db.checkpoint().unwrap();
}

/// #39 — Concurrent Readers (1..128/256 clients, prepared PK lookup, scaling efficiency)
pub fn run_39_concurrent_readers(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_39_readers.dtdb");
    cleanup_db(&db_path);
    let (n_rows, levels, run_dur): (i64, &[usize], Duration) = match cfg.profile {
        Profile::Quick => (50_000, &[1, 2, 4, 8, 16, 32, 64, 128], Duration::from_secs(2)),
        Profile::Full | Profile::Soak => (200_000, &[1, 2, 4, 8, 16, 32, 64, 128, 256], Duration::from_secs(5)),
    };
    seed_users_table(&db_path, n_rows);

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #39");
    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;

    let mut qps_1 = 0.0f64;
    let mut peak_qps = 0.0f64;
    let mut peak_n = 1usize;
    let mut peak_lats = Vec::new();
    let mut notes = Vec::new();
    let mut total_errs = 0usize;

    for &n_clients in levels {
        let stop = Arc::new(AtomicBool::new(false));
        let ready_barrier = Arc::new(Barrier::new(n_clients + 1));
        let start_gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let addr = srv.addr;
        let mut joins = Vec::with_capacity(n_clients);

        // Establish connections in paced waves BEFORE the measurement gate so steady-state
        // worker concurrency at 128-256 clients is measured cleanly without a simultaneous SYN burst
        // (connection establishment storms are tested separately in #30 Connection Storm).
        let t_conn_start = Instant::now();
        let mut pre_conns: Vec<Option<PgClient>> = Vec::with_capacity(n_clients);
        let mut conn_errs = 0usize;
        let mut first_err_msg: Option<String> = None;
        for cid in 0..n_clients {
            let mut conn_opt = None;
            let mut last_err = String::new();
            for attempt in 0..4u64 {
                match PgClient::connect_with_timeout(
                    addr,
                    "postgres",
                    None,
                    "dovetail",
                    Duration::from_secs(15),
                ) {
                    Ok(mut c) => {
                        if c.send_parse("r_pk", "SELECT id, name, score FROM users WHERE id = $1", &[OID_INT8]).is_ok()
                            && c.send_sync().is_ok()
                            && c.flush().is_ok()
                            && c.read_until_ready(true).is_ok()
                        {
                            conn_opt = Some(c);
                            break;
                        } else {
                            last_err = "parse_sync_failed".into();
                        }
                    }
                    Err(e) => {
                        last_err = format!("{}", e);
                        if attempt < 3 {
                            thread::sleep(Duration::from_millis(15 * (attempt + 1)));
                        }
                    }
                }
            }
            if conn_opt.is_none() {
                conn_errs += 1;
                if first_err_msg.is_none() {
                    first_err_msg = Some(format!("conn[{}]:{}", cid, last_err));
                }
            }
            pre_conns.push(conn_opt);
        }
        let conn_ms = t_conn_start.elapsed().as_secs_f64() * 1000.0;

        for (cid, conn_opt) in pre_conns.into_iter().enumerate() {
            let st = stop.clone();
            let rb = ready_barrier.clone();
            let sg = start_gate.clone();
            joins.push(thread::spawn(move || {
                let Some(mut c) = conn_opt else {
                    rb.wait();
                    return (0usize, 0usize, Vec::new(), None::<String>);
                };
                let mut rng = Rng64::new(0x3900 + cid as u64);
                let mut ok = 0usize;
                let mut err = 0usize;
                let mut err_detail: Option<String> = None;
                let mut lats = Vec::with_capacity(4096);
                rb.wait();
                {
                    let (lock, cvar) = &*sg;
                    let mut go = lock.lock().unwrap();
                    while !*go {
                        go = cvar.wait(go).unwrap();
                    }
                }
                while !st.load(Ordering::Relaxed) {
                    let key = 1 + (rng.range_u64(n_rows as u64) as i64);
                    let kb = key.to_be_bytes();
                    let t0 = Instant::now();
                    if let Err(e) = c.send_bind("", "r_pk", &[1], &[Some(&kb)], &[0])
                        .and_then(|_| c.send_execute("", 0))
                        .and_then(|_| c.send_sync())
                        .and_then(|_| c.flush())
                    {
                        err += 1;
                        err_detail = Some(format!("send:{}", e));
                        break;
                    }
                    match c.read_until_ready(true) {
                        Ok(r) if r.rows.len() == 1 => {
                            ok += 1;
                            if lats.len() < 4096 {
                                lats.push(t0.elapsed().as_secs_f64() * 1e6);
                            }
                        }
                        Ok(r) => {
                            err += 1;
                            err_detail = Some(format!("rows={} errs={:?}", r.rows.len(), r.first_error().map(|x| x.message.clone())));
                            break;
                        }
                        Err(e) => {
                            err += 1;
                            err_detail = Some(format!("read:{}", e));
                            break;
                        }
                    }
                }
                c.terminate_graceful();
                (ok, err, lats, err_detail)
            }));
        }

        // Wait until all worker threads are spawned & ready, record `t_lvl` STRICTLY BEFORE
        // releasing workers so high thread counts (128-256c) can never run unmeasured work
        // before the timer starts!
        ready_barrier.wait();
        let t_lvl = Instant::now();
        {
            let (lock, cvar) = &*start_gate;
            let mut go = lock.lock().unwrap();
            *go = true;
            cvar.notify_all();
        }
        thread::sleep(run_dur);
        stop.store(true, Ordering::Relaxed);

        let mut ok_sum = 0usize;
        let mut err_sum = conn_errs;
        let mut lvl_lats = Vec::new();
        for j in joins {
            let (o, e, mut l, ed) = j.join().unwrap_or((0, 1, Vec::new(), Some("panic".into())));
            ok_sum += o;
            err_sum += e;
            if first_err_msg.is_none() {
                first_err_msg = ed;
            }
            lvl_lats.append(&mut l);
        }
        let sec = t_lvl.elapsed().as_secs_f64().max(1e-6);
        let qps = ok_sum as f64 / sec;
        if n_clients == 1 {
            qps_1 = qps.max(1.0);
        }
        let eff = qps / (n_clients as f64 * qps_1);
        let sl = summarize_us(&mut lvl_lats);
        if qps > peak_qps {
            peak_qps = qps;
            peak_n = n_clients;
            peak_lats = lvl_lats;
        }
        total_errs += err_sum;
        let err_tag = if err_sum > 0 {
            format!(",err={}({})", err_sum, first_err_msg.as_deref().unwrap_or("?"))
        } else {
            String::new()
        };
        notes.push(format!(
            "{}c:{:.0}qps(eff={:.0}%,p99={:.1}ms,conn={:.0}ms,sec={:.1}s{})",
            n_clients,
            qps,
            eff * 100.0,
            sl.p99_us / 1000.0,
            conn_ms,
            sec,
            err_tag
        ));
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    srv.stop();
    cleanup_db(&db_path);

    let s_peak = summarize_us(&mut peak_lats);
    ScenarioReport {
        id: 39,
        name: "Concurrent Readers".into(),
        category: "concurrency".into(),
        status: if total_errs == 0 { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!("peak {:.0} QPS @{}c (1c={:.0})", peak_qps, peak_n, qps_1),
        p50_us: s_peak.p50_us,
        p95_us: s_peak.p95_us,
        p99_us: s_peak.p99_us,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!("err={} | {}", total_errs, notes.join(" ")),
    }
}

/// #40 — Concurrent Writers (1..64/128 clients, WAL+FULL, disjoint INSERT + hot UPDATE + reopen durability verify)
pub fn run_40_concurrent_writers(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_40_writers.dtdb");
    cleanup_db(&db_path);
    let (levels, run_dur): (&[usize], Duration) = match cfg.profile {
        Profile::Quick => (&[1, 4, 8, 16, 32, 64], Duration::from_secs(2)),
        Profile::Full | Profile::Soak => (&[1, 2, 4, 8, 16, 32, 64, 128], Duration::from_secs(4)),
    };

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #40");
    {
        let mut s = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("init #40");
        s.simple_query("CREATE TABLE events (id BIGINT PRIMARY KEY, payload TEXT);").unwrap();
        s.simple_query("CREATE TABLE hot_acct (id BIGINT PRIMARY KEY, bal BIGINT);").unwrap();
        s.simple_query("INSERT INTO hot_acct VALUES (1,0),(2,0),(3,0),(4,0),(5,0),(6,0),(7,0),(8,0);").unwrap();
        s.terminate();
    }

    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;
    let next_id = Arc::new(AtomicU64::new(1));
    let mut total_committed_inserts = 0u64;
    let mut notes = Vec::new();
    let mut peak_tps = 0.0f64;
    let mut peak_n = 1usize;
    let mut peak_lats = Vec::new();
    let mut total_errs = 0usize;

    // Part A: Disjoint key durable commits across concurrency levels
    for &n_clients in levels {
        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(n_clients + 1));
        let addr = srv.addr;
        let mut joins = Vec::with_capacity(n_clients);

        for _ in 0..n_clients {
            let st = stop.clone();
            let b = barrier.clone();
            let id_gen = next_id.clone();
            joins.push(thread::spawn(move || {
                let Ok(mut c) = PgClient::connect_with_timeout(addr, "postgres", None, "dovetail", Duration::from_secs(10)) else {
                    b.wait();
                    return (0u64, 1usize, Vec::new());
                };
                if c.send_parse("w_ins", "INSERT INTO events (id, payload) VALUES ($1, $2)", &[OID_INT8, OID_TEXT]).is_err()
                    || c.send_sync().is_err()
                    || c.flush().is_err()
                    || c.read_until_ready(true).is_err()
                {
                    b.wait();
                    return (0u64, 1usize, Vec::new());
                }
                let mut committed = 0u64;
                let mut err = 0usize;
                let mut lats = Vec::with_capacity(2048);
                b.wait();
                while !st.load(Ordering::Relaxed) {
                    let id = id_gen.fetch_add(1, Ordering::Relaxed) as i64;
                    let idb = id.to_be_bytes();
                    let payload = format!("evt_payload_{}", id);
                    let t0 = Instant::now();
                    // Explicit BEGIN; INSERT ...; COMMIT;
                    let r1 = c.simple_query("BEGIN;");
                    if r1.is_err() {
                        err += 1;
                        break;
                    }
                    let ok_ins = c.send_bind("", "w_ins", &[1, 0], &[Some(&idb), Some(payload.as_bytes())], &[0]).is_ok()
                        && c.send_execute("", 0).is_ok()
                        && c.send_sync().is_ok()
                        && c.flush().is_ok()
                        && c.read_until_ready(true).map(|r| r.errors.is_empty()).unwrap_or(false);
                    if !ok_ins {
                        let _ = c.simple_query("ROLLBACK;");
                        err += 1;
                        continue;
                    }
                    match c.simple_query("COMMIT;") {
                        Ok(r) if r.errors.is_empty() && r.ready_state == b'I' => {
                            committed += 1;
                            if lats.len() < 2048 {
                                lats.push(t0.elapsed().as_secs_f64() * 1e6);
                            }
                        }
                        _ => {
                            let _ = c.simple_query("ROLLBACK;");
                            err += 1;
                        }
                    }
                }
                c.terminate();
                (committed, err, lats)
            }));
        }

        barrier.wait();
        let t_lvl = Instant::now();
        thread::sleep(run_dur);
        stop.store(true, Ordering::Relaxed);

        let mut c_sum = 0u64;
        let mut e_sum = 0usize;
        let mut lvl_lats = Vec::new();
        for j in joins {
            let (co, er, mut l) = j.join().unwrap_or((0, 1, Vec::new()));
            c_sum += co;
            e_sum += er;
            lvl_lats.append(&mut l);
        }
        total_committed_inserts += c_sum;
        total_errs += e_sum;
        let sec = t_lvl.elapsed().as_secs_f64().max(1e-6);
        let tps = c_sum as f64 / sec;
        let sl = summarize_us(&mut lvl_lats);
        if tps > peak_tps {
            peak_tps = tps;
            peak_n = n_clients;
            peak_lats = lvl_lats;
        }
        notes.push(format!(
            "{}w:{:.0}tps(p99={:.1}ms)",
            n_clients,
            tps,
            sl.p99_us / 1000.0
        ));
    }

    // Part B: Hot-row contention (8 writers updating 8 accounts with retries)
    let hot_workers = 8usize;
    let hot_iters = 50usize;
    let barrier = Arc::new(Barrier::new(hot_workers));
    let addr = srv.addr;
    let mut hjoins = Vec::with_capacity(hot_workers);
    for wid in 0..hot_workers {
        let b = barrier.clone();
        hjoins.push(thread::spawn(move || {
            let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
            let mut rng = Rng64::new(0x40B0 + wid as u64);
            let mut committed = 0u64;
            let mut retries = 0u64;
            b.wait();
            for _ in 0..hot_iters {
                let acct = 1 + (rng.range_u64(8) as i64);
                loop {
                    let _ = c.simple_query("BEGIN;");
                    let u = c.simple_query(&format!("UPDATE hot_acct SET bal = bal + 1 WHERE id = {};", acct));
                    let ok = u.map(|r| r.errors.is_empty()).unwrap_or(false)
                        && c.simple_query("COMMIT;").map(|r| r.errors.is_empty() && r.ready_state == b'I').unwrap_or(false);
                    if ok {
                        committed += 1;
                        break;
                    } else {
                        let _ = c.simple_query("ROLLBACK;");
                        retries += 1;
                    }
                }
            }
            c.terminate();
            (committed, retries)
        }));
    }
    let mut hot_committed = 0u64;
    let mut hot_retries = 0u64;
    for j in hjoins {
        let (co, rt) = j.join().unwrap();
        hot_committed += co;
        hot_retries += rt;
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    let disk_mib = total_db_disk_bytes(&db_path) as f64 / (1024.0 * 1024.0);
    srv.stop();

    // Reopen durability verification!
    let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).expect("reopen #40"));
    let mut vc = Connection::new(db.clone());
    let ev_cnt = match vc.execute_sql("SELECT COUNT(*) FROM events;").unwrap().rows[0][0] {
        dovetail_common::Value::Int64(n) => n as u64,
        _ => 0,
    };
    let hot_sum = match vc.execute_sql("SELECT SUM(bal) FROM hot_acct;").unwrap().rows[0][0] {
        dovetail_common::Value::Int64(n) => n as u64,
        _ => 0,
    };
    drop(vc);
    drop(db);
    cleanup_db(&db_path);

    let durable_ok = ev_cnt == total_committed_inserts && hot_sum == hot_committed;
    let s_peak = summarize_us(&mut peak_lats);

    ScenarioReport {
        id: 40,
        name: "Concurrent Writers".into(),
        category: "concurrency".into(),
        status: if total_errs == 0 && durable_ok {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms,
        primary_metric: format!("peak {:.0} TPS @{}w", peak_tps, peak_n),
        p50_us: s_peak.p50_us,
        p95_us: s_peak.p95_us,
        p99_us: s_peak.p99_us,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!(
            "reopen={}(ev={}/{},hot={}/{},retries={}) disk={:.1}M err={} | {}",
            if durable_ok { "OK" } else { "LOSS!" },
            ev_cnt,
            total_committed_inserts,
            hot_sum,
            hot_committed,
            hot_retries,
            disk_mib,
            total_errs,
            notes.join(" ")
        ),
    }
}

/// #41 — Mixed OLTP (80% SELECT / 10% UPDATE / 5% INSERT / 5% DELETE, Zipfian, closed + open-loop)
pub fn run_41_mixed_oltp(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_41_mixed.dtdb");
    cleanup_db(&db_path);
    let n_rows = 20_000i64;
    seed_users_table(&db_path, n_rows);

    let (n_clients, dur) = match cfg.profile {
        Profile::Quick => (16usize, Duration::from_secs(3)),
        Profile::Full | Profile::Soak => (32usize, Duration::from_secs(10)),
    };

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #41");
    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(n_clients + 1));
    let next_ins_id = Arc::new(AtomicU64::new((n_rows + 1) as u64));
    let addr = srv.addr;

    let mut joins = Vec::with_capacity(n_clients);
    for cid in 0..n_clients {
        let st = stop.clone();
        let b = barrier.clone();
        let gen = next_ins_id.clone();
        joins.push(thread::spawn(move || {
            let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
            c.send_parse("m_sel", "SELECT id, name, score FROM users WHERE id = $1", &[OID_INT8]).unwrap();
            c.send_sync().unwrap();
            c.flush().unwrap();
            let _ = c.read_until_ready(true).unwrap();

            let mut rng = Rng64::new(0x4100 + cid as u64);
            let mut read_lats = Vec::with_capacity(4096);
            let mut write_lats = Vec::with_capacity(2048);
            let mut ops = 0u64;
            let mut retries = 0u64;
            let mut errs = 0u64;
            let mut inserted_ids: Vec<i64> = Vec::new();

            b.wait();
            while !st.load(Ordering::Relaxed) {
                let roll = rng.range_u64(100);
                let t0 = Instant::now();
                if roll < 80 {
                    let k = rng.skewed_id(n_rows);
                    let kb = k.to_be_bytes();
                    let ok = c.send_bind("", "m_sel", &[1], &[Some(&kb)], &[0]).is_ok()
                        && c.send_execute("", 0).is_ok()
                        && c.send_sync().is_ok()
                        && c.flush().is_ok()
                        && c.read_until_ready(true).map(|r| r.errors.is_empty()).unwrap_or(false);
                    if ok {
                        ops += 1;
                        if read_lats.len() < 4096 {
                            read_lats.push(t0.elapsed().as_secs_f64() * 1e6);
                        }
                    } else {
                        errs += 1;
                    }
                } else if roll < 90 {
                    let k = rng.skewed_id(n_rows);
                    match c.simple_query(&format!("UPDATE users SET score = score + 1 WHERE id = {};", k)) {
                        Ok(r) if r.errors.is_empty() => {
                            ops += 1;
                            if write_lats.len() < 2048 {
                                write_lats.push(t0.elapsed().as_secs_f64() * 1e6);
                            }
                        }
                        Ok(r) if r.first_error().map(|e| e.sqlstate.as_str()) == Some("40001") => {
                            retries += 1;
                        }
                        _ => errs += 1,
                    }
                } else if roll < 95 || inserted_ids.is_empty() {
                    let id = gen.fetch_add(1, Ordering::Relaxed) as i64;
                    match c.simple_query(&format!("INSERT INTO users VALUES ({},'new_{}',1,'mix');", id, id)) {
                        Ok(r) if r.errors.is_empty() => {
                            ops += 1;
                            inserted_ids.push(id);
                            if write_lats.len() < 2048 {
                                write_lats.push(t0.elapsed().as_secs_f64() * 1e6);
                            }
                        }
                        _ => errs += 1,
                    }
                } else {
                    let del_id = inserted_ids.pop().unwrap();
                    match c.simple_query(&format!("DELETE FROM users WHERE id = {};", del_id)) {
                        Ok(r) if r.errors.is_empty() => {
                            ops += 1;
                            if write_lats.len() < 2048 {
                                write_lats.push(t0.elapsed().as_secs_f64() * 1e6);
                            }
                        }
                        _ => errs += 1,
                    }
                }
            }
            c.terminate();
            (ops, retries, errs, read_lats, write_lats)
        }));
    }

    barrier.wait();
    let t_run = Instant::now();
    thread::sleep(dur);
    stop.store(true, Ordering::Relaxed);

    let mut total_ops = 0u64;
    let mut min_client_ops = u64::MAX;
    let mut total_retries = 0u64;
    let mut total_errs = 0u64;
    let mut all_r = Vec::new();
    let mut all_w = Vec::new();
    for j in joins {
        let (o, rt, er, mut rl, mut wl) = j.join().unwrap();
        total_ops += o;
        if o < min_client_ops {
            min_client_ops = o;
        }
        total_retries += rt;
        total_errs += er;
        all_r.append(&mut rl);
        all_w.append(&mut wl);
    }
    let sec = t_run.elapsed().as_secs_f64().max(1e-6);
    let closed_tps = total_ops as f64 / sec;
    let min_client_tps = min_client_ops as f64 / sec;

    // Open-loop fixed-rate probe (500 req/s for 2s on single connection to measure queueing latency)
    let mut ol_lats = Vec::with_capacity(1000);
    {
        let mut ol_c = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
        let ol_n = 500usize;
        let interval = Duration::from_micros(2000); // 500 req/s
        let ol_t0 = Instant::now();
        let mut rng = Rng64::new(0x41_01);
        for i in 0..ol_n {
            let sched = ol_t0 + interval * (i as u32);
            let now = Instant::now();
            if sched > now {
                thread::sleep(sched - now);
            }
            let k = rng.skewed_id(n_rows);
            let _ = ol_c.simple_query(&format!("SELECT id, score FROM users WHERE id = {};", k));
            ol_lats.push(Instant::now().duration_since(sched).as_secs_f64() * 1e6);
        }
        ol_c.terminate();
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    srv.stop();
    cleanup_db(&db_path);

    let sr = summarize_us(&mut all_r);
    let sw = summarize_us(&mut all_w);
    let sol = summarize_us(&mut ol_lats);

    ScenarioReport {
        id: 41,
        name: "Mixed OLTP (80/10/5/5)".into(),
        category: "concurrency".into(),
        status: if total_errs == 0 && min_client_ops > 0 {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms,
        primary_metric: format!("{:.0} ops/s ({}c)", closed_tps, n_clients),
        p50_us: sr.p50_us,
        p95_us: sr.p95_us,
        p99_us: sr.p99_us,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!(
            "minCli={:.0}/s retry={} err={} | R p50/p99={:.0}/{:.0}us | W p50/p99={:.0}/{:.0}us | OL(500/s) p99={:.0}us",
            min_client_tps, total_retries, total_errs, sr.p50_us, sr.p99_us, sw.p50_us, sw.p99_us, sol.p99_us
        ),
    }
}

/// #42 — Slow Client Backpressure (32 fast clients baseline vs +1 slow 16 KiB/s client scanning large table)
pub fn run_42_slow_client_backpressure(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_42_backpressure.dtdb");
    cleanup_db(&db_path);
    let (n_rows, win_dur) = match cfg.profile {
        Profile::Quick => (150_000i64, Duration::from_secs(3)),
        Profile::Full | Profile::Soak => (500_000i64, Duration::from_secs(6)),
    };
    seed_users_table(&db_path, n_rows);

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #42");
    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;

    let run_fast_window = |addr: std::net::SocketAddr, dur: Duration| -> (f64, crate::proc_metrics::LatencySummary, usize) {
        let fast_n = 32usize;
        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(fast_n + 1));
        let mut joins = Vec::with_capacity(fast_n);
        for cid in 0..fast_n {
            let st = stop.clone();
            let b = barrier.clone();
            joins.push(thread::spawn(move || {
                let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
                c.send_parse("f_pk", "SELECT id, name, score FROM users WHERE id = $1", &[OID_INT8]).unwrap();
                c.send_sync().unwrap();
                c.flush().unwrap();
                let _ = c.read_until_ready(true).unwrap();
                let mut rng = Rng64::new(0x4200 + cid as u64);
                let mut ok = 0usize;
                let mut err = 0usize;
                let mut lats = Vec::with_capacity(2048);
                b.wait();
                while !st.load(Ordering::Relaxed) {
                    let k = 1 + (rng.range_u64(n_rows as u64) as i64);
                    let kb = k.to_be_bytes();
                    let t0 = Instant::now();
                    if c.send_bind("", "f_pk", &[1], &[Some(&kb)], &[0]).is_err()
                        || c.send_execute("", 0).is_err()
                        || c.send_sync().is_err()
                        || c.flush().is_err()
                    {
                        err += 1;
                        break;
                    }
                    match c.read_until_ready(true) {
                        Ok(r) if r.rows.len() == 1 => {
                            ok += 1;
                            if lats.len() < 2048 {
                                lats.push(t0.elapsed().as_secs_f64() * 1e6);
                            }
                        }
                        _ => err += 1,
                    }
                }
                c.terminate();
                (ok, err, lats)
            }));
        }
        barrier.wait();
        let tw = Instant::now();
        thread::sleep(dur);
        stop.store(true, Ordering::Relaxed);
        let mut ok_sum = 0usize;
        let mut err_sum = 0usize;
        let mut all_lats = Vec::new();
        for j in joins {
            let (o, e, mut l) = j.join().unwrap();
            ok_sum += o;
            err_sum += e;
            all_lats.append(&mut l);
        }
        let qps = ok_sum as f64 / tw.elapsed().as_secs_f64().max(1e-6);
        (qps, summarize_us(&mut all_lats), err_sum)
    };

    // Window 1: 32 fast clients alone (baseline)
    let (base_qps, base_lat, base_err) = run_fast_window(srv.addr, win_dur);
    let m_base = srv.metrics();

    // Window 2: 1 slow client reading 16 KiB/s on full `SELECT * FROM users` + 32 fast clients!
    let slow_stop = Arc::new(AtomicBool::new(false));
    let slow_stop_cl = slow_stop.clone();
    let slow_addr = srv.addr;
    let slow_handle = thread::spawn(move || {
        let mut sc = PgClient::connect(slow_addr, "postgres", None, "dovetail").unwrap();
        let res = sc.stream_query_throttled("SELECT * FROM users;", 16 * 1024, &slow_stop_cl);
        // Abruptly drop slow client when window ends
        drop(sc);
        res.unwrap_or((0, 0))
    });
    thread::sleep(Duration::from_millis(200)); // let slow scan fill server send buffer

    let (with_slow_qps, with_slow_lat, slow_err) = run_fast_window(srv.addr, win_dur);
    let m_during = srv.metrics();

    slow_stop.store(true, Ordering::Relaxed);
    let (slow_rows, slow_bytes) = slow_handle.join().unwrap_or((0, 0));
    thread::sleep(Duration::from_millis(250));
    let m_after = srv.metrics();

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    srv.stop();
    cleanup_db(&db_path);

    let p99_delta_pct = if base_lat.p99_us > 0.0 {
        ((with_slow_lat.p99_us - base_lat.p99_us) / base_lat.p99_us) * 100.0
    } else {
        0.0
    };
    let rss_growth_mib = mib(m_during.rss_bytes.saturating_sub(m_base.rss_bytes));

    ScenarioReport {
        id: 42,
        name: "Slow Client Backpressure".into(),
        category: "concurrency".into(),
        status: if base_err == 0 && slow_err == 0 && rss_growth_mib < 64.0 {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms,
        primary_metric: format!(
            "p99 {:+.1}% ({:.1}->{:.1}ms)",
            p99_delta_pct,
            base_lat.p99_us / 1000.0,
            with_slow_lat.p99_us / 1000.0
        ),
        p50_us: with_slow_lat.p50_us,
        p95_us: with_slow_lat.p95_us,
        p99_us: with_slow_lat.p99_us,
        server_rss_mib: mib(m_after.rss_bytes),
        server_peak_rss_mib: mib(m_during.peak_rss_bytes.max(m_after.peak_rss_bytes)),
        server_cpu_ms: (m_after.cpu_ms - cpu0).max(0.0),
        server_threads: m_after.threads,
        server_handles: m_after.handles_or_fds,
        details: format!(
            "fastQPS {:.0}->{:.0} | srvRSS {:.1}->{:.1}->post:{:.1}M (+{:.1}M) | slowRead={}r/{:.0}KiB",
            base_qps,
            with_slow_qps,
            mib(m_base.rss_bytes),
            mib(m_during.rss_bytes),
            mib(m_after.rss_bytes),
            rss_growth_mib,
            slow_rows,
            slow_bytes as f64 / 1024.0
        ),
    }
}

/// #43 — Large Result Streaming (large scan + large BLOB + Extended PortalSuspended 100/1K/10K chunks)
pub fn run_43_large_result_streaming(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_43_streaming.dtdb");
    cleanup_db(&db_path);
    let (n_rows, n_blobs) = match cfg.profile {
        Profile::Quick => (150_000i64, 500i64),
        Profile::Full | Profile::Soak => (1_000_000i64, 2_000i64),
    };
    seed_users_table(&db_path, n_rows);
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE blobs (id BIGINT PRIMARY KEY, data BLOB);").unwrap();
        let prep = conn.prepare("INSERT INTO blobs VALUES ($1, $2);").unwrap();
        let chunk = vec![0xABu8; 16 * 1024]; // 16 KiB per row
        conn.execute_sql("BEGIN;").unwrap();
        for i in 1..=n_blobs {
            conn.execute_prepared(&prep, &[dovetail_common::Value::Int64(i), dovetail_common::Value::Blob(chunk.clone())]).unwrap();
        }
        conn.execute_sql("COMMIT;").unwrap();
        db.checkpoint().unwrap();
    }

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #43");
    let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("connect #43");
    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;

    // 1. Full streaming scan — measure TTFR (time-to-first-row) and total throughput
    let t_scan = Instant::now();
    c.send_simple_query_noflush("SELECT * FROM users;").unwrap();
    c.flush().unwrap();
    let mut scan_rows = 0usize;
    let mut scan_bytes = 0usize;
    let mut ttfr_ms = 0.0f64;
    let mut scan_err = 0usize;
    loop {
        let (tag, body) = c.read_msg().unwrap().expect("eof scan");
        scan_bytes += 5 + body.len();
        match tag {
            b'D' => {
                if scan_rows == 0 {
                    ttfr_ms = t_scan.elapsed().as_secs_f64() * 1000.0;
                }
                scan_rows += 1;
            }
            b'E' => scan_err += 1,
            b'Z' => break,
            _ => {}
        }
    }
    let scan_ms = t_scan.elapsed().as_secs_f64() * 1000.0;
    let scan_mbps = mib(scan_bytes) / (scan_ms / 1000.0).max(1e-6);

    // 2. Large BLOB streaming (binary format)
    c.send_parse("blob_q", "SELECT id, data FROM blobs ORDER BY id ASC", &[]).unwrap();
    c.send_bind("", "blob_q", &[], &[], &[1]).unwrap();
    c.send_execute("", 0).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let t_blob = Instant::now();
    let mut blob_rows = 0usize;
    let mut blob_bytes = 0usize;
    loop {
        let (tag, body) = c.read_msg().unwrap().expect("eof blob");
        blob_bytes += 5 + body.len();
        match tag {
            b'D' => blob_rows += 1,
            b'E' => scan_err += 1,
            b'Z' => break,
            _ => {}
        }
    }
    let blob_mbps = mib(blob_bytes) / t_blob.elapsed().as_secs_f64().max(1e-6);

    // 3. Extended Query `PortalSuspended` chunked streaming (100, 1000, 10000)
    c.send_parse("p_chunk", "SELECT id, name FROM users WHERE id <= 25000 ORDER BY id ASC", &[]).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let _ = c.read_until_ready(true).unwrap();

    let mut portal_ok = true;
    for &chunk in &[100i32, 1000, 10000] {
        let pname = format!("pt_{}", chunk);
        c.send_bind(&pname, "p_chunk", &[], &[], &[0]).unwrap();
        c.send_sync().unwrap();
        c.flush().unwrap();
        let _ = c.read_until_ready(true).unwrap();

        let mut got = 0usize;
        let mut saw_cmd_complete = false;
        let mut saw_suspended = false;
        loop {
            c.send_execute(&pname, chunk).unwrap();
            c.send_sync().unwrap();
            c.flush().unwrap();
            let rep = c.read_until_ready(true).unwrap();
            if !rep.errors.is_empty() {
                portal_ok = false;
                break;
            }
            got += rep.rows.len();
            if rep.portal_suspended {
                saw_suspended = true;
                if !rep.command_tags.is_empty() {
                    // CommandComplete must NOT arrive while suspended!
                    portal_ok = false;
                }
            } else {
                saw_cmd_complete = !rep.command_tags.is_empty();
                break;
            }
        }
        c.send_close(b'P', &pname).unwrap();
        c.send_sync().unwrap();
        c.flush().unwrap();
        let _ = c.read_until_ready(true).unwrap();
        if got != 25_000 || !saw_suspended || !saw_cmd_complete {
            portal_ok = false;
        }
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    c.terminate();
    srv.stop();
    cleanup_db(&db_path);

    let ok = scan_err == 0 && scan_rows == n_rows as usize && blob_rows == n_blobs as usize && portal_ok;
    ScenarioReport {
        id: 43,
        name: "Large Result Streaming".into(),
        category: "concurrency".into(),
        status: if ok { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!("{:.0} MB/s (TTFR={:.1}ms)", scan_mbps, ttfr_ms),
        p50_us: ttfr_ms * 1000.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!(
            "rows={} ({:.1}M in {:.0}ms) | blobs={} ({:.0}MB/s) | portalSuspended(100/1K/10K)={}",
            scan_rows,
            mib(scan_bytes),
            scan_ms,
            blob_rows,
            blob_mbps,
            if portal_ok { "OK" } else { "FAIL" }
        ),
    }
}
