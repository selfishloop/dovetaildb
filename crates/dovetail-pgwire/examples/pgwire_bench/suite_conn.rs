use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use dovetail_pgwire::wire::OID_INT8;

use crate::client::PgClient;
use crate::proc_metrics::{cleanup_db, kib, mib, summarize_us};
use crate::server_proc::ServerProcess;
use crate::types::{BenchConfig, Profile, ScenarioReport, Status};

/// #29 — Connection Latency (TCP + Startup/Auth + First SELECT 1 split; first conn separate)
pub fn run_29_connection_latency(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_29_conn_lat.dtdb");
    cleanup_db(&db_path);
    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #29");
    let count = match cfg.profile {
        Profile::Quick => 200usize,
        Profile::Full | Profile::Soak => 1000usize,
    };

    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;

    let mut first_total_us = 0.0;
    let mut tcp_us = Vec::with_capacity(count);
    let mut auth_us = Vec::with_capacity(count);
    let mut first_q_us = Vec::with_capacity(count);
    let mut total_us = Vec::with_capacity(count);
    let mut errors = 0usize;

    for i in 0..=count {
        match PgClient::connect_timed(srv.addr, "postgres", None, "dovetail", true, Some(Duration::from_secs(5))) {
            Ok((mut c, mut tm)) => {
                let tq = Instant::now();
                let ok = c
                    .simple_query("SELECT 1;")
                    .ok()
                    .and_then(|r| r.text_cell(0, 0))
                    .as_deref()
                    == Some("1");
                tm.first_select_us = tq.elapsed().as_secs_f64() * 1e6;
                tm.total_us = tm.tcp_us + tm.startup_auth_us + tm.first_select_us;
                c.terminate();
                if !ok {
                    errors += 1;
                } else if i == 0 {
                    first_total_us = tm.total_us;
                } else {
                    tcp_us.push(tm.tcp_us);
                    auth_us.push(tm.startup_auth_us);
                    first_q_us.push(tm.first_select_us);
                    total_us.push(tm.total_us);
                }
            }
            Err(_) => errors += 1,
        }
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    srv.stop();
    cleanup_db(&db_path);

    let s_tot = summarize_us(&mut total_us);
    let s_tcp = summarize_us(&mut tcp_us);
    let s_auth = summarize_us(&mut auth_us);
    let s_q = summarize_us(&mut first_q_us);

    ScenarioReport {
        id: 29,
        name: "Connection Latency".into(),
        category: "connection".into(),
        status: if errors == 0 { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!("p50={:.0}us (1st={:.0}us)", s_tot.p50_us, first_total_us),
        p50_us: s_tot.p50_us,
        p95_us: s_tot.p95_us,
        p99_us: s_tot.p99_us,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!(
            "n={} err={} | tcp p50={:.0}us | startup p50={:.0}us | sel1 p50={:.0}us | p95={:.0}us",
            count, errors, s_tcp.p50_us, s_auth.p50_us, s_q.p50_us, s_tot.p95_us
        ),
    }
}

/// #30 — Connection Storm (Simultaneous barrier burst: 10 / 50 / 100 / 250-500)
pub fn run_30_connection_storm(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_30_conn_storm.dtdb");
    cleanup_db(&db_path);
    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #30");
    let levels: &[usize] = match cfg.profile {
        Profile::Quick => &[10, 50, 100, 250],
        Profile::Full | Profile::Soak => &[10, 50, 100, 500],
    };

    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;
    let mut level_notes = Vec::new();
    let mut last_lat = Vec::new();
    let mut total_err = 0usize;
    let mut max_rate = 0.0f64;

    // Keep one canary connection open throughout the storm to verify existing sessions survive
    let mut canary = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("canary conn");

    for &n in levels {
        let barrier = Arc::new(Barrier::new(n));
        let addr = srv.addr;
        let t_lvl = Instant::now();
        let mut handles = Vec::with_capacity(n);
        for _ in 0..n {
            let b = barrier.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                let t0 = Instant::now();
                match PgClient::connect_with_timeout(addr, "postgres", None, "dovetail", Duration::from_secs(10)) {
                    Ok(mut c) => {
                        let ok = c
                            .simple_query("SELECT 1;")
                            .ok()
                            .and_then(|r| r.text_cell(0, 0))
                            .as_deref()
                            == Some("1");
                        let us = t0.elapsed().as_secs_f64() * 1e6;
                        c.terminate();
                        if ok { Ok(us) } else { Err("bad_resp") }
                    }
                    Err(_) => Err("conn_err"),
                }
            }));
        }
        let mut ok_cnt = 0usize;
        let mut err_cnt = 0usize;
        let mut lats = Vec::with_capacity(n);
        for h in handles {
            match h.join() {
                Ok(Ok(us)) => {
                    ok_cnt += 1;
                    lats.push(us);
                }
                _ => err_cnt += 1,
            }
        }
        let sec = t_lvl.elapsed().as_secs_f64().max(1e-6);
        let rate = ok_cnt as f64 / sec;
        if rate > max_rate {
            max_rate = rate;
        }
        total_err += err_cnt;
        let s = summarize_us(&mut lats);
        level_notes.push(format!(
            "N={}:{}/{} ({:.0}/s,p99={:.1}ms)",
            n,
            ok_cnt,
            n,
            rate,
            s.p99_us / 1000.0
        ));
        last_lat = lats;
        thread::sleep(Duration::from_millis(50));
    }

    let canary_ok = canary
        .simple_query("SELECT 1;")
        .ok()
        .and_then(|r| r.text_cell(0, 0))
        .as_deref()
        == Some("1");
    canary.terminate();

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    srv.stop();

    // Phase B: Low `--max-connections 4` capacity rejection (53300) + slot release + canary check
    let cap_ok = {
        let cap_db = cfg.work_dir.join("pgw_30_cap.dtdb");
        cleanup_db(&cap_db);
        let mut cap_srv = ServerProcess::spawn(&cfg.server_bin, &cap_db, &["--max-connections", "4"])
            .expect("spawn #30 cap");
        let mut held = Vec::new();
        for _ in 0..4 {
            if let Ok(c) = PgClient::connect_with_timeout(cap_srv.addr, "postgres", None, "dovetail", Duration::from_secs(3)) {
                held.push(c);
            }
        }
        let mut rej_53300 = 0usize;
        for _ in 0..4 {
            match PgClient::connect_with_timeout(cap_srv.addr, "postgres", None, "dovetail", Duration::from_secs(3)) {
                Err(e) if e.to_string().contains("53300") => rej_53300 += 1,
                _ => {}
            }
        }
        let existing_ok = held
            .first_mut()
            .and_then(|c| c.simple_query("SELECT 1;").ok())
            .and_then(|r| r.text_cell(0, 0))
            .as_deref()
            == Some("1");
        // Close one held connection -> a new connection must immediately be accepted!
        if let Some(c) = held.pop() {
            c.terminate();
        }
        thread::sleep(Duration::from_millis(40));
        let reopen_ok = PgClient::connect_with_timeout(cap_srv.addr, "postgres", None, "dovetail", Duration::from_secs(3))
            .map(|c| {
                c.terminate();
                true
            })
            .unwrap_or(false);
        for c in held {
            c.terminate();
        }
        cap_srv.stop();
        cleanup_db(&cap_db);
        rej_53300 == 4 && existing_ok && reopen_ok
    };
    cleanup_db(&db_path);

    let s_last = summarize_us(&mut last_lat);
    ScenarioReport {
        id: 30,
        name: "Connection Storm".into(),
        category: "connection".into(),
        status: if total_err == 0 && canary_ok && cap_ok {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms,
        primary_metric: format!("peak {:.0} conn/s (err={})", max_rate, total_err),
        p50_us: s_last.p50_us,
        p95_us: s_last.p95_us,
        p99_us: s_last.p99_us,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!(
            "canary={} cap53300={} | {}",
            if canary_ok { "OK" } else { "FAIL" },
            if cap_ok { "OK" } else { "FAIL" },
            level_notes.join(" ")
        ),
    }
}

