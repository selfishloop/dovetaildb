# DovetailDB — Cross-Platform Validation Report (Phases 1–3 Complete)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.


## Executive Status Matrix (§23 Exit Criteria)

| Validation Area | Linux x64 | Windows x64 | Report |
|---|---|---|---|
| **P2 Revalidation (`4972a63`, 12× 22m)** | **PASS** (0 lost updates, -82.6% Peak RSS) | N/A (Linux glibc) | [P2_REVALIDATION_FINAL.md](P2_REVALIDATION_FINAL.md) |
| **Unified `dovetail-bench` CLI & Smart Diff (§4–§5)** | **PASS** | **PASS** | [BENCHMARK_PROFILES.md](BENCHMARK_PROFILES.md) |
| **Critical Correctness & Concurrency (§6)** | **PASS** (`0` lost updates, 35/35 cells) | **PASS** (`0` lost updates, 35/35 per-key exact; 512-retry cap hit under 64w single-key NTFS stress) | [CONCURRENCY_ANALYSIS.md](CONCURRENCY_ANALYSIS.md) |
| **Native Embedded API + Multi-Proc Lock + 18 Perf (§7)** | **PASS** (default + `MALLOC_ARENA_MAX=2`) | **PASS** | [EMBEDDED_VALIDATION.md](EMBEDDED_VALIDATION.md) |
| **Production C-ABI / FFI (`gcc -O3` / `MSVC /O2`, §8)** | **PASS** (`1.40M QPS`, `+10.3%` vs Rust; 21/22 + epoch literal note) | **PASS** (`1.03M QPS`; 21/22 + epoch literal note) | [C_ABI_VALIDATION.md](C_ABI_VALIDATION.md) |
| **Embedded Startup & Shutdown (Empty–10M, §9)** | **PASS** (cold `drop_caches=3` verified) | **PASS** (cold cache unverified on Windows, noted) | [EMBEDDED_STARTUP_SHUTDOWN.md](EMBEDDED_STARTUP_SHUTDOWN.md) |
| **Embedded vs SQLite (32 scenarios × 3 rounds, §10)** | **PASS** | **PASS** | [EMBEDDED_VS_SQLITE_LINUX.md](EMBEDDED_VS_SQLITE_LINUX.md) / [WINDOWS](EMBEDDED_VS_SQLITE_WINDOWS.md) |
| **Windows `WSAEADDRINUSE` Isolation & Reval (§11)** | N/A | **PASS** (`#35/#45/#49–#53` all PASS; `#32` isolated last) | [WINDOWS_REVALIDATION.md](WINDOWS_REVALIDATION.md) |
| **9-Driver Matrix + Persistent Narrow OIDs (§12)** | **PASS** (**9/9 drivers 100% PG18 parity**, 0 FAIL) | **PASS** (7/7 active drivers 100% parity; `psycopg3`/`libpq` `NOT RUN` due to missing `libpq.dll`) | [DRIVER_COMPATIBILITY_FINAL.md](DRIVER_COMPATIBILITY_FINAL.md) |
| **DovetailDB vs PostgreSQL 18 (15 scenarios, §15)** | **PASS** (DovetailDB wins **11/15**) | **PASS** (DovetailDB wins **10/15**) | [DOVETAIL_VS_POSTGRESQL_LINUX.md](DOVETAIL_VS_POSTGRESQL_LINUX.md) / [WINDOWS](DOVETAIL_VS_POSTGRESQL_WINDOWS.md) |
| **Native vs C-ABI vs PG Wire Overhead (§16)** | **PASS** (UDS `UNSUPPORTED`) | **PASS** (UDS `UNSUPPORTED`) | [NATIVE_VS_PGWIRE_OVERHEAD.md](NATIVE_VS_PGWIRE_OVERHEAD.md) |
| **CPU Scalability (§14)** | **PASS** (`4v` + `8v`; `16v`/`32v` `NOT RUN` quota) | **PASS** (`4v`; `8v/16v/32v` `NOT RUN` quota) | [CPU_SCALING_LINUX.md](CPU_SCALING_LINUX.md) / [WINDOWS](CPU_SCALING_WINDOWS.md) |
| **Linux Allocator CPU Scaling (§13)** | **PASS** (`4v` + `8v`: `arena_4` `-54.2%` RSS & `+1.1%` TPS) | N/A | [ALLOCATOR_SCALING_REPORT.md](ALLOCATOR_SCALING_REPORT.md) |
| **8-Hour Parallel Overnight Soak (§17)** | **DEFERRED** (scheduled for next session per user instruction) | **DEFERRED** | *Pending next run* |
| **24h / 48h Endurance Profiles** | **NOT RUN** (ready, awaits explicit approval) | **NOT RUN** | — |

## Open Technical Risks & Next Engineering Priorities (Ordered by Severity)

1. **Range Scan 10K Throughput vs PG18 (`0.16×` Linux / `0.13×` Windows):** Streaming 10,000 rows over PG Wire (`SELECT id, val WHERE id >= $1 AND id < $2`) takes ~`20.4 ms` vs PG18's `2.7 ms` — likely per-row `RowView`/wire serialization overhead or lack of batched socket writes on range scans. High-leverage optimization target.
2. **3-Table Star JOIN (`0.38×` Linux / `0.28×` Windows vs PG18):** Hash join build/probe allocation overhead compared to PG18's arena-allocated tuple slots.
3. **Concurrent Durable Write 32c (`0.64×` Linux / `0.74×` Windows vs PG18):** DovetailDB enforces strict Snapshot Isolation (`40001` First-Committer-Wins) vs PG18's `READ COMMITTED` row-wait locks; WAL group commit window tuning can narrow the gap without relaxing SI guarantees.
4. **Windows `c_abi_validation.c` Epoch Test Literal & `psycopg3`/`libpq` Windows DLL Path:** Update C test assertion to check PG 2000-01-01 epoch (`> 8e14`) and add PostgreSQL `bin` to Python's `os.add_dll_directory` on Windows.
5. **8-Hour Parallel Overnight Soak (§17):** Scheduled for tomorrow night to validate multi-hour Fixed + Growing + Mixed Stress memory/WAL/VersionStore stability on both Linux 4v and Windows 4v.
