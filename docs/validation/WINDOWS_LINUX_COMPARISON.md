# P0-3 — Windows x64 vs Linux x64 Validation Report (`WINDOWS_LINUX_COMPARISON.md`)

## Metadata
- **Git Commit:** `cee891c` (+ validation hardening fixes — identical source tree on both platforms)
- **Build Profile:** `cargo build --release` (`opt-level = 3`)
- **Hardware:** AMD Ryzen 7 7840HS (8C / 16 logical CPUs)
- **Operating Systems & Compilers:**
  - **Windows x64 (Bare-Metal Host):** `Microsoft Windows NT 10.0.26300.0`, 15.3 GiB RAM, NTFS, `rustc 1.99.0 (b940084d7 2026-09-28)`
  - **Linux x64 (Docker WSL2 Container):** `Linux 6.18.33.2-microsoft-standard-WSL2` (`rust:1-slim-bookworm`), 7.4 GiB VM RAM, `overlay` on ext4 virtual disk, `rustc 1.100.1 (20ddd0171 2026-11-25)`
- **PostgreSQL Reference Version:** `postgres:18-alpine` (`127.0.0.1:5432` shared loopback namespace on Linux; `127.0.0.1:15432` on Windows)
- **Raw Files:** `docs/validation/raw/windows/` and `docs/validation/raw/linux/`

> **Important Methodological Note:** Windows x64 ran bare-metal on NTFS while Linux x64 ran inside a WSL2 Hyper-V VM (`overlay` filesystem over virtual ext4). Therefore, Windows and Linux results are reported in **separate tables** below and are **NOT** presented as a bare-metal OS performance head-to-head.

---

## 1. Test Suite Parity

| Suite | Windows x64 | Linux x64 (Docker WSL2) |
|---|---:|---:|
| `cargo test --workspace` | **72/72 PASS** | **72/72 PASS** (incl. live PG 18 `pg_differential`) |
| PG Wire Harness (`#29–#46, #48 smoke, #49–#53`) | **25/25 PASS** | **25/25 PASS** |

---

