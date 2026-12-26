use std::path::{Path, PathBuf};

/// `sum` of BIGINT is NUMERIC, as in PostgreSQL. SQLite gives the same number as an integer.
pub fn whole(value: &dovetail_common::Value) -> i64 {
    match value {
        dovetail_common::Value::Int64(n) => *n,
        dovetail_common::Value::Decimal(d) => d.to_i64().expect("a sum in the range of BIGINT"),
        other => panic!("not a number: {other:?}"),
    }
}

#[derive(Debug, Clone)]
pub struct WorkerResult {
    pub elapsed_ms: f64,
    pub aux_ms: f64, // optional secondary time (e.g. close+checkpoint, query time, post-vacuum scan)
    pub ops: u64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub disk_bytes: u64,
    pub live_rss_bytes: usize,
    pub peak_rss_bytes: usize,
    pub note: String,
}

impl WorkerResult {
    pub fn emit(&self, scenario: &str, engine: &str) {
        let safe_note = self.note.replace('|', "/").replace('\n', " ");
        println!(
            "HARNESS_RESULT|{}|{}|{:.3}|{:.3}|{}|{:.4}|{:.4}|{:.4}|{}|{}|{}|{}",
            scenario,
            engine,
            self.elapsed_ms,
            self.aux_ms,
            self.ops,
            self.p50_ms,
            self.p95_ms,
            self.p99_ms,
            self.disk_bytes,
            self.live_rss_bytes,
            self.peak_rss_bytes,
            safe_note
        );
    }

    pub fn parse(stdout: &str) -> Option<Self> {
        let line = stdout.lines().find(|l| l.starts_with("HARNESS_RESULT|"))?;
        let p: Vec<&str> = line.split('|').collect();
        if p.len() < 13 {
            return None;
        }
        Some(Self {
            elapsed_ms: p[3].parse().ok()?,
            aux_ms: p[4].parse().ok()?,
            ops: p[5].parse().ok()?,
            p50_ms: p[6].parse().ok()?,
            p95_ms: p[7].parse().ok()?,
            p99_ms: p[8].parse().ok()?,
            disk_bytes: p[9].parse().ok()?,
            live_rss_bytes: p[10].parse().ok()?,
            peak_rss_bytes: p[11].parse().ok()?,
            note: p[12..].join("|"),
        })
    }
}

#[cfg(windows)]
pub fn current_process_memory() -> (usize, usize, usize) {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }

    let mut c = ProcessMemoryCountersEx::default();
    c.cb = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    if ok != 0 {
        (c.working_set_size, c.peak_working_set_size, c.private_usage)
    } else {
        (0, 0, 0)
    }
}

#[cfg(unix)]
pub fn current_process_memory() -> (usize, usize, usize) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return (0, 0, 0);
    };
    let mut rss = 0usize;
    let mut hwm = 0usize;
    let mut anon = 0usize;
    for line in status.lines() {
        let parse_kb = |s: &str| -> usize {
            s.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0)
                * 1024
        };
        if line.starts_with("VmRSS:") {
            rss = parse_kb(line);
        } else if line.starts_with("VmHWM:") {
            hwm = parse_kb(line);
        } else if line.starts_with("RssAnon:") {
            anon = parse_kb(line);
        }
    }
    (rss, hwm, anon)
}

pub fn total_db_disk_bytes(base: &Path) -> u64 {
    let mut total = 0u64;
    for suffix in ["", ".dtwal", ".dtdwb", ".dtspill", ".dtspill2", ".lock", "-wal", "-shm", "-journal"] {
        let p = PathBuf::from(format!("{}{}", base.display(), suffix));
        if let Ok(m) = std::fs::metadata(&p) {
            total += m.len();
        }
    }
    total
}

pub fn cleanup_db(base: &Path) {
    for suffix in ["", ".dtwal", ".dtdwb", ".dtspill", ".dtspill2", ".lock", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{}", base.display(), suffix));
    }
}

pub fn harness_p99_scale() -> usize {
    std::env::var("HARNESS_P99_SCALE")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1)
}

pub fn harness_sqlite_page_size() -> usize {
    std::env::var("HARNESS_SQLITE_PAGE_SIZE")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(4096)
}

pub fn harness_sqlite_cache_equal_total() -> bool {
    std::env::var("HARNESS_SQLITE_CACHE_MODE")
        .map(|s| s != "per-conn")
        .unwrap_or(true)
}

pub fn harness_sqlite_writer_app_mutex() -> bool {
    std::env::var("HARNESS_SQLITE_WRITER_MODE")
        .map(|s| s == "app-mutex")
        .unwrap_or(false)
}

pub fn mib_usize(b: usize) -> f64 {
    b as f64 / (1024.0 * 1024.0)
}

pub fn mib_u64(b: u64) -> f64 {
    b as f64 / (1024.0 * 1024.0)
}

pub fn os_label() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

pub fn cpu_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Deterministic fast SplitMix64 PRNG (reproducible across Windows & Linux).
#[derive(Clone)]
pub struct Rng64(u64);

impl Rng64 {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    #[inline]
    pub fn range_u64(&mut self, bound: u64) -> u64 {
        if bound <= 1 {
            return 0;
        }
        self.next_u64() % bound
    }

    /// 80/20 hot-cold Zipfian-like skewed key in `1..=n` (80% traffic hits 10% hot keys).
    #[inline]
    pub fn skewed_id(&mut self, n: i64) -> i64 {
        let hot = (n / 10).max(1);
        if (self.next_u64() % 100) < 80 {
            1 + (self.range_u64(hot as u64) as i64)
        } else {
            1 + (self.range_u64(n as u64) as i64)
        }
    }

    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = self.range_u64((i + 1) as u64) as usize;
            slice.swap(i, j);
        }
    }
}

pub fn percentiles_ms(samples: &mut [f64]) -> (f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let at = |pct: f64| -> f64 {
        let idx = (((samples.len() - 1) as f64) * pct).round() as usize;
        samples[idx.min(samples.len() - 1)]
    };
    (at(0.50), at(0.95), at(0.99))
}

pub fn median_f64(mut vals: Vec<f64>) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        (vals[mid - 1] + vals[mid]) / 2.0
    }
}

/// Returns `(p25, median, p75)` for dispersion/IQR reporting across multi-round runs.
pub fn iqr_f64(mut vals: Vec<f64>) -> (f64, f64, f64) {
    if vals.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let at = |pct: f64| -> f64 {
        let idx = (((vals.len() - 1) as f64) * pct).round() as usize;
        vals[idx.min(vals.len() - 1)]
    };
    let med = if vals.len() % 2 == 1 {
        vals[vals.len() / 2]
    } else {
        (vals[vals.len() / 2 - 1] + vals[vals.len() / 2]) / 2.0
    };
    (at(0.25), med, at(0.75))
}
