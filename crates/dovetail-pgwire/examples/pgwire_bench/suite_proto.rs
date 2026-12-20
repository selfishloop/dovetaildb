use std::sync::Arc;
use std::time::Instant;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_pgwire::wire::{
    OID_BOOL, OID_BYTEA, OID_FLOAT8, OID_INT8, OID_JSONB, OID_NUMERIC, OID_TEXT, OID_TEXT_ARRAY,
    OID_TIMESTAMP,
};

use crate::client::PgClient;
use crate::proc_metrics::{cleanup_db, mib, summarize_us, Rng64};
use crate::server_proc::ServerProcess;
use crate::types::{BenchConfig, Profile, ScenarioReport, Status};

/// #34 — Native vs PG Wire (100K [20K quick] SELECT 1)
pub fn run_34_native_vs_pgwire(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_34_native_vs_pgw.dtdb");
    cleanup_db(&db_path);
    let n = match cfg.profile {
        Profile::Quick => 20_000usize,
        Profile::Full | Profile::Soak => 100_000usize,
    };

    // 1. Native Rust SQL API baseline (prepared + simple)
    let mut nat_simple_us = Vec::with_capacity(n);
    let mut nat_prep_us = Vec::with_capacity(n);
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).expect("open native #34"));
        let mut conn = Connection::new(db);
        let prep = conn.prepare("SELECT 1;").expect("prep native");
        // Warmup
        for _ in 0..500 {
            let _ = conn.execute_sql("SELECT 1;");
            let _ = conn.execute_prepared(&prep, &[]);
        }
        for _ in 0..n {
            let t0 = Instant::now();
            let res = conn.execute_sql("SELECT 1;").expect("native select 1");
            assert_eq!(res.rows[0][0], Value::Int64(1));
            nat_simple_us.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        for _ in 0..n {
            let t0 = Instant::now();
            let res = conn.execute_prepared(&prep, &[]).expect("native prep select 1");
            assert_eq!(res.rows[0][0], Value::Int64(1));
            nat_prep_us.push(t0.elapsed().as_secs_f64() * 1e6);
        }
    }

    // 2. PG Wire TCP localhost (separate OS process!)
    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #34");
    let mut client = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("connect #34");
    // Warmup
    for _ in 0..500 {
        let _ = client.simple_query("SELECT 1;");
    }

    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;

    let mut pg_simple_us = Vec::with_capacity(n);
    let mut errs = 0usize;
    for _ in 0..n {
        let t0 = Instant::now();
        match client.simple_query("SELECT 1;") {
            Ok(r) if r.text_cell(0, 0).as_deref() == Some("1") => {
                pg_simple_us.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            _ => errs += 1,
        }
    }

    // Extended Prepared Reuse (`SELECT 1`)
    client.send_parse("s1", "SELECT 1", &[]).unwrap();
    client.send_sync().unwrap();
    client.flush().unwrap();
    let _ = client.read_until_ready(true).unwrap();

    let mut pg_prep_us = Vec::with_capacity(n);
    for _ in 0..n {
        let t0 = Instant::now();
        client.send_bind("", "s1", &[], &[], &[0]).unwrap();
        client.send_execute("", 0).unwrap();
        client.send_sync().unwrap();
        client.flush().unwrap();
        match client.read_until_ready(true) {
            Ok(r) if r.text_cell(0, 0).as_deref() == Some("1") => {
                pg_prep_us.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            _ => errs += 1,
        }
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    client.terminate();
    srv.stop();
    cleanup_db(&db_path);

    let ns = summarize_us(&mut nat_simple_us);
    let np = summarize_us(&mut nat_prep_us);
    let ps = summarize_us(&mut pg_simple_us);
    let pp = summarize_us(&mut pg_prep_us);
    let overhead_simple = ps.p50_us - ns.p50_us;
    let overhead_prep = pp.p50_us - np.p50_us;

    ScenarioReport {
        id: 34,
        name: "Native vs PG Wire".into(),
        category: "protocol".into(),
        status: if errs == 0 { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!(
            "PG p50={:.1}us (+{:.1}us vs nat)",
            pp.p50_us, overhead_prep
        ),
        p50_us: pp.p50_us,
        p95_us: pp.p95_us,
        p99_us: pp.p99_us,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!(
            "n={} err={} | simple: nat={:.1}us pg={:.1}us (+{:.1}us) | prep: nat={:.1}us pg={:.1}us (+{:.1}us, p99={:.1}us)",
            n, errs, ns.p50_us, ps.p50_us, overhead_simple, np.p50_us, pp.p50_us, overhead_prep, pp.p99_us
        ),
    }
}

/// #35 — Prepared PK Lookup (100K quick / 1M full rows, 20K/100K random prepared PK queries, exact checksum)
pub fn run_35_prepared_pk_lookup(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_35_pk_lookup.dtdb");
    cleanup_db(&db_path);
    let (n_rows, n_lookups) = match cfg.profile {
        Profile::Quick => (100_000i64, 20_000usize),
        Profile::Full | Profile::Soak => (1_000_000i64, 100_000usize),
    };

    let mut rng = Rng64::new(0x35_0001);
    let keys: Vec<i64> = (0..n_lookups)
        .map(|_| 1 + (rng.range_u64(n_rows as u64) as i64))
        .collect();

    // Seed table + run Native prepared PK baseline
    let mut nat_us = Vec::with_capacity(n_lookups);
    let mut nat_checksum = 0u64;
    let nat_qps: f64;
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).expect("open #35"));
        let mut conn = Connection::new(db.clone());
        conn.execute_sql(
            "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT, score BIGINT, status TEXT, created_at BIGINT);",
        )
        .unwrap();
        let batch = 5_000i64;
        let mut id = 1i64;
        while id <= n_rows {
            let end = (id + batch - 1).min(n_rows);
            let mut sql = String::with_capacity(200_000);
            sql.push_str("INSERT INTO users VALUES ");
            for k in id..=end {
                if k > id {
                    sql.push(',');
                }
                let st = if k % 3 == 0 { "active" } else { "idle" };
                sql.push_str(&format!(
                    "({},'user_{}',{},'{}',{})",
                    k,
                    k,
                    (k * 7) % 10_000,
                    st,
                    1_700_000_000 + k
                ));
            }
            sql.push(';');
            conn.execute_sql(&sql).unwrap();
            id = end + 1;
        }
        db.checkpoint().unwrap();

        let prep = conn
            .prepare("SELECT id, name, score, status, created_at FROM users WHERE id = $1;")
            .unwrap();
        let t_nat = Instant::now();
        for &k in &keys {
            let t0 = Instant::now();
            let r = conn.execute_prepared(&prep, &[Value::Int64(k)]).unwrap();
            if let Some(row) = r.rows.first() {
                if let Value::Int64(v_id) = row[0] {
                    nat_checksum = nat_checksum.wrapping_add(v_id as u64);
                }
                if let Value::Int64(v_sc) = row[2] {
                    nat_checksum = nat_checksum.wrapping_add(v_sc as u64);
                }
                if let Value::Int64(v_ts) = row[4] {
                    nat_checksum = nat_checksum.wrapping_add(v_ts as u64);
                }
            }
            nat_us.push(t0.elapsed().as_secs_f64() * 1e6);
        }
        nat_qps = n_lookups as f64 / t_nat.elapsed().as_secs_f64().max(1e-6);
    }

    // PG Wire separate process
    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #35");
    let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("connect #35");
    c.send_parse(
        "pk_sel",
        "SELECT id, name, score, status, created_at FROM users WHERE id = $1",
        &[OID_INT8],
    )
    .unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let prep_rep = c.read_until_ready(true).unwrap();

    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;
    let mut pg_us = Vec::with_capacity(n_lookups);
    let mut pg_checksum = 0u64;
    let mut errs = prep_rep.errors.len();

    for &k in &keys {
        let kb = k.to_be_bytes();
        let t0 = Instant::now();
        c.send_bind("", "pk_sel", &[1], &[Some(&kb)], &[0]).unwrap();
        c.send_execute("", 0).unwrap();
        c.send_sync().unwrap();
        c.flush().unwrap();
        match c.read_until_ready(true) {
            Ok(r) if r.rows.len() == 1 && r.errors.is_empty() => {
                let v_id: i64 = r.text_cell(0, 0).unwrap_or_default().parse().unwrap_or(0);
                let _v_name = r.text_cell(0, 1).unwrap_or_default();
                let v_sc: i64 = r.text_cell(0, 2).unwrap_or_default().parse().unwrap_or(0);
                let _v_st = r.text_cell(0, 3).unwrap_or_default();
                let v_ts: i64 = r.text_cell(0, 4).unwrap_or_default().parse().unwrap_or(0);
                pg_checksum = pg_checksum
                    .wrapping_add(v_id as u64)
                    .wrapping_add(v_sc as u64)
                    .wrapping_add(v_ts as u64);
                pg_us.push(t0.elapsed().as_secs_f64() * 1e6);
            }
            _ => errs += 1,
        }
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let pg_qps = pg_us.len() as f64 / (elapsed_ms / 1000.0).max(1e-6);
    let m = srv.metrics();
    c.terminate();
    srv.stop();
    cleanup_db(&db_path);

    let ns = summarize_us(&mut nat_us);
    let ps = summarize_us(&mut pg_us);
    let cksum_ok = nat_checksum == pg_checksum;

    ScenarioReport {
        id: 35,
        name: "Prepared PK Lookup".into(),
        category: "protocol".into(),
        status: if errs == 0 && cksum_ok {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms,
        primary_metric: format!("{:.0} QPS (nat {:.0})", pg_qps, nat_qps),
        p50_us: ps.p50_us,
        p95_us: ps.p95_us,
        p99_us: ps.p99_us,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!(
            "rows={} lookups={} cksum={} err={} | nat p50={:.1}us p99={:.1}us | pg p50={:.1}us p99={:.1}us",
            n_rows,
            n_lookups,
            if cksum_ok { "OK" } else { "MISMATCH" },
            errs,
            ns.p50_us,
            ns.p99_us,
            ps.p50_us,
            ps.p99_us
        ),
    }
}

/// #36 — Simple vs Extended vs Prepared Reuse (50K [10K quick])
pub fn run_36_simple_vs_extended(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_36_simple_ext.dtdb");
    cleanup_db(&db_path);
    let n = match cfg.profile {
        Profile::Quick => 10_000usize,
        Profile::Full | Profile::Soak => 50_000usize,
    };

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #36");
    let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("connect #36");
    c.simple_query("CREATE TABLE kv (id BIGINT PRIMARY KEY, v TEXT);").unwrap();
    let mut ins = String::from("INSERT INTO kv VALUES ");
    for i in 1..=10_000 {
        if i > 1 {
            ins.push(',');
        }
        ins.push_str(&format!("({},'val_{}')", i, i));
    }
    ins.push(';');
    c.simple_query(&ins).unwrap();

    let mut rng = Rng64::new(0x36);
    let keys: Vec<i64> = (0..n).map(|_| 1 + (rng.range_u64(10_000) as i64)).collect();

    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;
    let mut errs = 0usize;

    // 1. Simple Query
    let t_simp = Instant::now();
    let mut l_simp = Vec::with_capacity(n);
    for &k in &keys {
        let t0 = Instant::now();
        let sql = format!("SELECT id, v FROM kv WHERE id = {};", k);
        match c.simple_query(&sql) {
            Ok(r) if r.rows.len() == 1 => l_simp.push(t0.elapsed().as_secs_f64() * 1e6),
            _ => errs += 1,
        }
    }
    let simp_ms = t_simp.elapsed().as_secs_f64() * 1000.0;

    // 2. Extended (Parse + Bind + Execute + Sync every query on unnamed stmt)
    let t_ext = Instant::now();
    let mut l_ext = Vec::with_capacity(n);
    for &k in &keys {
        let kb = k.to_be_bytes();
        let t0 = Instant::now();
        c.send_parse("", "SELECT id, v FROM kv WHERE id = $1", &[OID_INT8]).unwrap();
        c.send_bind("", "", &[1], &[Some(&kb)], &[0]).unwrap();
        c.send_execute("", 0).unwrap();
        c.send_sync().unwrap();
        c.flush().unwrap();
        match c.read_until_ready(true) {
            Ok(r) if r.rows.len() == 1 => l_ext.push(t0.elapsed().as_secs_f64() * 1e6),
            _ => errs += 1,
        }
    }
    let ext_ms = t_ext.elapsed().as_secs_f64() * 1000.0;

    // 3. Prepared Reuse (Parse once, Bind + Execute + Sync)
    c.send_parse("kv_reuse", "SELECT id, v FROM kv WHERE id = $1", &[OID_INT8]).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let _ = c.read_until_ready(true).unwrap();

    let t_reuse = Instant::now();
    let mut l_reuse = Vec::with_capacity(n);
    for &k in &keys {
        let kb = k.to_be_bytes();
        let t0 = Instant::now();
        c.send_bind("", "kv_reuse", &[1], &[Some(&kb)], &[0]).unwrap();
        c.send_execute("", 0).unwrap();
        c.send_sync().unwrap();
        c.flush().unwrap();
        match c.read_until_ready(true) {
            Ok(r) if r.rows.len() == 1 => l_reuse.push(t0.elapsed().as_secs_f64() * 1e6),
            _ => errs += 1,
        }
    }
    let reuse_ms = t_reuse.elapsed().as_secs_f64() * 1000.0;

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    c.terminate();
    srv.stop();
    cleanup_db(&db_path);

    let ss = summarize_us(&mut l_simp);
    let se = summarize_us(&mut l_ext);
    let sr = summarize_us(&mut l_reuse);

    ScenarioReport {
        id: 36,
        name: "Simple vs Extended Proto".into(),
        category: "protocol".into(),
        status: if errs == 0 { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!(
            "simp={:.0} ext={:.0} reuse={:.0}ms",
            simp_ms, ext_ms, reuse_ms
        ),
        p50_us: sr.p50_us,
        p95_us: sr.p95_us,
        p99_us: sr.p99_us,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!(
            "n={} err={} | p50(us): simple={:.1} ext={:.1} reuse={:.1} | parse_cost~{:.1}us",
            n,
            errs,
            ss.p50_us,
            se.p50_us,
            sr.p50_us,
            (se.p50_us - sr.p50_us).max(0.0)
        ),
    }
}

/// #37 — Text vs Binary Protocol (multi-type decode accuracy + throughput + wire bytes!)
pub fn run_37_text_vs_binary(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_37_text_bin.dtdb");
    cleanup_db(&db_path);
    let n_rows = match cfg.profile {
        Profile::Quick => 50_000i64,
        Profile::Full | Profile::Soak => 500_000i64,
    };

    // Seed directly with Native DB for fast setup
    {
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).expect("open #37"));
        let mut conn = Connection::new(db.clone());
        conn.execute_sql(
            "CREATE TABLE types_t (
                id BIGINT PRIMARY KEY,
                flt DOUBLE,
                flag BOOLEAN,
                txt TEXT,
                raw BLOB,
                ts TIMESTAMP,
                opt TEXT,
                doc JSONB,
                dec DECIMAL(12, 2),
                tags TEXT[]
            );",
        )
        .unwrap();
        let prep = conn
            .prepare(
                "INSERT INTO types_t VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10);",
            )
            .unwrap();
        let dict = db.json_dict();
        let arr_djb = dovetail_json::parse_json_to_djb("[\"a\",\"b\"]", dict).unwrap();
        let batch = 2_000i64;
        let mut id = 1i64;
        while id <= n_rows {
            let end = (id + batch - 1).min(n_rows);
            conn.execute_sql("BEGIN;").unwrap();
            for k in id..=end {
                let opt = if k % 5 == 0 {
                    Value::Null
                } else {
                    Value::Text(format!("opt_{}", k))
                };
                let doc = dovetail_json::parse_json_to_djb(&format!("{{\"k\":{}}}", k), dict).unwrap();
                let dec = dovetail_common::Decimal::parse_str(&format!("{}.25", k % 1000)).unwrap();
                conn.execute_prepared(
                    &prep,
                    &[
                        Value::Int64(k),
                        Value::Float64((k as f64) * 0.5),
                        Value::Bool(k % 2 == 0),
                        Value::Text(format!("row_{}", k)),
                        Value::Blob(vec![0xDE, 0xAD, 0xBE, 0xEF]),
                        Value::Timestamp(1_700_000_000 + k),
                        opt,
                        Value::Jsonb(doc),
                        Value::Decimal(dec),
                        Value::Array(arr_djb.clone()),
                    ],
                )
                .unwrap();
            }
            conn.execute_sql("COMMIT;").unwrap();
            id = end + 1;
        }
        db.checkpoint().unwrap();
    }

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #37");
    let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("connect #37");
    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;

    // 1. Core types (INT64, FLOAT64, BOOL, TEXT, BYTEA, TIMESTAMP, NULL, JSONB) — Text vs Binary
    let core_sql = "SELECT id, flt, flag, txt, raw, ts, opt, doc FROM types_t ORDER BY id ASC";
    c.send_parse("t_core", core_sql, &[]).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let _ = c.read_until_ready(true).unwrap();

    // Text transfer
    let t_txt = Instant::now();
    let cpu_txt0 = srv.metrics().cpu_ms;
    c.send_bind("", "t_core", &[], &[], &[0]).unwrap();
    c.send_execute("", 0).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let mut txt_rows = 0usize;
    let mut txt_bytes = 0usize;
    let mut txt_err = 0usize;
    loop {
        let (tag, body) = c.read_msg().unwrap().expect("eof txt");
        txt_bytes += 5 + body.len();
        match tag {
            b'D' => txt_rows += 1,
            b'E' => txt_err += 1,
            b'Z' => break,
            _ => {}
        }
    }
    let txt_ms = t_txt.elapsed().as_secs_f64() * 1000.0;
    let txt_cpu = (srv.metrics().cpu_ms - cpu_txt0).max(0.0);

    // Binary transfer + verify first 100 rows binary wire decoding strictly!
    let t_bin = Instant::now();
    let cpu_bin0 = srv.metrics().cpu_ms;
    c.send_bind("", "t_core", &[], &[], &[1]).unwrap();
    c.send_execute("", 0).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let mut bin_rows = 0usize;
    let mut bin_bytes = 0usize;
    let mut bin_err = 0usize;
    let mut bin_decode_fails = 0usize;
    loop {
        let (tag, body) = c.read_msg().unwrap().expect("eof bin");
        bin_bytes += 5 + body.len();
        match tag {
            b'D' => {
                bin_rows += 1;
                if bin_rows <= 100 {
                    // Verify col0=INT8 (8B), col1=FLOAT8 (8B), col2=BOOL (1B), col4=BYTEA (4B), col5=TIMESTAMP (8B), col7=JSONB (starts with 0x01)
                    if !verify_binary_core_row(&body, bin_rows as i64) {
                        bin_decode_fails += 1;
                    }
                }
            }
            b'E' => bin_err += 1,
            b'Z' => break,
            _ => {}
        }
    }
    let bin_ms = t_bin.elapsed().as_secs_f64() * 1000.0;
    let bin_cpu = (srv.metrics().cpu_ms - cpu_bin0).max(0.0);

    // 2. Strict probe of DECIMAL & TEXT[] in binary mode (exposes silent text-in-binary bug!)
    c.send_parse("t_dec_arr", "SELECT dec, tags FROM types_t WHERE id = 1", &[]).unwrap();
    c.send_bind("", "t_dec_arr", &[], &[], &[1]).unwrap();
    c.send_describe(b'P', "").unwrap();
    c.send_execute("", 0).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let da = c.read_until_ready(true).unwrap();
    let mut unsupported_notes = Vec::new();
    if let Some(row) = da.rows.first() {
        // PG binary NUMERIC starts with 8-byte header (ndigits, weight, sign, dscale), NOT ASCII "1.25"!
        if let Some(Some(dec_b)) = row.first() {
            let col_fmt = da.columns.first().map(|x| x.format_code).unwrap_or(0);
            let col_oid = da.columns.first().map(|x| x.type_oid).unwrap_or(0);
            if col_oid == OID_NUMERIC && col_fmt == 1 {
                if dec_b == b"1.25" || dec_b.len() < 8 {
                    unsupported_notes.push("BUG:NUMERIC_BIN_SENT_AS_TEXT");
                    bin_decode_fails += 1;
                }
            }
        }
        // PG binary ARRAY starts with 12-byte header (ndim=1, has_null, elem_oid), NOT ASCII "{a,b}"!
        if let Some(Some(arr_b)) = row.get(1) {
            let col_fmt = da.columns.get(1).map(|x| x.format_code).unwrap_or(0);
            let col_oid = da.columns.get(1).map(|x| x.type_oid).unwrap_or(0);
            if col_oid == OID_TEXT_ARRAY && col_fmt == 1 {
                if arr_b.starts_with(b"{") || arr_b.len() < 12 {
                    unsupported_notes.push("BUG:ARRAY_BIN_SENT_AS_TEXT");
                    bin_decode_fails += 1;
                }
            }
        }
    }

    // 3. Edge-case value-equality roundtrips for NUMERIC (9999/10000, neg, high scale) & TEXT[] (empty, NULL, "NULL", "", Turkish)
    {
        c.simple_query("CREATE TABLE edge_t (id BIGINT PRIMARY KEY, d DECIMAL(18, 6), a TEXT[]);").unwrap();
        let edge_cases: &[(i64, &str, &str)] = &[
            (1, "0.000000", "{}"),
            (2, "-0.000005", "{NULL,\"NULL\",\"\",ğüşıöçĞÜŞİÖÇ}"),
            (3, "9999.999900", "{\"a,b\",\"x y\"}"),
            (4, "10000.000100", "{plain,rust}"),
        ];
        c.send_parse("edge_ins", "INSERT INTO edge_t VALUES ($1, $2, $3)", &[]).unwrap();
        c.send_describe(b'S', "edge_ins").unwrap();
        c.send_sync().unwrap();
        c.flush().unwrap();
        let edesc = c.read_until_ready(true).unwrap();
        if edesc.param_oids.as_deref() != Some(&[OID_INT8, OID_NUMERIC, OID_TEXT_ARRAY]) {
            unsupported_notes.push("BUG:EDGE_INS_OID");
            bin_decode_fails += 1;
        }
        for &(id, d_lit, a_lit) in edge_cases {
            let dec = dovetail_common::Decimal::parse_str(d_lit).unwrap();
            let d_bin = dovetail_pgwire::wire::encode_pg_numeric_binary(dec);
            let id_b = id.to_be_bytes();
            c.send_bind("", "edge_ins", &[1, 1, 0], &[Some(&id_b), Some(&d_bin), Some(a_lit.as_bytes())], &[0]).unwrap();
            c.send_execute("", 0).unwrap();
            c.send_sync().unwrap();
            c.flush().unwrap();
            let ir = c.read_until_ready(true).unwrap();
            if !ir.errors.is_empty() {
                unsupported_notes.push("BUG:EDGE_INS_ERR");
                bin_decode_fails += 1;
            }
        }
        // Read back in BINARY mode and verify exact decoded values match!
        c.send_parse("edge_sel", "SELECT id, d, a FROM edge_t ORDER BY id ASC", &[]).unwrap();
        c.send_bind("", "edge_sel", &[], &[], &[1]).unwrap();
        c.send_execute("", 0).unwrap();
        c.send_sync().unwrap();
        c.flush().unwrap();
        let er = c.read_until_ready(true).unwrap();
        let tmp_dict = dovetail_json::JsonKeyDict::new();
        if er.rows.len() != edge_cases.len() {
            unsupported_notes.push("BUG:EDGE_ROW_CNT");
            bin_decode_fails += 1;
        } else {
            for (row, &(_, d_lit, a_lit)) in er.rows.iter().zip(edge_cases.iter()) {
                let got_d = row[1]
                    .as_deref()
                    .and_then(|b| dovetail_pgwire::wire::decode_pg_numeric_binary(b).ok())
                    .map(|d| d.to_string())
                    .unwrap_or_default();
                let exp_d = dovetail_common::Decimal::parse_str(d_lit).unwrap().to_string();
                if got_d != exp_d {
                    unsupported_notes.push("BUG:NUMERIC_VAL_MISMATCH");
                    bin_decode_fails += 1;
                }
                let got_a = row[2]
                    .as_deref()
                    .and_then(|b| dovetail_pgwire::wire::decode_pg_array_binary(b, &tmp_dict).ok())
                    .and_then(|djb| dovetail_json::DjbRef::new(&djb).ok().map(|r| r.to_owned_value(&tmp_dict).to_json_string()))
                    .unwrap_or_default();
                let exp_a = dovetail_pgwire::wire::decode_pg_array_text(a_lit, &tmp_dict)
                    .ok()
                    .and_then(|djb| dovetail_json::DjbRef::new(&djb).ok().map(|r| r.to_owned_value(&tmp_dict).to_json_string()))
                    .unwrap_or_default();
                if got_a != exp_a {
                    unsupported_notes.push("BUG:ARRAY_VAL_MISMATCH");
                    bin_decode_fails += 1;
                }
            }
        }
        // UPDATE + CAST param OID inference check
        c.send_parse("upd_oid_probe", "UPDATE edge_t SET d = $1 WHERE id = $2::bigint", &[]).unwrap();
        c.send_describe(b'S', "upd_oid_probe").unwrap();
        c.send_sync().unwrap();
        c.flush().unwrap();
        let udesc = c.read_until_ready(true).unwrap();
        if udesc.param_oids.as_deref() != Some(&[OID_NUMERIC, OID_INT8]) {
            unsupported_notes.push("BUG:UPD_CAST_OID");
            bin_decode_fails += 1;
        }
    }

    // 4. Probe `Describe('S')` on INSERT INTO ... VALUES ($1..$7) with unspecified param OIDs!
    c.send_parse(
        "ins_oid_probe",
        "INSERT INTO types_t (id, flt, flag, txt, raw, ts, doc) VALUES ($1, $2, $3, $4, $5, $6, $7)",
        &[],
    )
    .unwrap();
    c.send_describe(b'S', "ins_oid_probe").unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let ins_desc = c.read_until_ready(true).unwrap();
    if let Some(ref oids) = ins_desc.param_oids {
        let expected = vec![OID_INT8, OID_FLOAT8, OID_BOOL, OID_TEXT, OID_BYTEA, OID_TIMESTAMP, OID_JSONB];
        if *oids != expected {
            unsupported_notes.push("BUG:INSERT_PARAM_OID_INFER_WRONG");
            bin_decode_fails += 1;
        }
    } else {
        unsupported_notes.push("BUG:NO_PARAM_DESC");
        bin_decode_fails += 1;
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    c.terminate();
    srv.stop();
    cleanup_db(&db_path);

    let txt_mbps = mib(txt_bytes) / (txt_ms / 1000.0).max(1e-6);
    let bin_mbps = mib(bin_bytes) / (bin_ms / 1000.0).max(1e-6);

    ScenarioReport {
        id: 37,
        name: "Text vs Binary Protocol".into(),
        category: "protocol".into(),
        status: if txt_err == 0 && bin_err == 0 && txt_rows == n_rows as usize && bin_rows == n_rows as usize && bin_decode_fails == 0 {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms,
        primary_metric: format!("txt={:.0}MB/s bin={:.0}MB/s", txt_mbps, bin_mbps),
        p50_us: 0.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!(
            "rows={} | txt:{:.1}M/{:.0}ms(cpu={:.0}ms) | bin:{:.1}M/{:.0}ms(cpu={:.0}ms) | decodeFails={} {}",
            n_rows,
            mib(txt_bytes),
            txt_ms,
            txt_cpu,
            mib(bin_bytes),
            bin_ms,
            bin_cpu,
            bin_decode_fails,
            unsupported_notes.join(",")
        ),
    }
}

fn verify_binary_core_row(body: &[u8], expected_id: i64) -> bool {
    use dovetail_pgwire::wire::{read_i16, read_i32};
    let mut pos = 0usize;
    let Ok(ncols) = read_i16(body, &mut pos) else { return false };
    if ncols != 8 {
        return false;
    }
    let mut cols: Vec<Option<&[u8]>> = Vec::with_capacity(8);
    for _ in 0..8 {
        let Ok(len) = read_i32(body, &mut pos) else { return false };
        if len < 0 {
            cols.push(None);
        } else {
            let u = len as usize;
            if pos + u > body.len() {
                return false;
            }
            cols.push(Some(&body[pos..pos + u]));
            pos += u;
        }
    }
    // 0: INT8
    let Some(c0) = cols[0] else { return false };
    if c0.len() != 8 || i64::from_be_bytes(c0.try_into().unwrap()) != expected_id {
        return false;
    }
    // 1: FLOAT8
    let Some(c1) = cols[1] else { return false };
    if c1.len() != 8 {
        return false;
    }
    // 2: BOOL
    let Some(c2) = cols[2] else { return false };
    if c2.len() != 1 || (c2[0] != 0) != (expected_id % 2 == 0) {
        return false;
    }
    // 4: BYTEA (DEADBEEF)
    let Some(c4) = cols[4] else { return false };
    if c4 != [0xDE, 0xAD, 0xBE, 0xEF] {
        return false;
    }
    // 5: TIMESTAMP (8B)
    let Some(c5) = cols[5] else { return false };
    if c5.len() != 8 {
        return false;
    }
    // 6: NULL check
    if expected_id % 5 == 0 && cols[6].is_some() {
        return false;
    }
    // 7: JSONB (version byte 0x01 + json)
    let Some(c7) = cols[7] else { return false };
    if c7.first() != Some(&1u8) {
        return false;
    }
    true
}

/// #38 — Query Pipelining Audit (depth 1/8/32/128/512, >=100K queries/depth):
/// Measures 7 independent metrics: amortized cost, individual E2E query latency, batch completion
/// latency, TTFR, TTLR, outstanding depth, and instrumented vs uninstrumented QPS overhead.
pub fn run_38_query_pipelining(cfg: &BenchConfig) -> ScenarioReport {
    let db_path = cfg.work_dir.join("pgw_38_pipeline.dtdb");
    cleanup_db(&db_path);
    // Minimum 100,000 queries per depth (rounded up to exact multiple of depth)
    let min_queries_per_depth = 100_000usize;
    let depths = [1usize, 8, 32, 128, 512];

    let mut srv = ServerProcess::spawn(&cfg.server_bin, &db_path, &[]).expect("spawn server #38");
    let mut c = PgClient::connect(srv.addr, "postgres", None, "dovetail").expect("connect #38");
    c.simple_query("CREATE TABLE pipe_t (id BIGINT PRIMARY KEY, v BIGINT);").unwrap();
    let mut ins = String::from("INSERT INTO pipe_t VALUES ");
    for i in 1..=2048 {
        if i > 1 {
            ins.push(',');
        }
        ins.push_str(&format!("({},{})", i, i * 10));
    }
    ins.push(';');
    c.simple_query(&ins).unwrap();

    c.send_parse("p_sel", "SELECT id, v FROM pipe_t WHERE id = $1", &[OID_INT8]).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let _ = c.read_until_ready(true).unwrap();

    // Warm-up (2,000 queries outside measurement window)
    for j in 0..2_000usize {
        let key = (j % 2048 + 1) as i64;
        let kb = key.to_be_bytes();
        c.send_bind("", "p_sel", &[1], &[Some(&kb)], &[0]).unwrap();
        c.send_execute("", 0).unwrap();
    }
    c.send_sync().unwrap();
    c.flush().unwrap();
    let _ = c.read_until_ready(false).unwrap();

    let t_start = Instant::now();
    let cpu0 = srv.metrics().cpu_ms;
    let mut depth_notes = Vec::new();
    let mut best_uninst_qps = 0.0f64;
    let mut order_errs = 0usize;
    let mut d512_indiv = crate::proc_metrics::LatencySummary::default();

    println!("  [#38 Audit] Depth | Queries | Uninst QPS | Inst QPS | Ov% | Amort(us) | Indiv p50/p95/p99/p99.9/max(us) | Batch p50/p99/max(us) | TTFR p50/p99(us) | TTLR p50/p99(us)");

    for &depth in &depths {
        let batches = (min_queries_per_depth + depth - 1) / depth;
        let actual_queries = batches * depth;

        // Pass A: Uninstrumented (no per-query timestamps / histogram pushes) -> pure throughput
        let t_uninst = Instant::now();
        for b in 0..batches {
            for j in 0..depth {
                let key = ((b * depth + j) % 2048 + 1) as i64;
                let kb = key.to_be_bytes();
                c.send_bind("", "p_sel", &[1], &[Some(&kb)], &[0]).unwrap();
                c.send_execute("", 0).unwrap();
            }
            c.send_sync().unwrap();
            c.flush().unwrap();
            let mut got_c = 0usize;
            loop {
                let (tag, body) = c.read_msg().unwrap().expect("eof uninst #38");
                match tag {
                    b'C' => got_c += 1,
                    b'E' => order_errs += 1,
                    b'Z' => {
                        if *body.first().unwrap_or(&b'?') != b'I' {
                            order_errs += 1;
                        }
                        break;
                    }
                    _ => {}
                }
            }
            if got_c != depth {
                order_errs += 1;
            }
        }
        let uninst_us = t_uninst.elapsed().as_secs_f64() * 1e6;
        let uninst_qps = actual_queries as f64 / (uninst_us / 1e6).max(1e-9);
        let amort_us = uninst_us / actual_queries as f64;

        // Pass B: Instrumented (per-query monotonic send/recv timestamps + exact row ordering check)
        let mut indiv_us = Vec::with_capacity(actual_queries);
        let mut batch_us = Vec::with_capacity(batches);
        let mut ttfr_us = Vec::with_capacity(batches);
        let mut ttlr_us = Vec::with_capacity(batches);
        let mut send_ts = vec![Instant::now(); depth];

        let t_inst = Instant::now();
        for b in 0..batches {
            let t_batch0 = Instant::now();
            for j in 0..depth {
                let key = ((b * depth + j) % 2048 + 1) as i64;
                let kb = key.to_be_bytes();
                send_ts[j] = Instant::now();
                c.send_bind("", "p_sel", &[1], &[Some(&kb)], &[0]).unwrap();
                c.send_execute("", 0).unwrap();
            }
            c.send_sync().unwrap();
            c.flush().unwrap();

            let mut q_idx = 0usize;
            let mut first_resp_us: Option<f64> = None;
            let mut last_resp_us: f64 = 0.0;
            loop {
                let (tag, body) = c.read_msg().unwrap().expect("eof inst #38");
                match tag {
                    b'D' => {
                        // Verify exact response ordering on every query
                        let exp_key = ((b * depth + q_idx) % 2048 + 1) as i64;
                        let mut pos = 0usize;
                        let _nc = dovetail_pgwire::wire::read_i16(&body, &mut pos).unwrap_or(0);
                        let l0 = dovetail_pgwire::wire::read_i32(&body, &mut pos).unwrap_or(-1);
                        if l0 <= 0
                            || std::str::from_utf8(&body[pos..pos + l0 as usize])
                                .ok()
                                .and_then(|s| s.parse::<i64>().ok())
                                != Some(exp_key)
                        {
                            order_errs += 1;
                        }
                    }
                    b'C' => {
                        let now = Instant::now();
                        let from_batch = now.duration_since(t_batch0).as_secs_f64() * 1e6;
                        if first_resp_us.is_none() {
                            first_resp_us = Some(from_batch);
                        }
                        last_resp_us = from_batch;
                        if q_idx < depth {
                            indiv_us.push(now.duration_since(send_ts[q_idx]).as_secs_f64() * 1e6);
                        }
                        q_idx += 1;
                    }
                    b'E' => order_errs += 1,
                    b'Z' => {
                        let b_done = Instant::now().duration_since(t_batch0).as_secs_f64() * 1e6;
                        batch_us.push(b_done);
                        ttfr_us.push(first_resp_us.unwrap_or(b_done));
                        ttlr_us.push(last_resp_us);
                        if *body.first().unwrap_or(&b'?') != b'I' || q_idx != depth {
                            order_errs += 1;
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
        let inst_sec = t_inst.elapsed().as_secs_f64().max(1e-9);
        let inst_qps = actual_queries as f64 / inst_sec;
        let ov_pct = ((uninst_qps - inst_qps) / uninst_qps.max(1.0)) * 100.0;

        let s_ind = summarize_us(&mut indiv_us);
        let s_bat = summarize_us(&mut batch_us);
        let s_fr = summarize_us(&mut ttfr_us);
        let s_lr = summarize_us(&mut ttlr_us);

        println!(
            "  [#38 Audit] d={:<3} | {:<7} | {:>10.0} | {:>8.0} | {:>+4.1}% | {:>9.2} | {:>6.1}/{:>6.1}/{:>6.1}/{:>6.1}/{:>7.1} | {:>6.1}/{:>6.1}/{:>7.1} | {:>6.1}/{:>6.1} | {:>6.1}/{:>6.1}",
            depth,
            actual_queries,
            uninst_qps,
            inst_qps,
            ov_pct,
            amort_us,
            s_ind.p50_us,
            s_ind.p95_us,
            s_ind.p99_us,
            s_ind.p999_us,
            s_ind.max_us,
            s_bat.p50_us,
            s_bat.p99_us,
            s_bat.max_us,
            s_fr.p50_us,
            s_fr.p99_us,
            s_lr.p50_us,
            s_lr.p99_us,
        );

        if uninst_qps > best_uninst_qps {
            best_uninst_qps = uninst_qps;
        }
        if depth == 512 {
            d512_indiv = s_ind;
        }
        depth_notes.push(format!(
            "d={}:uninst={:.0}/inst={:.0}QPS(amort={:.2}us,indiv_p50={:.0}/p99={:.0}us,batch_p50={:.0}us)",
            depth, uninst_qps, inst_qps, amort_us, s_ind.p50_us, s_ind.p99_us, s_bat.p50_us
        ));
    }

    // Mid-pipeline error recovery checks across Parse (42P01), Bind (08P01 wrong param count), and Execute (23505 PK dup)!
    c.send_bind("", "p_sel", &[1], &[Some(&1i64.to_be_bytes())], &[0]).unwrap();
    c.send_execute("", 0).unwrap();
    c.send_parse("bad_pipe", "SELECT * FROM nonexistent_pipe_tbl", &[]).unwrap();
    c.send_bind("", "p_sel", &[1], &[Some(&2i64.to_be_bytes())], &[0]).unwrap();
    c.send_execute("", 0).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let err_rep = c.read_until_ready(true).unwrap();
    let parse_err_ok = err_rep.rows.len() == 1
        && err_rep.errors.len() == 1
        && err_rep.first_error().map(|e| e.sqlstate.as_str()) == Some("42P01")
        && err_rep.ready_state == b'I';

    c.send_bind("", "p_sel", &[1], &[Some(&1i64.to_be_bytes())], &[0]).unwrap();
    c.send_execute("", 0).unwrap();
    c.send_bind("", "p_sel", &[], &[], &[0]).unwrap();
    c.send_execute("", 0).unwrap();
    c.send_bind("", "p_sel", &[1], &[Some(&2i64.to_be_bytes())], &[0]).unwrap();
    c.send_execute("", 0).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let bind_rep = c.read_until_ready(true).unwrap();
    let bind_err_ok = bind_rep.rows.len() == 1
        && bind_rep.errors.len() == 1
        && bind_rep.first_error().map(|e| e.sqlstate.as_str()) == Some("08P01")
        && bind_rep.ready_state == b'I';

    c.send_parse("p_ins", "INSERT INTO pipe_t VALUES ($1, $2)", &[OID_INT8, OID_INT8]).unwrap();
    c.send_bind("", "p_ins", &[1, 1], &[Some(&1i64.to_be_bytes()), Some(&99i64.to_be_bytes())], &[0]).unwrap();
    c.send_execute("", 0).unwrap();
    c.send_bind("", "p_sel", &[1], &[Some(&2i64.to_be_bytes())], &[0]).unwrap();
    c.send_execute("", 0).unwrap();
    c.send_sync().unwrap();
    c.flush().unwrap();
    let exec_rep = c.read_until_ready(true).unwrap();
    let exec_err_ok = exec_rep.rows.is_empty()
        && exec_rep.errors.len() == 1
        && exec_rep.first_error().map(|e| e.sqlstate.as_str()) == Some("23505")
        && exec_rep.ready_state == b'I';

    let mid_err_ok = parse_err_ok && bind_err_ok && exec_err_ok;
    let post_ok = c
        .simple_query("SELECT 1;")
        .ok()
        .and_then(|r| r.text_cell(0, 0))
        .as_deref()
        == Some("1");

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let m = srv.metrics();
    c.terminate();
    srv.stop();
    cleanup_db(&db_path);

    ScenarioReport {
        id: 38,
        name: "Query Pipelining".into(),
        category: "protocol".into(),
        status: if order_errs == 0 && mid_err_ok && post_ok {
            Status::Pass
        } else {
            Status::Fail
        },
        elapsed_ms,
        primary_metric: format!(
            "peak {:.0} QPS (d=512 indiv p50={:.0}us)",
            best_uninst_qps, d512_indiv.p50_us
        ),
        p50_us: d512_indiv.p50_us,
        p95_us: d512_indiv.p95_us,
        p99_us: d512_indiv.p99_us,
        server_rss_mib: mib(m.rss_bytes),
        server_peak_rss_mib: mib(m.peak_rss_bytes),
        server_cpu_ms: (m.cpu_ms - cpu0).max(0.0),
        server_threads: m.threads,
        server_handles: m.handles_or_fds,
        details: format!(
            "orderErr={} midErrRec={} postOK={} | {}",
            order_errs,
            mid_err_ok,
            post_ok,
            depth_notes.join(" | ")
        ),
    }
}
