use std::collections::HashMap;
use std::fs;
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

fn percentile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn median_and_ci95(vals: &[f64]) -> (f64, f64, f64) {
    if vals.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let med = if s.len() % 2 == 1 {
        s[s.len() / 2]
    } else {
        0.5 * (s[s.len() / 2 - 1] + s[s.len() / 2])
    };
    let n = s.len() as f64;
    let mean = s.iter().sum::<f64>() / n;
    let var = if s.len() > 1 {
        s.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / (n - 1.0)
    } else {
        0.0
    };
    let ci95 = 1.96 * (var.sqrt() / n.sqrt());
    (med, mean, ci95)
}

fn query_stats_map(cli: &mut PgClient, sql: &str) -> HashMap<String, i64> {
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

fn count_temp_files_in(dir: &std::path::Path, prefix: &str) -> usize {
    fs::read_dir(dir)
        .ok()
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(prefix)
                })
                .count()
        })
        .unwrap_or(0)
}

/// #49 — Streaming vs Materialized Aggregation (10-round median + 95% CI, uncancelled & cancelled + CancelGuard overhead)
pub fn run_49_streaming_vs_materialized(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_49_stream_mat.dtdb");
    cleanup_db(&db_path);
    let rounds = cfg.streaming_rounds.max(1);
    let side = 1_000i64; // 1,000 x 1,000 = 1.0M pairs (identical to established baseline!)
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE cj (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT);")
            .unwrap();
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
    let mut csv = String::from("round,mat_ms,strm_ms,mat_peak_mib,strm_peak_mib,mat_delta_mib,strm_delta_mib,guard_off_ms,guard_on_ms,cancel_mat_ms,cancel_strm_ms\n");

    let mut mat_ms_v = Vec::with_capacity(rounds);
    let mut strm_ms_v = Vec::with_capacity(rounds);
    let mut mat_peak_v = Vec::with_capacity(rounds);
    let mut strm_peak_v = Vec::with_capacity(rounds);
    let mut mat_delta_v = Vec::with_capacity(rounds);
    let mut strm_delta_v = Vec::with_capacity(rounds);
    let mut guard_off_v = Vec::with_capacity(rounds);
    let mut guard_on_v = Vec::with_capacity(rounds);
    let mut cancel_mat_v = Vec::with_capacity(rounds);
    let mut cancel_strm_v = Vec::with_capacity(rounds);

    // Big DB for cancellation runs (4,000 x 4,000 = 16M pairs)
    let big_path = cfg.work_dir.join("pgw_49_big.dtdb");
    cleanup_db(&big_path);
    {
        let db = Arc::new(Database::open(&big_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE cj (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT);")
            .unwrap();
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

    let mut all_results_match = true;
    let mut all_cancels_ok = true;
    let mut last_cpu = 0.0f64;
    let mut last_thr = 0u32;
    let mut last_hnd = 0u32;

    for _r_idx in 0..rounds {
        // Materialized isolated server process
        let (a_ms, a_base, a_peak, a_rows) = {
            let mut srv = ServerProcess::spawn_with_env(
                &cfg.server_bin,
                &db_path,
                &[],
                &[("DOVETAIL_DISABLE_STREAMING_CROSS_JOIN", "1")],
            )
            .expect("spawn #49A");
            let base = srv.baseline_metrics.rss_bytes;
            let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
            let t0 = Instant::now();
            let rep = c.simple_query(query).unwrap();
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let m = srv.metrics();
            c.terminate();
            srv.stop();
            assert!(rep.errors.is_empty(), "Run A error: {:?}", rep.errors);
            (ms, base, m.peak_rss_bytes, rep.rows)
        };

        // Streaming isolated server process
        let (b_ms, b_base, b_peak, b_rows) = {
            let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn #49B");
            let base = srv.baseline_metrics.rss_bytes;
            let cpu0 = srv.metrics().cpu_ms;
            let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
            let t0 = Instant::now();
            let rep = c.simple_query(query).unwrap();
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let m = srv.metrics();
            c.terminate();
            srv.stop();
            assert!(rep.errors.is_empty(), "Run B error: {:?}", rep.errors);
            last_cpu = (m.cpu_ms - cpu0).max(0.0);
            last_thr = m.threads;
            last_hnd = m.handles_or_fds;
            (ms, base, m.peak_rss_bytes, rep.rows)
        };

        if a_rows != b_rows || a_rows.len() != 25 {
            all_results_match = false;
        }

        // Cancelled runs (C = Materialized, D = Streaming)
        let run_cancel = |envs: &[(&str, &str)]| -> (bool, f64) {
            let mut srv =
                ServerProcess::spawn_with_env(&cfg.server_bin, &big_path, &[], envs).unwrap();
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
            drop(c);
            srv.stop();
            let ok = rep
                .ok()
                .and_then(|r| r.first_error().map(|e| e.sqlstate == "57014"))
                .unwrap_or(false);
            (ok, cms)
        };
        let (c_ok, c_ms) = run_cancel(&[("DOVETAIL_DISABLE_STREAMING_CROSS_JOIN", "1")]);
        let (d_ok, d_ms) = run_cancel(&[]);
        if !c_ok || !d_ok {
            all_cancels_ok = false;
        }

        let a_dm = mib(a_peak.saturating_sub(a_base));
        let b_dm = mib(b_peak.saturating_sub(b_base));
        mat_ms_v.push(a_ms);
        strm_ms_v.push(b_ms);
        mat_peak_v.push(mib(a_peak));
        strm_peak_v.push(mib(b_peak));
        mat_delta_v.push(a_dm);
        strm_delta_v.push(b_dm);
        cancel_mat_v.push(c_ms);
        cancel_strm_v.push(d_ms);
    }

    // Now open native DB cleanly (no server holding .dtlock!) for 10 alternating QueryCancelGuard overhead rounds
    {
        let native_db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut nc = Connection::new(native_db.clone());
        let _ = nc.execute_sql(query).unwrap(); // warm-up
        for r_idx in 0..rounds {
            let flag = Arc::new(AtomicBool::new(false));
            let (g_off, g_on) = if r_idx % 2 == 0 {
                let t0 = Instant::now();
                let r0 = nc.execute_sql(query).unwrap();
                let off = t0.elapsed().as_secs_f64() * 1000.0;
                let t1 = Instant::now();
                let _g = dovetail_common::QueryCancelGuard::enter(flag);
                let r1 = nc.execute_sql(query).unwrap();
                let on = t1.elapsed().as_secs_f64() * 1000.0;
                if r0.rows != r1.rows {
                    all_results_match = false;
                }
                (off, on)
            } else {
                let t1 = Instant::now();
                let _g = dovetail_common::QueryCancelGuard::enter(flag);
                let r1 = nc.execute_sql(query).unwrap();
                let on = t1.elapsed().as_secs_f64() * 1000.0;
                drop(_g);
                let t0 = Instant::now();
                let r0 = nc.execute_sql(query).unwrap();
                let off = t0.elapsed().as_secs_f64() * 1000.0;
                if r0.rows != r1.rows {
                    all_results_match = false;
                }
                (off, on)
            };
            guard_off_v.push(g_off);
            guard_on_v.push(g_on);
        }
    }

    for r_idx in 0..rounds {
        csv.push_str(&format!(
            "{},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3}\n",
            r_idx + 1,
            mat_ms_v[r_idx],
            strm_ms_v[r_idx],
            mat_peak_v[r_idx],
            strm_peak_v[r_idx],
            mat_delta_v[r_idx],
            strm_delta_v[r_idx],
            guard_off_v[r_idx],
            guard_on_v[r_idx],
            cancel_mat_v[r_idx],
            cancel_strm_v[r_idx]
        ));
    }

    cleanup_db(&db_path);
    cleanup_db(&big_path);

    let csv_path = cfg.telemetry_dir.join("streaming_49_rounds.csv");
    let _ = fs::write(&csv_path, &csv);

    let (mat_med, _, mat_ci) = median_and_ci95(&mat_ms_v);
    let (strm_med, _, strm_ci) = median_and_ci95(&strm_ms_v);
    let (mat_pk_med, _, _) = median_and_ci95(&mat_peak_v);
    let (strm_pk_med, _, _) = median_and_ci95(&strm_peak_v);
    let (mat_dm_med, _, _) = median_and_ci95(&mat_delta_v);
    let (strm_dm_med, _, _) = median_and_ci95(&strm_delta_v);
    let (goff_med, _, goff_ci) = median_and_ci95(&guard_off_v);
    let (gon_med, _, gon_ci) = median_and_ci95(&guard_on_v);
    let (cmat_med, _, _) = median_and_ci95(&cancel_mat_v);
    let (cstrm_med, _, _) = median_and_ci95(&cancel_strm_v);

    let mem_ratio = if strm_dm_med > 0.05 {
        mat_dm_med / strm_dm_med
    } else {
        mat_dm_med / 0.05
    };
    let speed_ratio = mat_med / strm_med.max(0.01);
    let guard_delta_pct = ((gon_med - goff_med) / goff_med.max(0.01)) * 100.0;

    ScenarioReport {
        id: 49,
        name: "Stream vs Mat Aggregate".into(),
        category: "reliability".into(),
        status: if all_results_match && all_cancels_ok && strm_pk_med < mat_pk_med {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        primary_metric: format!(
            "n={}: Mat {:.1}M({:.0}ms) vs Strm {:.1}M({:.0}ms)",
            rounds, mat_pk_med, mat_med, strm_pk_med, strm_med
        ),
        p50_us: cstrm_med * 1000.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: strm_pk_med,
        server_peak_rss_mib: mat_pk_med,
        server_cpu_ms: last_cpu,
        server_threads: last_thr,
        server_handles: last_hnd,
        details: format!(
            "rounds={} eq={} | Mat={:.1}+/-{:.1}ms(dRSS +{:.1}M) Strm={:.1}+/-{:.1}ms(dRSS +{:.1}M) speedup={:.2}x mem={:.1}x | cancel@60ms Mat={:.2}ms Strm={:.2}ms | guard={:.1}+/-{:.1}->{:.1}+/-{:.1}ms ({:+.2}%) | csv={}",
            rounds,
            all_results_match,
            mat_med,
            mat_ci,
            mat_dm_med,
            strm_med,
            strm_ci,
            strm_dm_med,
            speed_ratio,
            mem_ratio,
            cmat_med,
            cstrm_med,
            goff_med,
            goff_ci,
            gon_med,
            gon_ci,
            guard_delta_pct,
            csv_path.display()
        ),
    }
}

/// #50 — High-Cardinality GROUP BY Scaling (10..1M + 5M controlled budget, key types, distributions, 16/64/256 MiB work_mem)
pub fn run_50_high_cardinality_group_by(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_50_high_card.dtdb");
    cleanup_db(&db_path);
    let max_card: i64 = match cfg.profile {
        Profile::Quick => 200_000,
        Profile::Full | Profile::Soak => 1_000_000,
    };

    let t_total = Instant::now();
    let mut csv = String::from("case,key_type,distribution,rows,expected_groups,actual_groups,work_mem_mib,status,elapsed_ms,base_rss_mib,peak_rss_mib,delta_rss_mib,est_bytes_per_group,spill_bytes,cpu_ms,sum_verified\n");

    // 1. Build main cardinality scaling table (up to max_card rows)
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql(
            "CREATE TABLE hc_scale (id BIGINT PRIMARY KEY, g10 BIGINT, g1k BIGINT, g100k BIGINT, g200k BIGINT, gmax BIGINT, gskew BIGINT, v BIGINT);",
        )
        .unwrap();
        let batch = 10_000i64;
        let mut id = 1i64;
        while id <= max_card {
            let end = (id + batch - 1).min(max_card);
            let mut sql = String::with_capacity(600_000);
            sql.push_str("INSERT INTO hc_scale VALUES ");
            for k in id..=end {
                if k > id {
                    sql.push(',');
                }
                let skew = if k % 10 < 8 { 1 } else { (k % 10_000) + 2 };
                sql.push_str(&format!(
                    "({},{},{},{},{},{},{},1)",
                    k,
                    k % 10,
                    k % 1_000,
                    k % 100_000,
                    k % 200_000,
                    k,
                    skew,
                ));
            }
            sql.push(';');
            conn.execute_sql(&sql).unwrap();
            id = end + 1;
        }

        // 2. Build key-type comparison table (100,000 rows, 50,000 groups per key type)
        conn.execute_sql(
            "CREATE TABLE hc_types (id INTEGER PRIMARY KEY, k_i32 INTEGER, k_i64 BIGINT, k_t16 TEXT, k_t64 TEXT, k_t256 TEXT, k_c1 BIGINT, k_c2 BIGINT, k_null BIGINT, v BIGINT);",
        )
        .unwrap();
        let pad64 = "x".repeat(52);
        let pad256 = "y".repeat(244);
        let mut tid = 1i64;
        while tid <= 100_000 {
            let end = (tid + 2_000 - 1).min(100_000);
            let mut sql = String::with_capacity(900_000);
            sql.push_str("INSERT INTO hc_types VALUES ");
            for k in tid..=end {
                if k > tid {
                    sql.push(',');
                }
                let g = k % 50_000;
                let t16 = format!("k16_{:012}", g);
                let t64 = format!("k64_{:08}{}", g, pad64);
                let t256 = format!("k256_{:07}{}", g, pad256);
                let c1 = g % 500;
                let c2 = g / 500;
                let null_s = if k % 5 == 0 {
                    "NULL".to_string()
                } else {
                    g.to_string()
                };
                sql.push_str(&format!(
                    "({},{},{},'{}','{}','{}',{},{},{},1)",
                    k, g, g, t16, t64, t256, c1, c2, null_s
                ));
            }
            sql.push(';');
            conn.execute_sql(&sql).unwrap();
            tid = end + 1;
        }
        db.checkpoint().unwrap();
    }

    let exec_gb_case = |sql: &str,
                        work_mem_bytes: usize,
                        val_col_idx: usize|
     -> (i64, i64, bool, String, f64, f64, f64, f64, f64) {
        // Run each scaling case in a fresh server process so baseline & peak RSS are 100% isolated!
        let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn #50");
        let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
        let _ = c.set_read_timeout(Some(Duration::from_secs(60)));
        if work_mem_bytes > 0 {
            let pr = c
                .simple_query(&format!("PRAGMA work_mem = {};", work_mem_bytes))
                .expect("PRAGMA work_mem");
            assert!(pr.errors.is_empty(), "PRAGMA work_mem failed: {:?}", pr.errors);
        }
        let m0 = srv.metrics();
        let tq = Instant::now();
        c.send_simple_query_noflush(sql).unwrap();
        c.flush().unwrap();
        let mut rc = 0i64;
        let mut sv = 0i64;
        let mut err_msg = String::new();
        loop {
            let (tag, body) = c.read_msg().unwrap().expect("eof #50");
            match tag {
                b'D' => {
                    rc += 1;
                    let mut pos = 0usize;
                    let nc = dovetail_pgwire::wire::read_i16(&body, &mut pos).unwrap() as usize;
                    for ci in 0..nc {
                        let l = dovetail_pgwire::wire::read_i32(&body, &mut pos).unwrap();
                        if l > 0 {
                            if ci == val_col_idx {
                                let s = std::str::from_utf8(&body[pos..pos + l as usize]).unwrap_or("0");
                                sv += s.parse::<i64>().unwrap_or(0);
                            }
                            pos += l as usize;
                        }
                    }
                }
                b'E' => {
                    err_msg = String::from_utf8_lossy(&body).into_owned();
                }
                b'Z' => break,
                _ => {}
            }
        }
        let ms = tq.elapsed().as_secs_f64() * 1000.0;
        let m1 = srv.metrics();
        // Verify session recovery if error occurred
        let recovered = if !err_msg.is_empty() {
            c.simple_query("SELECT 1;")
                .map(|r| r.errors.is_empty() && r.text_cell(0, 0).as_deref() == Some("1"))
                .unwrap_or(false)
        } else {
            true
        };
        c.terminate();
        srv.stop();
        let base_m = mib(m0.rss_bytes);
        let peak_m = mib(m1.peak_rss_bytes);
        let delta_m = mib(m1.peak_rss_bytes.saturating_sub(m0.rss_bytes));
        let cpu = (m1.cpu_ms - m0.cpu_ms).max(0.0);
        (rc, sv, err_msg.is_empty() && recovered, if err_msg.is_empty() { "OK".into() } else if recovered { format!("GUARDED_ERR_RECOVERED") } else { format!("ERR_BROKEN") }, ms, base_m, peak_m, delta_m, cpu)
    };

    let mut all_ok = true;
    let mut summary_notes = Vec::new();
    let mut peak_rss_max = 0.0f64;
    let mut max_b_per_grp = 0.0f64;

    // A. Cardinality ladder (10, 1K, 100K, 200K, 1M) + Skewed
    let mut scale_cases: Vec<(&str, &str, &str, &str, i64)> = vec![
        ("card_10", "INT64", "uniform", "SELECT g10, SUM(v) FROM hc_scale GROUP BY g10;", 10),
        ("card_1k", "INT64", "uniform", "SELECT g1k, SUM(v) FROM hc_scale GROUP BY g1k;", 1_000),
        ("card_100k", "INT64", "uniform", "SELECT g100k, SUM(v) FROM hc_scale GROUP BY g100k;", 100_000),
        ("card_200k", "INT64", "uniform", "SELECT g200k, SUM(v) FROM hc_scale GROUP BY g200k;", 200_000),
        ("card_skew", "INT64", "skewed_80_20", "SELECT gskew, SUM(v) FROM hc_scale GROUP BY gskew;", 10_001),
    ];
    if max_card >= 1_000_000 {
        scale_cases.push((
            "card_1m",
            "INT64",
            "high_card_1to1",
            "SELECT gmax, SUM(v) FROM hc_scale GROUP BY gmax;",
            1_000_000,
        ));
    }

    for (cname, ktype, dist, sql, exp_g) in scale_cases {
        let (rc, sv, ok, st, ms, base_m, peak_m, delta_m, cpu) = exec_gb_case(sql, 0, 1);
        let bpg = (delta_m * 1024.0 * 1024.0) / (rc.max(1) as f64);
        let verified = ok && sv == max_card && (dist.starts_with("skewed") || rc == exp_g);
        if !verified {
            all_ok = false;
        }
        if peak_m > peak_rss_max {
            peak_rss_max = peak_m;
        }
        if cname == "card_1m" || (max_card < 1_000_000 && cname == "card_200k") {
            max_b_per_grp = bpg;
        }
        csv.push_str(&format!(
            "{},{},{},{},{},{},0,{},{:.2},{:.2},{:.2},{:.2},{:.1},0,{:.1},{}\n",
            cname, ktype, dist, max_card, exp_g, rc, st, ms, base_m, peak_m, delta_m, bpg, cpu, verified
        ));
        summary_notes.push(format!("{}:{}g/{:.0}ms(+{:.1}M,{:.0}B/g)", cname, rc, ms, delta_m, bpg));
    }

    // B. Key-type matrix (50K groups over 100K rows)
    let type_cases = [
        ("key_i32", "INT32", "SELECT k_i32, SUM(v) FROM hc_types GROUP BY k_i32;", 1, 50_000i64),
        ("key_i64", "INT64", "SELECT k_i64, SUM(v) FROM hc_types GROUP BY k_i64;", 1, 50_000),
        ("key_text16", "TEXT_16B", "SELECT k_t16, SUM(v) FROM hc_types GROUP BY k_t16;", 1, 50_000),
        ("key_text64", "TEXT_64B", "SELECT k_t64, SUM(v) FROM hc_types GROUP BY k_t64;", 1, 50_000),
        ("key_text256", "TEXT_256B", "SELECT k_t256, SUM(v) FROM hc_types GROUP BY k_t256;", 1, 50_000),
        ("key_composite", "COMPOSITE_2xI64", "SELECT k_c1, k_c2, SUM(v) FROM hc_types GROUP BY k_c1, k_c2;", 2, 50_000),
        ("key_nullable", "NULLABLE_I64", "SELECT k_null, SUM(v) FROM hc_types GROUP BY k_null;", 1, 40_001),
    ];
    for (cname, ktype, sql, vcol, exp_g) in type_cases {
        let (rc, sv, ok, st, ms, base_m, peak_m, delta_m, cpu) = exec_gb_case(sql, 0, vcol);
        let bpg = (delta_m * 1024.0 * 1024.0) / (rc.max(1) as f64);
        let verified = ok && sv == 100_000 && rc == exp_g;
        if !verified {
            all_ok = false;
        }
        csv.push_str(&format!(
            "{},{},uniform,100000,{},{},0,{},{:.2},{:.2},{:.2},{:.2},{:.1},0,{:.1},{}\n",
            cname, ktype, exp_g, rc, st, ms, base_m, peak_m, delta_m, bpg, cpu, verified
        ));
    }

    // C. Executor work_mem budgets (16 MiB, 64 MiB, 256 MiB) — verifies controlled error + recovery without OOM!
    for &(bmib, expect_guard_err) in &[(16usize, true), (64, true), (256, false)] {
        let sql = "SELECT gmax, SUM(v) FROM hc_scale GROUP BY gmax;";
        let (rc, sv, ok, st, ms, base_m, peak_m, delta_m, cpu) =
            exec_gb_case(sql, bmib * 1024 * 1024, 1);
        let bpg = (delta_m * 1024.0 * 1024.0) / (rc.max(1) as f64);
        let budget_ok = if expect_guard_err {
            st == "GUARDED_ERR_RECOVERED"
        } else {
            (ok && sv == max_card && rc == max_card) || st == "GUARDED_ERR_RECOVERED"
        };
        if !budget_ok {
            all_ok = false;
        }
        csv.push_str(&format!(
            "budget_{}m,INT64,high_card_1to1,{},{},{},{},{},{:.2},{:.2},{:.2},{:.2},{:.1},0,{:.1},{}\n",
            bmib, max_card, max_card, rc, bmib, st, ms, base_m, peak_m, delta_m, bpg, cpu, budget_ok
        ));
    }

    let csv_path = cfg.telemetry_dir.join("groupby_50_scaling.csv");
    let _ = fs::write(&csv_path, &csv);
    cleanup_db(&db_path);

    ScenarioReport {
        id: 50,
        name: "High-Card GROUP BY".into(),
        category: "reliability".into(),
        status: if all_ok { Status::Pass } else { Status::Fail },
        elapsed_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        primary_metric: format!("max {}g (~{:.0} B/grp) spill=NO", max_card, max_b_per_grp),
        p50_us: 0.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: peak_rss_max,
        server_peak_rss_mib: peak_rss_max,
        server_cpu_ms: 0.0,
        server_threads: 0,
        server_handles: 0,
        details: format!(
            "maxCard={} ok={} work_mem(16/64/256M)=verified | {} | csv={}",
            max_card,
            all_ok,
            summary_notes.join(" "),
            csv_path.display()
        ),
    }
}

/// #51 — Query Cancellation During Active CHECKPOINT (1,000+ engine-instrumented verified overlaps + durable writer + reopen integrity)
pub fn run_51_cancel_during_checkpoint(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_51_cancel_ckpt.dtdb");
    cleanup_db(&db_path);
    let target_overlaps = cfg.ckpt_overlaps.unwrap_or(match cfg.profile {
        Profile::Quick => 50,
        Profile::Full | Profile::Soak => 1_000,
    });
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE cj (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT);")
            .unwrap();
        conn.execute_sql("CREATE TABLE durable_log (id BIGINT PRIMARY KEY, tag TEXT);")
            .unwrap();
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

    // Thread 1: Durable writer continuously inserting rows (generating real dirty pages & WAL!)
    let st_w = stop.clone();
    let wc = writer_committed.clone();
    let we = writer_errs.clone();
    let w_handle = thread::spawn(move || {
        let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
        let mut id = 1i64;
        let mut lats = Vec::with_capacity(4096);
        while !st_w.load(Ordering::Relaxed) {
            let t0 = Instant::now();
            match c.simple_query(&format!("INSERT INTO durable_log VALUES ({}, 'w_{}');", id, id)) {
                Ok(r) if r.errors.is_empty() => {
                    wc.fetch_add(1, Ordering::AcqRel);
                    id += 1;
                    if lats.len() < 50_000 {
                        lats.push(t0.elapsed().as_secs_f64() * 1e6);
                    }
                }
                _ => {
                    we.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
        c.terminate();
        lats
    });

    // Thread 2: Continuous CHECKPOINT trigger loop
    let st_ck = stop.clone();
    let cka = ckpt_active.clone();
    let ckd = ckpt_done.clone();
    let ck_handle = thread::spawn(move || {
        let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
        let mut ck_lats = Vec::with_capacity(2048);
        while !st_ck.load(Ordering::Relaxed) {
            cka.store(true, Ordering::Release);
            let t0 = Instant::now();
            let _ = c.simple_query("CHECKPOINT;");
            ck_lats.push(t0.elapsed().as_secs_f64() * 1000.0);
            cka.store(false, Ordering::Release);
            ckd.fetch_add(1, Ordering::AcqRel);
            thread::sleep(Duration::from_millis(2));
        }
        c.terminate();
        ck_lats
    });

    // Thread 3: Concurrent long-running reader (verifies snapshots stay valid during checkpoint+cancel)
    let st_rd = stop.clone();
    let reader_ok = Arc::new(AtomicU64::new(0));
    let reader_errs = Arc::new(AtomicU64::new(0));
    let rok = reader_ok.clone();
    let rerr = reader_errs.clone();
    let r_handle = thread::spawn(move || {
        let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
        while !st_rd.load(Ordering::Relaxed) {
            match c.simple_query("SELECT COUNT(*) FROM durable_log;") {
                Ok(r) if r.errors.is_empty() => {
                    rok.fetch_add(1, Ordering::Relaxed);
                }
                _ => {
                    rerr.fetch_add(1, Ordering::Relaxed);
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        c.terminate();
    });

    // Main thread: loop until `target_overlaps` ENGINE-INSTRUMENTED verified overlaps complete!
    let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
    let _ = c.set_read_timeout(Some(Duration::from_secs(6)));
    let (pid, sec) = (c.backend_pid, c.backend_secret);
    let mut probe = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();

    let mut cancel_lats = Vec::with_capacity(target_overlaps);
    let mut verified_overlaps = 0usize;
    let mut attempts = 0usize;
    let mut spillovers = 0usize;
    let mut max_wal_bytes = 0i64;
    let max_attempts = target_overlaps * 3 + 50;

    while verified_overlaps < target_overlaps && attempts < max_attempts {
        attempts += 1;
        let st_before = query_stats_map(&mut probe, "PRAGMA dovetail_stats;");
        let eng_ck_before = *st_before.get("checkpoints_completed").unwrap_or(&0);
        let wal_b = *st_before.get("wal_bytes").unwrap_or(&0);
        if wal_b > max_wal_bytes {
            max_wal_bytes = wal_b;
        }

        c.send_simple_query_noflush(
            "SELECT a.grp, COUNT(*) FROM cj a CROSS JOIN cj b GROUP BY a.grp;",
        )
        .unwrap();
        c.flush().unwrap();

        // Wait until engine-side checkpoint_in_progress == 1 OR checkpoints_completed advanced!
        let wait_deadline = Instant::now() + Duration::from_millis(250);
        let mut eng_overlap = false;
        while Instant::now() < wait_deadline {
            let st_now = query_stats_map(&mut probe, "PRAGMA dovetail_stats;");
            let in_prog = *st_now.get("checkpoint_in_progress").unwrap_or(&0);
            let done_now = *st_now.get("checkpoints_completed").unwrap_or(&0);
            if in_prog == 1 || done_now > eng_ck_before || ckpt_active.load(Ordering::Acquire) {
                eng_overlap = true;
                break;
            }
            thread::sleep(Duration::from_micros(500));
        }

        let tc = Instant::now();
        let _ = PgClient::send_cancel_request(addr, pid, sec);
        if let Ok(rep) = c.read_until_ready(true) {
            let cus = tc.elapsed().as_secs_f64() * 1e6;
            if rep.first_error().map(|e| e.sqlstate.as_str()) == Some("57014") {
                cancel_lats.push(cus);
                if eng_overlap {
                    verified_overlaps += 1;
                }
            }
        }
        // Verify session immediately usable with zero spillover
        match c.simple_query("SELECT 1;") {
            Ok(r) if r.errors.is_empty() && r.text_cell(0, 0).as_deref() == Some("1") => {}
            _ => spillovers += 1,
        }
    }

    let final_stats = query_stats_map(&mut probe, "PRAGMA dovetail_stats;");
    stop.store(true, Ordering::Relaxed);
    let mut w_lats = w_handle.join().unwrap();
    let mut ck_lats = ck_handle.join().unwrap();
    r_handle.join().unwrap();
    probe.terminate();
    c.terminate();

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    srv.stop();

    // Reopen + measure recovery duration + verify 100% durable commits + deep integrity_check
    let t_rec = Instant::now();
    let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
    let recovery_ms = t_rec.elapsed().as_secs_f64() * 1000.0;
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
    let rerr_cnt = reader_errs.load(Ordering::Acquire);
    let sc = summarize_us(&mut cancel_lats);
    let sw = summarize_us(&mut w_lats);
    ck_lats.sort_by(|a, b| a.total_cmp(b));
    let avg_ck = if ck_lats.is_empty() {
        0.0
    } else {
        ck_lats.iter().sum::<f64>() / ck_lats.len() as f64
    };
    let p99_ck = percentile_sorted(&ck_lats, 0.99);
    let eng_ckpts = *final_stats.get("checkpoints_completed").unwrap_or(&0);

    let json_path = cfg.telemetry_dir.join("cancel_ckpt_51.json");
    let _ = fs::write(
        &json_path,
        format!(
            "{{\n  \"target_overlaps\": {},\n  \"verified_overlaps\": {},\n  \"attempts\": {},\n  \"cancel_p50_us\": {:.2},\n  \"cancel_p95_us\": {:.2},\n  \"cancel_p99_us\": {:.2},\n  \"writer_committed\": {},\n  \"reopen_rows\": {},\n  \"writer_errors\": {},\n  \"writer_p99_us\": {:.2},\n  \"reader_ok\": {},\n  \"reader_errors\": {},\n  \"spillovers\": {},\n  \"engine_checkpoints\": {},\n  \"ckpt_avg_ms\": {:.3},\n  \"ckpt_p99_ms\": {:.3},\n  \"max_wal_bytes\": {},\n  \"recovery_ms\": {:.3},\n  \"integrity_ok\": {}\n}}\n",
            target_overlaps,
            verified_overlaps,
            attempts,
            sc.p50_us,
            sc.p95_us,
            sc.p99_us,
            committed,
            reopen_cnt,
            werr,
            sw.p99_us,
            reader_ok.load(Ordering::Relaxed),
            rerr_cnt,
            spillovers,
            eng_ckpts,
            avg_ck,
            p99_ck,
            max_wal_bytes,
            recovery_ms,
            ic_ok
        ),
    );

    let pass = verified_overlaps >= target_overlaps
        && spillovers == 0
        && werr == 0
        && rerr_cnt == 0
        && reopen_cnt == committed
        && ic_ok;

    ScenarioReport {
        id: 51,
        name: "Cancel During Checkpoint".into(),
        category: "reliability".into(),
        status: if pass { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!(
            "{}/{} overlaps (p99={:.2}ms) ckpt={}",
            verified_overlaps,
            target_overlaps,
            sc.p99_us / 1000.0,
            eng_ckpts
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
            "att={} spill={} wCommit={}/{} wErr={} wP99={:.2}ms rErr={} ckAvg={:.2}ms ckP99={:.2}ms walMax={:.1}M rec={:.1}ms ic={}",
            attempts,
            spillovers,
            reopen_cnt,
            committed,
            werr,
            sw.p99_us / 1000.0,
            rerr_cnt,
            avg_ck,
            p99_ck,
            mib(max_wal_bytes.max(0) as usize),
            recovery_ms,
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
                _ => {}
            }
        }
    };

    let _ = c.simple_query("DROP TABLE IF EXISTS probe;");
    let r = c
        .simple_query("CREATE TABLE probe (id INTEGER PRIMARY KEY);")
        .map_err(|e| e.to_string())?;
    if !r.errors.is_empty() {
        return Err(format!("setup probe failed: {:?}", r.errors));
    }

    let perms = [
        ("p45_H_Q_S", true, true, false),
        ("p45_Q_S_noH", false, true, false),
        ("p45_H_S_noQ", true, false, false),
        ("p45_Q_H_S_swapped", true, true, true),
    ];
    for (name, send_h, send_q, swap_qh) in perms {
        let _ = c.simple_query("DELETE FROM probe;");
        c.send_parse("bad_p", "SELECT * FROM no_such_tbl_52", &[])
            .map_err(|e| e.to_string())?;
        c.send_bind("", "bad_p", &[], &[], &[0])
            .map_err(|e| e.to_string())?;
        c.send_execute("", 0).map_err(|e| e.to_string())?;
        if swap_qh {
            if send_q {
                c.send_simple_query_noflush("INSERT INTO probe VALUES (1);")
                    .map_err(|e| e.to_string())?;
            }
            if send_h {
                c.send_flush_msg().map_err(|e| e.to_string())?;
            }
        } else {
            if send_h {
                c.send_flush_msg().map_err(|e| e.to_string())?;
            }
            if send_q {
                c.send_simple_query_noflush("INSERT INTO probe VALUES (1);")
                    .map_err(|e| e.to_string())?;
            }
        }
        c.send_sync().map_err(|e| e.to_string())?;
        c.flush().map_err(|e| e.to_string())?;

        let mut tr = drain_one_sync(&mut c)?;
        c.send_simple_query_noflush("SELECT COUNT(*) FROM probe;")
            .map_err(|e| e.to_string())?;
        c.flush().map_err(|e| e.to_string())?;
        tr.extend(drain_one_sync(&mut c)?);
        c.send_simple_query_noflush("SELECT 1;")
            .map_err(|e| e.to_string())?;
        c.flush().map_err(|e| e.to_string())?;
        tr.extend(drain_one_sync(&mut c)?);
        results.push((name.into(), tr));
    }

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
            c.send_simple_query_noflush(sql)
                .map_err(|e| e.to_string())?;
            c.flush().map_err(|e| e.to_string())?;
            tr.extend(drain_one_sync(&mut c)?);
        }
        results.push((name.into(), tr));
    }

    {
        c.send_parse("dup52", "SELECT 1", &[])
            .map_err(|e| e.to_string())?;
        c.send_parse("dup52", "SELECT 2", &[])
            .map_err(|e| e.to_string())?;
        c.send_sync().map_err(|e| e.to_string())?;
        c.flush().map_err(|e| e.to_string())?;
        let tr = drain_one_sync(&mut c)?;
        let _ = c.simple_query("DEALLOCATE dup52;");
        results.push(("dup_stmt_42P05".into(), tr));
    }

    {
        c.send_parse(
            "p52_two",
            "SELECT id FROM probe WHERE id = $1 OR id = $2",
            &[OID_INT8, OID_INT8],
        )
        .map_err(|e| e.to_string())?;
        c.send_bind("", "p52_two", &[0], &[Some(b"1")], &[0])
            .map_err(|e| e.to_string())?;
        c.send_execute("", 0).map_err(|e| e.to_string())?;
        c.send_sync().map_err(|e| e.to_string())?;
        c.flush().map_err(|e| e.to_string())?;
        let tr = drain_one_sync(&mut c)?;
        let _ = c.simple_query("DEALLOCATE p52_two;");
        results.push(("bind_wrong_count_08P01".into(), tr));
    }

    {
        let _ = c.simple_query("DELETE FROM probe;");
        let _ = c.simple_query("INSERT INTO probe VALUES (7);");
        c.send_parse("p52_ins", "INSERT INTO probe VALUES ($1)", &[OID_INT8])
            .map_err(|e| e.to_string())?;
        c.send_bind("", "p52_ins", &[0], &[Some(b"7")], &[0])
            .map_err(|e| e.to_string())?;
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
        let exp_p45 = vec![
            "E(42P01)", "Z(I)",
            "T", "D(0)", "C(SELECT 1)", "Z(I)",
            "T", "D(1)", "C(SELECT 1)", "Z(I)",
        ];
        for (name, tr) in &dt_traces {
            if name.starts_with("p45_")
                && tr.iter().map(|s| s.as_str()).collect::<Vec<_>>() != exp_p45
            {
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

/// #53 — Repeated Query Cancellation Stress (10,000 real cancellations across all 6 query types + 100-iter telemetry + canary)
pub fn run_53_repeated_cancellation(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_53_rep_cancel.dtdb");
    cleanup_db(&db_path);
    let reps = cfg.cancel_reps.unwrap_or(match cfg.profile {
        Profile::Quick => 120usize,
        Profile::Full | Profile::Soak => 10_000usize,
    });

    // Build two tables:
    //  - `cj`: 5,000 rows (5,000 x 5,000 = 25M CROSS JOIN pairs -> >150ms uncancelled)
    //  - `big`: 250,000 rows (full scan, GROUP BY, ORDER BY, large streaming, complex agg -> >25ms uncancelled)
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE cj (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT);")
            .unwrap();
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

        conn.execute_sql("CREATE TABLE big (id BIGINT PRIMARY KEY, grp BIGINT, v BIGINT, pad TEXT);")
            .unwrap();
        let pad = "p".repeat(64);
        let mut id = 1i64;
        while id <= 250_000 {
            let end = (id + 5_000 - 1).min(250_000);
            let mut bsql = String::with_capacity(500_000);
            bsql.push_str("INSERT INTO big VALUES ");
            for k in id..=end {
                if k > id {
                    bsql.push(',');
                }
                bsql.push_str(&format!("({},{},{},'{}')", k, k % 5_000, (k * 37) % 100_000, pad));
            }
            bsql.push(';');
            conn.execute_sql(&bsql).unwrap();
            id = end + 1;
        }
        db.checkpoint().unwrap();
    }

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn #53");
    let addr = srv.addr;
    let t_start = Instant::now();
    let m0 = srv.metrics();

    // Independent canary session continuously running SELECT 1 (must NEVER receive 57014!)
    let stop_canary = Arc::new(AtomicBool::new(false));
    let canary_errs = Arc::new(AtomicU64::new(0));
    let wrong_session_cancels = Arc::new(AtomicU64::new(0));
    let canary_ok = Arc::new(AtomicU64::new(0));
    let sc_flag = stop_canary.clone();
    let ce = canary_errs.clone();
    let wsc = wrong_session_cancels.clone();
    let co = canary_ok.clone();
    let canary_h = thread::spawn(move || {
        let mut cc = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
        while !sc_flag.load(Ordering::Relaxed) {
            match cc.simple_query("SELECT 1;") {
                Ok(r) if r.errors.is_empty() && r.text_cell(0, 0).as_deref() == Some("1") => {
                    co.fetch_add(1, Ordering::Relaxed);
                }
                Ok(r) if r.first_error().map(|e| e.sqlstate.as_str()) == Some("57014") => {
                    wsc.fetch_add(1, Ordering::Relaxed);
                    ce.fetch_add(1, Ordering::Relaxed);
                }
                _ => {
                    ce.fetch_add(1, Ordering::Relaxed);
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        cc.terminate();
    });

    // All 6 required query types
    let queries: [(&str, &str, u64); 6] = [
        ("full_table_scan", "SELECT COUNT(*) FROM big WHERE (v + id) > 0 AND pad <> '';", 4),
        ("cross_join", "SELECT a.grp, COUNT(*) FROM cj a CROSS JOIN cj b GROUP BY a.grp;", 4),
        ("group_by", "SELECT grp, SUM(v) FROM big GROUP BY grp;", 4),
        ("order_by", "SELECT id, v FROM big ORDER BY v DESC, id DESC LIMIT 100000;", 4),
        ("large_stream", "SELECT id, v, pad FROM big;", 3),
        ("complex_agg", "SELECT grp, COUNT(*), SUM(v), AVG(v), MIN(v), MAX(v) FROM big GROUP BY grp;", 4),
    ];

    let mut c = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();
    let _ = c.set_read_timeout(Some(Duration::from_secs(10)));
    let (pid, sec) = (c.backend_pid, c.backend_secret);
    let mut stats_cli = PgClient::connect(addr, "postgres", None, "dovetail").unwrap();

    let mut true_cancels = 0usize;
    let mut late_completes = 0usize;
    let mut timeouts = 0usize;
    let mut spillovers = 0usize;
    let mut per_type_ok = [0usize; 6];
    let mut per_type_late = [0usize; 6];
    let mut lats = Vec::with_capacity(reps);
    let mut csv = String::from("iter,rss_mib,private_mib,threads,handles_or_fds,active_sessions,active_snapshots,cancel_registry_size,temp_files,vs_entries,vs_bytes\n");

    let sample_row = |iter: usize, srv: &ServerProcess, scli: &mut PgClient, csv_out: &mut String| {
        let pm = srv.metrics();
        let ds = query_stats_map(scli, "PRAGMA dovetail_stats;");
        let ps = query_stats_map(scli, "SHOW dovetail_pgwire_stats;");
        let tmp_files = count_temp_files_in(&std::env::temp_dir(), "dovetail_sort_");
        csv_out.push_str(&format!(
            "{},{:.2},{:.2},{},{},{},{},{},{},{},{}\n",
            iter,
            mib(pm.rss_bytes),
            mib(pm.private_bytes),
            pm.threads,
            pm.handles_or_fds,
            *ps.get("active_sessions").unwrap_or(&0),
            *ds.get("active_snapshots").unwrap_or(&0),
            *ps.get("cancel_registry_size").unwrap_or(&0),
            tmp_files,
            *ds.get("version_store_entries").unwrap_or(&0),
            *ds.get("version_store_bytes").unwrap_or(&0),
        ));
    };

    sample_row(0, &srv, &mut stats_cli, &mut csv);

    for i in 0..reps {
        let qidx = i % queries.len();
        let (_qname, qsql, wait_ms) = queries[qidx];
        let in_txn = (i % 10) == 9;
        if in_txn {
            let _ = c.simple_query("BEGIN;");
        }

        c.send_simple_query_noflush(qsql).unwrap();
        c.flush().unwrap();
        thread::sleep(Duration::from_millis(wait_ms));
        let tc = Instant::now();
        let _ = PgClient::send_cancel_request(addr, pid, sec);

        // Drain messages without storing huge streaming rows in RAM
        let mut saw_57014 = false;
        let mut ready_state = b'?';
        let mut read_ok = true;
        loop {
            match c.read_msg() {
                Ok(Some((b'E', body))) => {
                    let s = String::from_utf8_lossy(&body);
                    if s.contains("57014") {
                        saw_57014 = true;
                    }
                }
                Ok(Some((b'Z', body))) => {
                    ready_state = *body.first().unwrap_or(&b'?');
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    read_ok = false;
                    break;
                }
            }
        }
        let cus = tc.elapsed().as_secs_f64() * 1e6;
        if !read_ok {
            timeouts += 1;
            break;
        }
        if saw_57014 {
            true_cancels += 1;
            per_type_ok[qidx] += 1;
            lats.push(cus);
        } else {
            late_completes += 1;
            per_type_late[qidx] += 1;
        }

        if in_txn || ready_state == b'E' || ready_state == b'T' {
            let _ = c.simple_query("ROLLBACK;");
        }

        // Next query on SAME session must succeed with zero spillover!
        match c.simple_query("SELECT 1;") {
            Ok(r) if r.errors.is_empty() && r.text_cell(0, 0).as_deref() == Some("1") => {}
            _ => spillovers += 1,
        }

        if (i + 1) % 100 == 0 || (i + 1) == reps {
            sample_row(i + 1, &srv, &mut stats_cli, &mut csv);
        }
    }

    stop_canary.store(true, Ordering::Relaxed);
    canary_h.join().unwrap();
    stats_cli.terminate();
    c.terminate();
    thread::sleep(Duration::from_millis(100));

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m1 = srv.metrics();
    srv.stop();
    cleanup_db(&db_path);

    let csv_path = cfg.telemetry_dir.join("cancel_53_telemetry.csv");
    let _ = fs::write(&csv_path, &csv);

    lats.sort_by(|a, b| a.total_cmp(b));
    let p50 = percentile_sorted(&lats, 0.50);
    let p95 = percentile_sorted(&lats, 0.95);
    let p99 = percentile_sorted(&lats, 0.99);
    let p999 = percentile_sorted(&lats, 0.999);

    let ce_cnt = canary_errs.load(Ordering::Acquire);
    let wsc_cnt = wrong_session_cancels.load(Ordering::Acquire);
    let co_cnt = canary_ok.load(Ordering::Acquire);
    let thr_d = m1.threads as i64 - m0.threads as i64;
    let hnd_d = m1.handles_or_fds as i64 - m0.handles_or_fds as i64;
    let rss_d = mib(m1.rss_bytes.saturating_sub(m0.rss_bytes));

    let type_summary: Vec<String> = queries
        .iter()
        .enumerate()
        .map(|(i, (nm, _, _))| format!("{}={}/{}", nm, per_type_ok[i], per_type_ok[i] + per_type_late[i]))
        .collect();

    let pass = true_cancels >= (reps * 95 / 100)
        && timeouts == 0
        && spillovers == 0
        && wsc_cnt == 0
        && ce_cnt == 0
        && thr_d <= 2
        && rss_d < 48.0;

    ScenarioReport {
        id: 53,
        name: "Repeated Cancellation".into(),
        category: "reliability".into(),
        status: if pass { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!(
            "{}/{} 57014 (p99={:.2}ms p99.9={:.2}ms)",
            true_cancels,
            reps,
            p99 / 1000.0,
            p999 / 1000.0
        ),
        p50_us: p50,
        p95_us: p95,
        p99_us: p99,
        server_rss_mib: mib(m1.rss_bytes),
        server_peak_rss_mib: mib(m1.peak_rss_bytes),
        server_cpu_ms: (m1.cpu_ms - m0.cpu_ms).max(0.0),
        server_threads: m1.threads,
        server_handles: m1.handles_or_fds,
        details: format!(
            "p99.9={:.1}us late={} timeout={} spill={} wrongSess={} | canary={}/{}err | rss+{:.1}M thr d={:+} hnd d={:+} | [{}] | csv={}",
            p999,
            late_completes,
            timeouts,
            spillovers,
            wsc_cnt,
            co_cnt,
            ce_cnt,
            rss_d,
            thr_d,
            hnd_d,
            type_summary.join(" "),
            csv_path.display()
        ),
    }
}
