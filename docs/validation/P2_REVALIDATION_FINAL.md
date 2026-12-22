# DovetailDB — P2 Revalidation Final Report (Correctness + Linux Allocator)

> **Status:** **PASS — All P0 Correctness, P1 Guarded Linux Allocator, and P2 12-Run Revalidation Acceptance Criteria Met**
> **Date:** 2026-12-21
> **Target Commits (Local `main`):**
> - `6fb7991` — `fix(txn): enforce atomic Snapshot Isolation on autocommit UPDATE, DELETE, UPSERT, and prepared UPDATE`
> - `aff952b` — `fix(sql,pgwire): strict TIMESTAMP/TIMESTAMPTZ parsing, JDBC seconds preservation, and PG18 parity`
> - `4972a63` — `perf(pgwire): add guarded Linux/glibc mallopt(M_ARENA_MAX=2) tuning for <=4 vCPU hosts`

---

## 1. Environment & Methodology

| Field | Value |
|---|---|
| **Git Commit** | `4972a63` (clean `git archive`, zero external dependencies added) |
| **Build Profile** | `cargo build --release --workspace` (`opt-level=3`, `codegen-units=1`, `panic=abort`) |
| **Compiler** | `rustc 1.99.0 (b940084d7 2026-09-28)` |
| **Cloud / VM** | GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4`, 4 vCPU Intel Xeon @ 2.60 GHz, 16 GiB RAM, 150 GB `pd-ssd`) |
| **OS / glibc / jemalloc** | Ubuntu 24.04 LTS (`Linux-7.0.0-1021-gcp-x86_64`), `GLIBC 2.39-0ubuntu8.13`, `libjemalloc2 5.3.0-2build1` |
| **PostgreSQL Reference** | `PostgreSQL 18.7 (Ubuntu 18.7-1.pgdg24.04+5)` |
| **Java JDBC Reference** | `PostgreSQL JDBC 42.7.5` (`postgresql-42.7.5.jar`, OpenJDK 21) |
| **Workload** | Fixed Dataset `100,000` rows, `32` concurrent PG Wire clients, 70% `SELECT` / 30% `UPDATE val = val + 1` (80/20 hot-key skew), `WAL + FULL` + doublewrite |
| **Run Structure** | Clean process + fresh DB copy per run: `5m warm-up + 15m measure + 60s idle + CHECKPOINT + 60s post-ckpt idle` (22 min/run × 4 profiles × 3 rounds = 12 runs) |
| **Retry Accounting** | Client retries SQLSTATE `40001` (`TxnAborted` / First-Committer-Wins) with exponential backoff (`yield → 100µs → 2ms`, max 256); full retry latency included in write latency |
| **Artifact Integrity** | **217 / 217 files verified (`SHA-256 OK`, 0 mismatches)** in `docs/validation/cloud/linux_p2_revalidation/` & `gs://dovetail-bench-4656e65b/benchmarks/linux_p2_revalidation/` |
| **VM Post-Test State** | `dovetail-bench-linux` cleanly **`TERMINATED`** (stopped, NOT deleted) |

---

## 2. Correctness Results (Strictly Separated from Performance)

### 2.1 Gate Verification Summary (`4972a63`)

| Correctness Gate | Scope | Result | Evidence |
|---|---|---|---|
| **Linux x64 Release Test Suite** | `cargo test --release --workspace` (incl. `concurrent_write_atomicity` 8/8, `timestamp_parsing` 3/3, `crash_fuzz_and_security` 8/8, `dovetail-pgwire` allocator guards 2/2) | **PASS** | `cargo_test_release.log` |
| **PostgreSQL 18.7 Live Differential** | 13 wire scenarios including `13_timestamp_and_timestamptz_parity` (`OID 1114` vs `1184`, `+00`/`+03:00`/`-05:00`, `22008`/`22007` invalid rejection) | **13 / 13 PASS** | `pg18_differential.log` |
| **Java JDBC (`42.7.5`) Compatibility** | Full 23-check matrix with `--password` auth; `#15 Timestamp` verified exact `2026-06-15 12:34:56.0` | **23 / 23 PASS** | `java_jdbc_dovetail.json` |
| **P1 Allocator Guard Verification** | Live startup `Allocator:` status verified across all 4 profiles (`--no-allocator-tuning`, `MALLOC_ARENA_MAX=2`, programmatic `mallopt`, `LD_PRELOAD` jemalloc) | **4 / 4 PASS** | `server_stdout.log` (all 12 runs) |
| **12-Run Soak Data Integrity** | **664,403,858 measured ops** / **266,218,001 committed UPDATEs** across 12 independent runs | **PASS** | `0` lost updates, `0` per-key mismatches, `0` errors, `12/12` `integrity_check=ok` |

### 2.2 Per-Run Correctness, Conflicts & Reopen Verification (All 12 Runs)