## 2. Windows x64 Benchmark Table (Bare-Metal, NTFS)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Thr / Hnd |
|---:|---|---|---:|---|---:|---:|---:|---:|
| #29 | Connection Latency | PASS | 120.5 ms | p50=500 µs (1st=5,329 µs) | 499.5 µs | 696.6 µs | 5.8 / 5.8 MiB | 4 / 76 |
| #30 | Connection Storm | PASS | 274.2 ms | peak 6,042 conn/s (err=0) | 18.4 ms | 29.1 ms | 6.8 / 7.5 MiB | 4 / 76 |
| #31 | Idle Connection Memory | PASS | 8,517.4 ms | 57.8 KiB/conn (idleCPU=0.00%) | — | — | 33.5 / 33.5 MiB | 504 / 2074 |
| #32 | Connection Churn (2,000) | PASS | 539.2 ms | 3,709 conn/s (thr d=+0, hnd d=+1) | 1,072.6 µs | 1,924.1 µs | 7.2 / 7.4 MiB | 4 / 75 |
| #33 | Session Isolation (32c) | PASS | 9.7 ms | 32 sessions, leaks=0 | — | — | 6.7 / 8.7 MiB | 4 / 75 |
| #34 | Native vs PG Wire | PASS | 1,553.3 ms | PG p50=33.3 µs (+33.1 µs vs nat) | 33.3 µs | 102.6 µs | 5.7 / 5.7 MiB | 5 / 77 |
| #35 | Prepared PK Lookup | PASS | 894.9 ms | 22,348 QPS (nat 1,228,811) | 37.5 µs | 116.2 µs | 10.3 / 10.3 MiB | 5 / 77 |
| #36 | Simple vs Extended | PASS | 1,332.6 ms | simp=469 ext=475 reuse=386 ms | 34.8 µs | 105.5 µs | 7.7 / 15.8 MiB | 5 / 78 |
| #37 | Text vs Binary (50K rows) | PASS | 159.7 ms | txt=55 MB/s, bin=83 MB/s | — | — | 12.1 / 12.1 MiB | 5 / 78 |
| #38 | Query Pipelining (d=512) | PASS | 11,698.0 ms | 359,311 QPS uninst (indiv p50=1,045 µs) | 1,044.6 µs | 1,641.3 µs | 6.8 / 8.0 MiB | 5 / 78 |
| #39 | Concurrent Readers | PASS | 17,841.4 ms | peak 173,126 QPS @32c | 111.2 µs | 975.5 µs | 10.3 / 19.4 MiB | 4 / 74 |
| #40 | Concurrent Writers | PASS | 12,123.2 ms | peak 40,221 TPS @64w (reopen OK) | 1,533.8 µs | 2,698.6 µs | 19.9 / 24.0 MiB | 4 / 75 |
| #41 | Mixed OLTP (80/10/5/5) | PASS | 4,007.3 ms | 51,162 ops/s (16c) | 60.2 µs | 108.0 µs | 10.1 / 12.2 MiB | 4 / 76 |
| #42 | Slow Client Backpressure | PASS | 6,884.3 ms | fastQPS 172K→174K, p99 +1.6% | 108.3 µs | 967.1 µs | 17.0 / 19.5 MiB | 4 / 74 |
| #43 | Large Result Streaming | PASS | 209.9 ms | 98 MB/s (TTFR=0.6 ms) | 574.9 µs | — | 17.0 / 19.3 MiB | 5 / 77 |
| #44 | Transaction Disconnect | PASS | 472.7 ms | 200 aborts + 50 postCmt, atomic OK | — | — | 6.3 / 6.3 MiB | 4 / 76 |
| #45 | Protocol Error Recovery | PASS | 9.1 ms | 9/9 checks passed | — | — | 6.4 / 6.4 MiB | 5 / 80 |
| #46 | Query Cancellation | PASS | 154.1 ms | cancel 1.6 ms (`57014`) | 1,594.0 µs | — | 6.2 / 8.1 MiB | 5 / 77 |
| #48 | Soak `smoke` Fixed 100K (32c) | PASS | 15,023.9 ms | 42,331 ops/s (`0` err, `ic=OK`) | 112.4 µs | 3,531.0 µs | 14.4 / 19.6 MiB | 4 / 76 |
| #48 | Soak `smoke` Growing 1M (32c) | PASS | 15,015.3 ms | 47,307 ops/s (`0` err, `ic=OK`) | 413.7 µs | 2,498.0 µs | 74.0 / 92.8 MiB | 4 / 75 |
| #49 | Stream vs Mat Agg (10r) | PASS | 13,082.8 ms | Mat 320.1M (363ms) vs Strm 6.2M (90ms) | 1,335.9 µs | — | 6.2 / 320.1 MiB | 5 / 77 |
| #50 | High-Card GROUP BY (1M) | PASS | 9,444.0 ms | 1,000,000g in 762 ms (~301 B/g) | — | — | 292.1 / 292.1 MiB | — |
| #51 | Cancel During Ckpt (1,000) | PASS | 3,822.2 ms | 1,000/1,000 overlaps (p99=2.22 ms) | 1,289.9 µs | 2,215.9 µs | 8.7 / 10.7 MiB | 4 / 76 |
| #52 | PG 18 Wire Trace Diff | PASS | ~40 ms | 12/12 traces identical to PG 18 | — | — | — | — |
| #53 | Repeated Cancel (10,000) | PASS | 63,494.2 ms | 10,000/10,000 `57014` (p99=6.99 ms) | 1,196.7 µs | 6,994.5 µs | 27.4 / 32.5 MiB | 1 / 74 |

---