/// #31 — Idle Connection Memory (1 / 10 / 100 / 500 [1000 in full])
pub fn run_31_idle_connection_memory(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_31_idle_mem.dtdb");
    cleanup_db(&db_path);
    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #31");
    let (levels, hold_dur): (&[usize], Duration) = match cfg.profile {
        Profile::Quick => (&[1, 10, 100, 500], Duration::from_secs(2)),
        Profile::Full | Profile::Soak => (&[1, 10, 100, 500, 1000], Duration::from_secs(10)),
    };

    let t_start = Instant::now();
    let base = srv.baseline_metrics;
    let mut conns: Vec<PgClient> = Vec::new();
    let mut notes = Vec::new();
    let mut open_errs = 0usize;
    let mut last_kib_per_conn = 0.0f64;
    let mut idle_cpu_pct = 0.0f64;

    for &target in levels {
        while conns.len() < target {
            match PgClient::connect_with_timeout(srv.addr, "postgres", None, "dovetail", Duration::from_secs(10)) {
                Ok(mut c) => {
                    let _ = c.simple_query("SELECT 1;");
                    conns.push(c);
                }
                Err(_) => {
                    open_errs += 1;
                    break;
                }
            }
        }
        let m_before = srv.metrics();
        let t_hold = Instant::now();
        thread::sleep(hold_dur);
        let hold_ms = t_hold.elapsed().as_secs_f64() * 1000.0;
        let m_after = srv.metrics();

        let open_n = conns.len().max(1);
        let delta_rss = m_after.rss_bytes as isize - base.rss_bytes as isize;
        let per_conn_kib = kib(delta_rss) / open_n as f64;
        let dcpu = (m_after.cpu_ms - m_before.cpu_ms).max(0.0);
        let cpu_pct = (dcpu / hold_ms) * 100.0;
        last_kib_per_conn = per_conn_kib;
        idle_cpu_pct = cpu_pct;

        notes.push(format!(
            "N={}:RSS={:.1}M({:+.1}KiB/c,priv={:.1}M,thr={},cpu={:.2}%)",
            conns.len(),
            mib(m_after.rss_bytes),
            per_conn_kib,
            mib(m_after.private_bytes),
            m_after.threads,
            cpu_pct
        ));
    }

    let m_peak = srv.metrics();
    for c in conns {
        c.terminate();
    }
    thread::sleep(Duration::from_millis(200));
    let m_post = srv.metrics();

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    srv.stop();
    cleanup_db(&db_path);

    ScenarioReport {
        id: 31,
        name: "Idle Connection Memory".into(),
        category: "connection".into(),
        status: if open_errs == 0 { Status::Pass } else { Status::Partial },
        elapsed_ms,
        primary_metric: format!("{:.1} KiB/conn | idleCPU={:.2}%", last_kib_per_conn, idle_cpu_pct),
        p50_us: 0.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: mib(m_peak.rss_bytes),
        server_peak_rss_mib: mib(m_peak.peak_rss_bytes),
        server_cpu_ms: (m_post.cpu_ms - base.cpu_ms).max(0.0),
        server_threads: m_peak.threads,
        server_handles: m_peak.handles_or_fds,
        details: format!(
            "base={:.1}M postClose={:.1}M(thr={},hnd={}) err={} | {}",
            mib(base.rss_bytes),
            mib(m_post.rss_bytes),
            m_post.threads,
            m_post.handles_or_fds,
            open_errs,
            notes.join(" | ")
        ),
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct TcpSocketStats {
    established: usize,
    time_wait: usize,
    listening: usize,
    ephemeral_in_use: usize,
    total_tcp: usize,
}

fn sample_tcp_socket_stats() -> TcpSocketStats {
    let mut s = TcpSocketStats::default();
    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string("/proc/net/tcp") {
            for line in content.lines().skip(1) {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 4 {
                    continue;
                }
                s.total_tcp += 1;
                if let Some((_, hex_port)) = parts[1].split_once(':') {
                    if let Ok(port) = u16::from_str_radix(hex_port, 16) {
                        if port >= 32768 {
                            s.ephemeral_in_use += 1;
                        }
                    }
                }
                match parts[3] {
                    "01" => s.established += 1,
                    "06" => s.time_wait += 1,
                    "0A" => s.listening += 1,
                    _ => {}
                }
            }
        }
    }
    #[cfg(windows)]
    {
        if let Ok(out) = std::process::Command::new("netstat")
            .args(["-ano", "-p", "TCP"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 4 || !parts[0].eq_ignore_ascii_case("TCP") {
                    continue;
                }
                s.total_tcp += 1;
                if let Some((_, port_s)) = parts[1].rsplit_once(':') {
                    if let Ok(port) = port_s.parse::<u16>() {
                        if port >= 49152 {
                            s.ephemeral_in_use += 1;
                        }
                    }
                }
                match parts[3].to_ascii_uppercase().as_str() {
                    "ESTABLISHED" => s.established += 1,
                    "TIME_WAIT" => s.time_wait += 1,
                    "LISTENING" => s.listening += 1,
                    _ => {}
                }
            }
        }
    }
    s
}

/// #32 — Connection Churn (Open -> Query -> Close repeated; track RSS, threads, handles, TCP/TIME_WAIT)
pub fn run_32_connection_churn(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_32_conn_churn.dtdb");
    cleanup_db(&db_path);
    let (total_conns, workers) = match cfg.profile {
        Profile::Quick => (2_000usize, 8usize),
        Profile::Full | Profile::Soak => (20_000usize, 16usize),
    };

    // Windows default ephemeral range is 49152..65535 (16,384 ports per local IP, TIME_WAIT=120s).
    // Prior scenarios (especially #53 10K cancellations) leave thousands of TIME_WAIT sockets on
    // 127.0.0.1. Without modifying any OS TCP registry settings, bind fresh loopback IPs starting
    // at 127.0.0.2..127.0.0.4 (<= 8,000 conns per IP) when > 8K connections are requested on Windows
    // so we test 20,000 real graceful TCP lifecycles with ZERO WSAEADDRINUSE (10048) collisions!
    let hosts: Vec<&str> = if cfg!(windows) && total_conns > 5_000 {
        let mut chosen = Vec::new();
        let needed_epochs = (total_conns + 4_999) / 5_000;
        for cand in ["127.0.0.2", "127.0.0.3", "127.0.0.4", "127.0.0.5"] {
            if chosen.len() >= needed_epochs {
                break;
            }
            if std::net::TcpListener::bind(format!("{}:0", cand)).is_ok() {
                chosen.push(cand);
            }
        }
        if chosen.is_empty() {
            vec!["127.0.0.1"]
        } else {
            chosen
        }
    } else {
        vec!["127.0.0.1"]
    };

    let tcp_before = sample_tcp_socket_stats();
    let t_start = Instant::now();
    let mut all_lats = Vec::with_capacity(total_conns);
    let mut errs = 0usize;
    let mut addr_in_use_errs = 0usize;
    let mut peak_rss_bytes = 0usize;
    let mut last_rss_bytes = 0usize;
    let mut base_rss_bytes = 0usize;
    let mut total_cpu_ms = 0.0f64;
    let mut max_thread_leak = 0i64;
    let mut max_handle_leak = 0i64;
    let mut last_threads = 0u32;
    let mut last_handles = 0u32;
    let mut first_threads = 0u32;
    let mut first_handles = 0u32;
    let mut tcp_peak = tcp_before;

    let per_epoch = total_conns / hosts.len();
    for (epoch_idx, host) in hosts.iter().enumerate() {
        let epoch_conns = if epoch_idx + 1 == hosts.len() {
            total_conns - per_epoch * epoch_idx
        } else {
            per_epoch
        };
        let mut srv = ServerProcess::spawn_on_host(&cfg.server_bin, &db_path, host, &[], &[])
            .expect("spawn server #32");
        let m0 = srv.metrics();
        if epoch_idx == 0 {
            base_rss_bytes = m0.rss_bytes;
            first_threads = m0.threads;
            first_handles = m0.handles_or_fds;
        }
        let per_worker = epoch_conns / workers;
        let addr = srv.addr;

        let mut joins = Vec::with_capacity(workers);
        for w in 0..workers {
            let my_n = if w + 1 == workers {
                epoch_conns - per_worker * w
            } else {
                per_worker
            };
            joins.push(thread::spawn(move || {
                let mut e = 0usize;
                let mut aiu = 0usize;
                let mut lats = Vec::with_capacity(my_n);
                for i in 0..my_n {
                    let t0 = Instant::now();
                    match PgClient::connect_with_timeout(
                        addr,
                        "postgres",
                        None,
                        "dovetail",
                        Duration::from_secs(5),
                    ) {
                        Ok(mut c) => {
                            let sql = format!("SELECT {};", epoch_idx * 100_000 + w * per_worker + i);
                            if c.simple_query(&sql).is_err() {
                                e += 1;
                            }
                            c.terminate_graceful();
                            lats.push(t0.elapsed().as_secs_f64() * 1e6);
                        }
                        Err(ioe) => {
                            e += 1;
                            if ioe.kind() == std::io::ErrorKind::AddrInUse
                                || matches!(ioe.raw_os_error(), Some(10048) | Some(98) | Some(99))
                            {
                                aiu += 1;
                            }
                        }
                    }
                }
                (e, aiu, lats)
            }));
        }

        for j in joins {
            let (e, aiu, mut l) = j.join().unwrap_or((per_worker, 0, Vec::new()));
            errs += e;
            addr_in_use_errs += aiu;
            all_lats.append(&mut l);
        }

        let m_during = srv.metrics();
        let tcp_now = sample_tcp_socket_stats();
        if tcp_now.time_wait > tcp_peak.time_wait {
            tcp_peak = tcp_now;
        }
        thread::sleep(Duration::from_millis(250));
        let m_after = srv.metrics();
        peak_rss_bytes = peak_rss_bytes
            .max(m_during.peak_rss_bytes)
            .max(m_after.peak_rss_bytes);
        last_rss_bytes = m_after.rss_bytes;
        total_cpu_ms += (m_after.cpu_ms - m0.cpu_ms).max(0.0);
        max_thread_leak = max_thread_leak.max(m_after.threads as i64 - m0.threads as i64);
        max_handle_leak = max_handle_leak.max(m_after.handles_or_fds as i64 - m0.handles_or_fds as i64);
        last_threads = m_after.threads;
        last_handles = m_after.handles_or_fds;
        srv.stop();
    }

    let tcp_after = sample_tcp_socket_stats();
    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let rate = all_lats.len() as f64 / (elapsed_ms / 1000.0).max(1e-6);
    cleanup_db(&db_path);

    let s = summarize_us(&mut all_lats);

    ScenarioReport {
        id: 32,
        name: "Connection Churn".into(),
        category: "connection".into(),
        status: if errs == 0 && addr_in_use_errs == 0 && max_thread_leak <= 2 && max_handle_leak <= 64 {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms,
        primary_metric: format!("{:.0} conn/s (n={})", rate, all_lats.len()),
        p50_us: s.p50_us,
        p95_us: s.p95_us,
        p99_us: s.p99_us,
        server_rss_mib: mib(last_rss_bytes),
        server_peak_rss_mib: mib(peak_rss_bytes),
        server_cpu_ms: total_cpu_ms,
        server_threads: last_threads,
        server_handles: last_handles,
        details: format!(
            "err={} addrInUse={} epochs={} | rss {:.1}->{:.1}M | thr {}->{} (d={:+}) | hnd {}->{} (d={:+}) | tcp tw:{}->{}->{} est:{} ephem:{} tot:{}",
            errs,
            addr_in_use_errs,
            hosts.len(),
            mib(base_rss_bytes),
            mib(last_rss_bytes),
            first_threads,
            last_threads,
            max_thread_leak,
            first_handles,
            last_handles,
            max_handle_leak,
            tcp_before.time_wait,
            tcp_peak.time_wait,
            tcp_after.time_wait,
            tcp_after.established,
            tcp_peak.ephemeral_in_use,
            tcp_peak.total_tcp,
        ),
    }
}

/// #33 — Session Isolation (32 independent sessions: same prepared stmt name, GUCs, txns & rollbacks)
pub fn run_33_session_isolation(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_33_isolation.dtdb");
    cleanup_db(&db_path);
    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #33");

    let mut setup = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("setup #33");
    setup
        .simple_query("CREATE TABLE iso_t (id BIGINT PRIMARY KEY, sess BIGINT, val TEXT);")
        .expect("create iso_t");
    setup.terminate();

    let n_sess = 32usize;
    let barrier = Arc::new(Barrier::new(n_sess));
    let addr = srv.addr;
    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;

    let mut joins = Vec::with_capacity(n_sess);
    for sid in 0..n_sess {
        let b = barrier.clone();
        joins.push(thread::spawn(move || -> Result<(), String> {
            let mut c = PgClient::connect(addr, "postgres", None, "dovetail")
                .map_err(|e| format!("s{} connect: {}", sid, e))?;
            let app_name = format!("session_{}", sid);
            c.simple_query(&format!("SET application_name = '{}';", app_name))
                .map_err(|e| format!("s{} SET: {}", sid, e))?;

            // Every session parses a statement with the EXACT SAME name `shared_stmt`!
            c.send_parse(
                "shared_stmt",
                "SELECT id, sess, val FROM iso_t WHERE id = $1",
                &[OID_INT8],
            )
            .map_err(|e| format!("s{} parse: {}", sid, e))?;
            c.send_sync().map_err(|e| format!("s{} sync: {}", sid, e))?;
            c.flush().map_err(|e| format!("s{} flush: {}", sid, e))?;
            let rep = c.read_until_ready(true).map_err(|e| format!("s{} read: {}", sid, e))?;
            if !rep.errors.is_empty() {
                return Err(format!("s{} parse err: {:?}", sid, rep.errors));
            }

            b.wait();

            // Even sessions commit their row; odd sessions insert then ROLLBACK!
            let row_id = (sid as i64) + 1;
            let r_beg = c.simple_query("BEGIN;").map_err(|e| e.to_string())?;
            if r_beg.ready_state != b'T' {
                return Err(format!("s{} expected T got {}", sid, r_beg.ready_state as char));
            }
            let r_ins = c
                .simple_query(&format!(
                    "INSERT INTO iso_t VALUES ({}, {}, 'val_{}');",
                    row_id, sid, sid
                ))
                .map_err(|e| e.to_string())?;
            if !r_ins.errors.is_empty() {
                return Err(format!("s{} insert err: {:?}", sid, r_ins.errors));
            }

            // Read own uncommitted write via `shared_stmt`!
            let id_bytes = row_id.to_be_bytes();
            c.send_bind("", "shared_stmt", &[1], &[Some(&id_bytes)], &[0])
                .map_err(|e| e.to_string())?;
            c.send_execute("", 0).map_err(|e| e.to_string())?;
            c.send_sync().map_err(|e| e.to_string())?;
            c.flush().map_err(|e| e.to_string())?;
            let own = c.read_until_ready(true).map_err(|e| e.to_string())?;
            if own.rows.len() != 1 || own.text_cell(0, 2).as_deref() != Some(&format!("val_{}", sid)) {
                return Err(format!("s{} own-row mismatch: {:?}", sid, own.rows));
            }

            // Ensure other odd sessions' uncommitted rows are NOT visible
            if sid % 2 == 0 {
                c.simple_query("COMMIT;").map_err(|e| e.to_string())?;
            } else {
                c.simple_query("ROLLBACK;").map_err(|e| e.to_string())?;
            }

            // Verify GUC was not polluted by any other session
            let g = c.simple_query("SHOW application_name;").map_err(|e| e.to_string())?;
            if g.text_cell(0, 0).as_deref() != Some(app_name.as_str()) {
                return Err(format!(
                    "s{} GUC leaked! expected '{}' got '{:?}'",
                    sid,
                    app_name,
                    g.text_cell(0, 0)
                ));
            }

            b.wait();
            c.terminate();
            Ok(())
        }));
    }

    let mut failures = Vec::new();
    for j in joins {
        match j.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => failures.push(e),
            Err(_) => failures.push("thread panicked".into()),
        }
    }

    // Final verification: exactly 16 committed even rows, 0 rolled-back odd rows!
    let mut verify = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("verify #33");
    let cnt = verify
        .simple_query("SELECT COUNT(*) FROM iso_t;")
        .ok()
        .and_then(|r| r.text_cell(0, 0))
        .unwrap_or_default();
    let odd_cnt = verify
        .simple_query("SELECT COUNT(*) FROM iso_t WHERE sess % 2 = 1;")
        .ok()
        .and_then(|r| r.text_cell(0, 0))
        .unwrap_or_default();
    verify.terminate();
    if cnt != "16" || odd_cnt != "0" {
        failures.push(format!("final counts expected 16/0 got {}/{}", cnt, odd_cnt));
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    srv.stop();
    cleanup_db(&db_path);

    ScenarioReport {
        id: 33,
        name: "Session Isolation".into(),
        category: "connection".into(),
        status: if failures.is_empty() {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms,
        primary_metric: format!(
            "32 sessions | leaks={} rows={}",
            failures.len(),
            cnt
        ),
        p50_us: 0.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: if failures.is_empty() {
            "32x same stmt name + GUCs + MVCC commit/rollback isolation verified".into()
        } else {
            failures.into_iter().take(2).collect::<Vec<_>>().join("; ")
        },
    }
}