| Round / Profile | Committed UPDATEs | `40001` Conflicts | Client Retries | Conflict Rate | Unexpected Errors | `SUM(val)` Lost Updates | Per-Key Verified (`100K`) | Reopen `integrity_check` | Status |
|---|---:|---:|---:|---:|---:|---:|---:|---|---|
| R1 `P1_glibc_default` | 23,361,140 | 97,558 | 97,558 | 0.418% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| R2 `P1_glibc_default` | 22,146,237 | 96,214 | 96,214 | 0.434% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| R3 `P1_glibc_default` | 21,628,245 | 98,677 | 98,677 | 0.456% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| R1 `P2_env_arena_2` | 23,345,908 | 95,012 | 95,012 | 0.407% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| R2 `P2_env_arena_2` | 22,148,751 | 96,289 | 96,288* | 0.435% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| R3 `P2_env_arena_2` | 20,908,620 | 92,967 | 92,967 | 0.445% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| R1 `P3_prog_mallopt_2` | 22,750,263 | 94,354 | 94,354 | 0.415% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| R2 `P3_prog_mallopt_2` | 22,211,486 | 96,473 | 96,473 | 0.434% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| R3 `P3_prog_mallopt_2` | 21,205,755 | 94,184 | 94,184 | 0.444% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| R1 `P4_jemalloc` | 22,970,835 | 100,447 | 100,447 | 0.437% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| R2 `P4_jemalloc` | 22,439,307 | 100,108 | 100,108 | 0.446% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| R3 `P4_jemalloc` | 21,101,454 | 97,802 | 97,802 | 0.463% | **0** | **0** | **100,000 / 100,000 (0 err)** | `ok` | **PASS** |
| **TOTAL (12 runs)** | **266,218,001** | **1,160,085** | **1,160,084** | **0.436%** | **0** | **0** | **1,200,000 / 1,200,000** | **12 / 12 `ok`** | **PASS** |

*\*1 single in-flight `40001` conflict in `round2/P2_env_arena_2` coincided with the clean shutdown `stop` flag and exited the retry loop without retrying, as designed.*

---

## 3. Performance & Memory Results (`4972a63`, 3-Round Medians)

### 3.1 Allocator Comparison Table (3 Independent 22-Min Rounds Each)

| Profile | Server `Allocator:` Mode | Peak RSS (MiB) `[min–max]` | Live RSS (MiB) | Idle RSS (MiB) | Post-CKPT RSS (MiB) | TPS `[min–max]` | Read p99 (µs) | Write p99 (µs) | CPU/op (µs) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **`P1_glibc_default`** | `system default (disabled via --no-allocator-tuning)` | 134.41 `[130.75–138.55]` | 133.98 | 128.30 | 128.37 | 61,026 `[59,544–64,721]` | 356.5 | 2,449.9 | 33.72 |
| **`P2_env_arena_2`** | `system default (MALLOC_ARENA_MAX already set by user)` | **23.42** `[22.16–24.59]` | **23.39** | **23.07** | **23.10** | 61,824 `[58,143–64,679]` | 376.6 | 2,537.0 | 33.97 |
| **`P3_prog_mallopt_2`** | **`glibc mallopt(M_ARENA_MAX=2) [vCPUs=4]`** | **23.43** `[22.22–23.46]` | **23.43** | **23.12** | **23.14** | **61,440** `[58,726–63,498]` | **376.7** | **2,565.6** | **33.99** |
| **`P4_jemalloc`** | `system default (alternative allocator detected in LD_PRELOAD)` | 30.52 `[30.27–31.54]` | 24.43 | 19.96 | 20.02 | 62,205 `[58,477–63,727]` | 339.5 | 2,474.8 | 32.11 |

### 3.2 Programmatic `mallopt(M_ARENA_MAX, 2)` vs `MALLOC_ARENA_MAX=2` Equivalence

| Metric | `MALLOC_ARENA_MAX=2` (`P2`) | Programmatic `mallopt(M_ARENA_MAX, 2)` (`P3`) | Delta | Equivalence Verdict |
|---|---:|---:|---:|---|
| **Peak RSS** | 23.42 MiB | 23.43 MiB | `+0.01 MiB` (`+0.04%`) | **EQUIVALENT** |
| **Live RSS** | 23.39 MiB | 23.43 MiB | `+0.04 MiB` (`+0.17%`) | **EQUIVALENT** |
| **Post-Checkpoint RSS** | 23.10 MiB | 23.14 MiB | `+0.04 MiB` (`+0.17%`) | **EQUIVALENT** |
| **Sustained TPS** | 61,824 | 61,440 | `-384` (`-0.62%`) | **EQUIVALENT** |
| **Read p99** | 376.6 µs | 376.7 µs | `+0.1 µs` (`+0.03%`) | **EQUIVALENT** |
| **Write p99** | 2,537.0 µs | 2,565.6 µs | `+28.6 µs` (`+1.13%`) | **EQUIVALENT** |
| **CPU / op** | 33.97 µs | 33.99 µs | `+0.02 µs` (`+0.06%`) | **EQUIVALENT** |