## 3. Linux x64 Benchmark Table (Docker WSL2 Container, `overlay`/ext4)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv VmRSS / VmHWM | Thr / FDs |
|---:|---|---|---:|---|---:|---:|---:|---:|
| #29 | Connection Latency | PASS | 121.1 ms | p50=532 µs (1st=1,039 µs) | 532.1 µs | 789.0 µs | 4.6 / 4.6 MiB | 2 / 8 |
| #30 | Connection Storm | PASS | 335.0 ms | peak 3,644 conn/s (err=0) | 17.6 ms | 38.0 ms | 5.3 / 5.3 MiB | 2 / 8 |
| #31 | Idle Connection Memory | PASS | 8,606.9 ms | 53.3 KiB/conn (idleCPU=0.00%) | — | — | 29.7 / 29.7 MiB | 501 / 1008 |
| #32 | Connection Churn (2,000) | PASS | 481.2 ms | 4,156 conn/s (thr d=+0, fd d=+0) | 878.8 µs | 1,599.8 µs | 5.3 / 5.3 MiB | 1 / 8 |
| #33 | Session Isolation (32c) | PASS | 26.0 ms | 32 sessions, leaks=0 | — | — | 6.7 / 6.7 MiB | 2 / 8 |
| #34 | Native vs PG Wire | PASS | 3,708.1 ms | PG p50=85.5 µs (+85.4 µs vs nat) | 85.5 µs | 146.1 µs | 4.8 / 4.8 MiB | 2 / 9 |
| #35 | Prepared PK Lookup | PASS | 1,967.0 ms | 10,168 QPS (nat 1,524,374) | 92.6 µs | 163.3 µs | 9.1 / 9.1 MiB | 2 / 9 |
| #36 | Simple vs Extended | PASS | 3,064.0 ms | simp=1049 ext=1078 reuse=937 ms | 86.8 µs | 153.4 µs | 15.1 / 15.1 MiB | 2 / 10 |
| #37 | Text vs Binary (50K rows) | PASS | 138.8 ms | txt=62 MB/s, bin=94 MB/s | — | — | 10.9 / 10.9 MiB | 2 / 10 |
| #38 | Query Pipelining (d=512) | PASS | 23,353.9 ms | **454,565 QPS** uninst (indiv p50=826 µs) | 826.3 µs | 1,307.7 µs | 6.8 / 6.8 MiB | 2 / 10 |
| #39 | Concurrent Readers | PASS | 16,178.1 ms | **peak 568,213 QPS @16c** | 25.3 µs | 61.5 µs | 12.9 / 15.5 MiB | 1 / 7 |
| #40 | Concurrent Writers | PASS | 12,212.8 ms | peak 10,952 TPS @64w (reopen OK) | 6,123.1 µs | 9,002.2 µs | 14.4 / 15.0 MiB | 1 / 8 |
| #41 | Mixed OLTP (80/10/5/5) | PASS | 4,004.1 ms | 19,549 ops/s (16c) | 110.2 µs | 173.3 µs | 8.5 / 8.5 MiB | 2 / 7 |
| #42 | Slow Client Backpressure | PASS | 6,508.6 ms | fastQPS 518K→530K, p99=193.5 µs | 54.8 µs | 193.5 µs | 16.7 / 16.9 MiB | 1 / 7 |
| #43 | Large Result Streaming | PASS | 214.3 ms | 98 MB/s (TTFR=0.3 ms) | 327.0 µs | — | 15.3 / 17.7 MiB | 2 / 9 |
| #44 | Transaction Disconnect | PASS | 457.8 ms | 200 aborts + 50 postCmt, atomic OK | — | — | 5.3 / 5.3 MiB | 2 / 8 |
| #45 | Protocol Error Recovery | PASS | 13.4 ms | 9/9 checks passed | — | — | 5.5 / 5.5 MiB | 3 / 10 |
| #46 | Query Cancellation | PASS | 151.3 ms | cancel **0.9 ms** (`57014`) | 852.1 µs | — | 6.8 / 6.8 MiB | 2 / 9 |
| #48 | Soak `smoke` Fixed 100K (32c) | PASS | 15,026.4 ms | 17,456 ops/s (`0` err, `ic=OK`) | 136.8 µs | 7,986.9 µs | 13.7 / 15.7 MiB | 1 / 8 |
| #48 | Soak `smoke` Growing 1M (32c) | PASS | 15,029.9 ms | 23,443 ops/s (`0` err, `ic=OK`) | 288.3 µs | 7,286.5 µs | 48.6 / 50.8 MiB | 1 / 8 |
| #49 | Stream vs Mat Agg (10r) | PASS | 11,337.8 ms | Mat 318.1M (452ms) vs Strm 5.4M (90ms) | 758.4 µs | — | 5.4 / 318.1 MiB | 2 / 9 |
| #50 | High-Card GROUP BY (1M) | PASS | 7,790.2 ms | 1,000,000g in 919 ms (~274 B/g) | — | — | 265.5 / 265.5 MiB | — |
| #51 | Cancel During Ckpt (1,000) | PASS | 2,038.5 ms | 1,000/1,000 overlaps (**p99=0.71 ms**) | 495.1 µs | 713.8 µs | 7.7 / 7.7 MiB | 3 / 8 |
| #52 | PG 18 Wire Trace Diff | PASS | 35.2 ms | **10/10** (+12/12 test) identical to PG 18 | — | — | 5.3 / 5.3 MiB | 2 / 8 |
| #53 | Repeated Cancel (10,000) | PASS | 53,296.3 ms | 10,000/10,000 `57014` (p99=4.64 ms) | 633.3 µs | 4,638.9 µs | 27.0 / 27.0 MiB | 1 / 7 |

