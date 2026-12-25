#![allow(dead_code)]
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default)]
pub struct ProcMetrics {
    pub rss_bytes: usize,
    pub peak_rss_bytes: usize,
    pub private_bytes: usize,
    pub cpu_ms: f64,
    pub user_cpu_ms: f64,
    pub sys_cpu_ms: f64,
    pub threads: u32,
    pub handles_or_fds: u32,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub voluntary_ctxt_switches: u64,
    pub nonvoluntary_ctxt_switches: u64,
    pub minflt: u64,
    pub majflt: u64,
}

#[cfg(windows)]
pub fn sample_process_metrics(pid: u32) -> ProcMetrics {
    use std::ffi::c_void;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const PROCESS_VM_READ: u32 = 0x0010;
    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;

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

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_pri: i32,
        tp_delta_pri: i32,
        dw_flags: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
        fn GetProcessTimes(
            process: *mut c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn GetProcessHandleCount(process: *mut c_void, count: *mut u32) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
        fn Thread32First(snap: *mut c_void, entry: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snap: *mut c_void, entry: *mut ThreadEntry32) -> i32;
    }

    let mut out = ProcMetrics::default();
    let handle = unsafe {
        let h = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
        if h.is_null() {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)
        } else {
            h
        }
    };
    if !handle.is_null() {
        let mut mc = ProcessMemoryCountersEx::default();
        mc.cb = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
        if unsafe { K32GetProcessMemoryInfo(handle, &mut mc, mc.cb) } != 0 {
            out.rss_bytes = mc.working_set_size;
            out.peak_rss_bytes = mc.peak_working_set_size;
            out.private_bytes = mc.private_usage;
        }
        let mut cr = FileTime::default();
        let mut ex = FileTime::default();
        let mut kr = FileTime::default();
        let mut us = FileTime::default();
        if unsafe { GetProcessTimes(handle, &mut cr, &mut ex, &mut kr, &mut us) } != 0 {
            let k100ns = ((kr.high as u64) << 32) | (kr.low as u64);
            let u100ns = ((us.high as u64) << 32) | (us.low as u64);
            out.sys_cpu_ms = k100ns as f64 / 10_000.0;
            out.user_cpu_ms = u100ns as f64 / 10_000.0;
            out.cpu_ms = out.sys_cpu_ms + out.user_cpu_ms;
        }
        let mut hcnt = 0u32;
        if unsafe { GetProcessHandleCount(handle, &mut hcnt) } != 0 {
            out.handles_or_fds = hcnt;
        }
        unsafe {
            CloseHandle(handle);
        }
    }

    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if !snap.is_null() && snap as isize != -1 {
        let mut te = ThreadEntry32 {
            dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
            cnt_usage: 0,
            th32_thread_id: 0,
            th32_owner_process_id: 0,
            tp_base_pri: 0,
            tp_delta_pri: 0,
            dw_flags: 0,
        };
        if unsafe { Thread32First(snap, &mut te) } != 0 {
            loop {
                if te.th32_owner_process_id == pid {
                    out.threads += 1;
                }
                if unsafe { Thread32Next(snap, &mut te) } == 0 {
                    break;
                }
            }
        }
        unsafe {
            CloseHandle(snap);
        }
    }
    out
}

#[cfg(unix)]
pub fn sample_process_metrics(pid: u32) -> ProcMetrics {
    let mut out = ProcMetrics::default();
    if let Ok(status) = std::fs::read_to_string(format!("/proc/{}/status", pid)) {
        let parse_kb = |s: &str| -> usize {
            s.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0)
                * 1024
        };
        let parse_u64 = |s: &str| -> u64 {
            s.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
        };
        for line in status.lines() {
            if line.starts_with("VmRSS:") {
                out.rss_bytes = parse_kb(line);
            } else if line.starts_with("VmHWM:") {
                out.peak_rss_bytes = parse_kb(line);
            } else if line.starts_with("RssAnon:") {
                out.private_bytes = parse_kb(line);
            } else if line.starts_with("Threads:") {
                out.threads = parse_u64(line) as u32;
            } else if line.starts_with("voluntary_ctxt_switches:") {
                out.voluntary_ctxt_switches = parse_u64(line);
            } else if line.starts_with("nonvoluntary_ctxt_switches:") {
                out.nonvoluntary_ctxt_switches = parse_u64(line);
            }
        }
    }
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid)) {
        if let Some(rparen) = stat.rfind(')') {
            let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
            // After comm: 0=state, 7=minflt, 9=majflt, 11=utime, 12=stime
            if fields.len() > 13 {
                out.minflt = fields[7].parse().unwrap_or(0);
                out.majflt = fields[9].parse().unwrap_or(0);
                let utime: u64 = fields[11].parse().unwrap_or(0);
                let stime: u64 = fields[12].parse().unwrap_or(0);
                out.user_cpu_ms = utime as f64 * 10.0;
                out.sys_cpu_ms = stime as f64 * 10.0;
                out.cpu_ms = out.user_cpu_ms + out.sys_cpu_ms;
            }
        }
    }
    if let Ok(io_txt) = std::fs::read_to_string(format!("/proc/{}/io", pid)) {
        for line in io_txt.lines() {
            if let Some(v) = line.strip_prefix("read_bytes:") {
                out.io_read_bytes = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("write_bytes:") {
                out.io_write_bytes = v.trim().parse().unwrap_or(0);
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(format!("/proc/{}/fd", pid)) {
        out.handles_or_fds = rd.count() as u32;
    }
    out
}

pub fn current_pid() -> u32 {
    std::process::id()
}

pub fn cleanup_db(base: &Path) {
    for suffix in ["", ".dtwal", ".dtdwb", ".dtspill", ".dtspill2", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{}", base.display(), suffix));
    }
}

pub fn total_db_disk_bytes(base: &Path) -> u64 {
    let mut total = 0u64;
    for suffix in ["", ".dtwal", ".dtdwb", ".dtspill", ".dtspill2", ".lock"] {
        let p = PathBuf::from(format!("{}{}", base.display(), suffix));
        if let Ok(m) = std::fs::metadata(&p) {
            total += m.len();
        }
    }
    total
}

pub fn mib(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

pub fn kib(bytes: isize) -> f64 {
    bytes as f64 / 1024.0
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LatencySummary {
    pub count: usize,
    pub p50_us: f64,
    pub p95_us: f64,
    pub p99_us: f64,
    pub p999_us: f64,
    pub max_us: f64,
}

pub fn summarize_us(samples: &mut [f64]) -> LatencySummary {
    if samples.is_empty() {
        return LatencySummary::default();
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let at = |pct: f64| -> f64 {
        let idx = (((samples.len() - 1) as f64) * pct).round() as usize;
        samples[idx.min(samples.len() - 1)]
    };
    LatencySummary {
        count: samples.len(),
        p50_us: at(0.50),
        p95_us: at(0.95),
        p99_us: at(0.99),
        p999_us: at(0.999),
        max_us: *samples.last().unwrap_or(&0.0),
    }
}

/// Deterministic fast SplitMix64 PRNG.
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

    /// 80/20 skewed key in `1..=n`.
    #[inline]
    pub fn skewed_id(&mut self, n: i64) -> i64 {
        let hot = (n / 10).max(1);
        if (self.next_u64() % 100) < 80 {
            1 + (self.range_u64(hot as u64) as i64)
        } else {
            1 + (self.range_u64(n as u64) as i64)
        }
    }
}