### 3.3 Optimization Goal Attainment (`P3_prog_mallopt_2` vs `P1_glibc_default`)

| Criterion | Target | Measured (`4972a63`) | Status |
|---|---|---|---|
| **Peak RSS (Target / Ideal)** | `< 64 MiB` / `< 32 MiB` | **23.43 MiB** (`-82.57%` vs 134.41 MiB) | **PASS (Beats Ideal)** |
| **Post-CKPT RSS** | Bounded & low | **23.14 MiB** (`-81.97%` vs 128.37 MiB) | **PASS** |
| **Throughput Delta** | Max `-5%` loss | **`+0.68%`** (`61,440` vs `61,026` TPS) | **PASS** |
| **Read p99 Delta** | Max `+10%` | **`+5.67%`** (`376.7` vs `356.5 µs`) | **PASS** |
| **Write p99 Delta** | Max `+10%` | **`+4.72%`** (`2,565.6` vs `2,449.9 µs`) | **PASS** |
| **CPU / op Delta** | Minimal | **`+0.80%`** (`33.99` vs `33.72 µs/op`) | **PASS** |
| **Zero External Dependencies** | `Cargo.toml` untouched | Verified (direct `extern "C" fn mallopt`) | **PASS** |
| **Embedded Core Untouched** | No `mallopt` in `dovetail-db` | Verified (`dovetail-pgwire/src/main.rs` only) | **PASS** |

---

## 4. Comparison vs Preserved Diagnostic Baseline (`a3854d2`)

> **Important Note:** Prior commit `a3854d2` (`docs/validation/cloud/linux_mem_invest/`) exhibited the autocommit UPDATE lost-update defect (4–25 lost updates per ~11.5M updates) and is retained strictly as a **diagnostic baseline**, never mixed into valid benchmark claims.

| Metric (3-Round Median, Linux 4 vCPU) | Diagnostic Baseline `a3854d2` (`C_arena_2`) | Revalidated `4972a63` (`P3_prog_mallopt_2`) | Change |
|---|---:|---:|---|
| **Correctness (`lost_updates`)** | 4–25 lost updates (FAIL) | **0 / 266,218,001** (PASS) | **Fixed at root cause** |
| **Per-Key Validation (`100K`)** | Not checked | **1,200,000 / 1,200,000 exact** | **Added & verified** |
| **Java JDBC `#15 Timestamp`** | FAIL (`12:34:00.0`) | **PASS (`12:34:56.0`, 23/23)** | **Fixed + PG 18 13/13** |
| **Peak RSS (MiB)** | 34.01 MiB | **23.43 MiB** | **-31.1%** |
| **Post-CKPT RSS (MiB)** | 27.12 MiB | **23.14 MiB** | **-14.7%** |
| **Sustained TPS** | 37,433 TPS | **61,440 TPS** | **+64.1%** *(+91.5% vs `a3854d2` default glibc 32,077 TPS)* |

*(The large throughput jump from `a3854d2` to `4972a63` came from eliminating 32-thread `VersionStore::gc` 64-shard write-lock thundering herds via CAS gating and skipping unnecessary rightmost-leaf latch attempts on UPDATE.)*

---

## 5. Charts & Raw Artifacts

- RSS Comparison Chart: [p2_rss_comparison.svg](file:///D:/Vibeprojects/dovetaildb/docs/validation/cloud/linux_p2_revalidation/charts/p2_rss_comparison.svg)
- Throughput & p99 Comparison Chart: [p2_tps_latency_comparison.svg](file:///D:/Vibeprojects/dovetaildb/docs/validation/cloud/linux_p2_revalidation/charts/p2_tps_latency_comparison.svg)
- Raw Telemetry, Summaries, `/proc` Snapshots & Manifest (`217/217 SHA-256 OK`): [linux_p2_revalidation/](file:///D:/Vibeprojects/dovetaildb/docs/validation/cloud/linux_p2_revalidation/)
- GCS Archive: `gs://dovetail-bench-4656e65b/benchmarks/linux_p2_revalidation/`

---

## 6. Known Limitations & Next Phase

- **Scope of P1 Default Tuning:** Programmatic `mallopt(M_ARENA_MAX, 2)` is currently enabled ONLY for standalone `dovetail-pgwire` on Linux/glibc hosts with `<= 4` vCPUs. Hosts with `> 4` vCPUs keep the system default until measured in the upcoming **8/16 vCPU Allocator & CPU Scaling** study.
- **Next Phase:** Proceed with the saved [Complete Cross-Platform Validation Plan](file:///C:/Users/Serkan/.gemini/antigravity/brain/a5743b46-493d-4184-bb7a-e41e12825cdd/complete_cross_platform_validation_plan.md) (Smart `dovetail-bench` CLI profiles, Embedded Rust + C-ABI FFI, Startup/Shutdown, SQLite, Windows `WSAEADDRINUSE` revalidation, 9-driver matrix + metadata persistence, PG 18 comparison, 8/16 vCPU scaling, and parallel 8-hour overnight soak).