---

## 4. Linux `/proc/<pid>` 10-Metric Kernel Telemetry (Live `#48` Fixed 100K, 32 Clients)

Captured directly from `/proc/21553/{status,fd,stat,io}` ([linux_proc_telemetry.txt](./raw/linux/linux_proc_telemetry.txt)):

| Metric | Source | `t = 4s` | `t = 12s` (`Δ 8s`) | Assessment |
|---|---|---:|---:|---|
| **VmRSS** | `/proc/<pid>/status` | 11,932 kB (11.65 MiB) | 13,332 kB (13.02 MiB) | Bounded, flat |
| **VmHWM** (Peak RSS) | `/proc/<pid>/status` | 11,932 kB (11.65 MiB) | 13,332 kB (13.02 MiB) | Zero spike |
| **Private Memory (`RssAnon`)** | `/proc/<pid>/status` | 7,608 kB (7.43 MiB) | 9,008 kB (8.80 MiB) | Bounded heap |
| **Open File Descriptors** | `/proc/<pid>/fd` | 73 | 73 (`Δ = 0`) | Zero FD leak |
| **Thread Count** | `/proc/<pid>/status` | 34 | 34 (`Δ = 0`) | 1 accept + 33 sessions |
| **User CPU (`utime`)** | `/proc/<pid>/stat` | 196 ticks (1.96 s) | 593 ticks (5.93 s) | `3.97 s` in 8s |
| **System CPU (`stime`)** | `/proc/<pid>/stat` | 539 ticks (5.39 s) | 1,696 ticks (16.96 s) | `11.57 s` (WSL2 socket + fsync) |
| **Physical Read / Write Bytes** | `/proc/<pid>/io` | `0 B` / `22,233,088 B` | `0 B` / `39,518,208 B` | 100% cache hit reads, `16.5 MiB` WAL writes |
| **Context Switches (vol / invol)** | `/proc/<pid>/status` | `10` / `1` (main thread) | `10` / `1` (main thread) | Idle accept loop |
| **Page Faults (`minflt` / `majflt`)** | `/proc/<pid>/stat` | `2,048` / `0` | `2,599` / `0` | **0 major page faults** |

---

## 5. Platform Architectural Differences Audited

| Subsystem | Windows x64 Behavior | Linux x64 Behavior | Audit Result |
|---|---|---|---|
| **Socket Backlog** | `ws2_32` raw `listen(SOMAXCONN = 0x7fffffff)` | POSIX `listen(2048)` (clamped by `somaxconn`) | Both passed `#30` 250-conn storm with `0` errors |
| **`TCP_NODELAY`** | Enabled on both server & client | Enabled on both server & client | Single-query latency free of Nagle 40ms/200ms stalls |
| **File Locking** | `LockFileEx` exclusive/shared lock on `.dtlock` | `flock(LOCK_EX \| LOCK_NB)` on `.dtlock` | Verified in `lockfile::tests` on both OSes |
| **`fsync` / `fdatasync`** | NTFS `FlushFileBuffers` (`~0.8–1.5 ms` group commit) | WSL2 virtual ext4 `fdatasync` (`~2.0–6.0 ms` under 64w) | Durability verified via reopen on `#40`, `#48`, `#51` |
| **Thread Scheduling & Timers** | Windows 15.6 ms default timer tick impacts `sleep(3ms)` in `#53` (`p50=1.20 ms`) | Linux high-res hrtimers yield faster cancel response (`p50=0.63 ms`, `#51 p99=0.71 ms`) | Both <7 ms p99 on 10K cancellations |
| **Memory Allocator & RSS** | Windows Heap releases freed working set rapidly (`postClose=6.6 MiB` in `#31`) | glibc `malloc` retains per-thread arenas slightly longer (`postClose=14.5 MiB` in `#31`, `fd=8` reclaimed) | Distinguished allocator retention from real leaks |
| **WAL / Doublewrite / Checkpoint** | Doublewrite `.dtdwb` + alternating MetaHeader A/B; reopen `7–17 ms` | Same format; reopen `0.2–0.3 ms` on Linux ext4/overlay | Deep `PRAGMA integrity_check = OK` on both |
