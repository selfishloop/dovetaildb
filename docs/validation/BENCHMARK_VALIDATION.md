# DovetailDB — Benchmark Validation & Reliability Hardening Master Report

## Metadata
- **Base Git Commit:** `cee891c` (+ uncommitted validation hardening fixes verified across Windows x64 & Linux x64)
- **Build Profile:** `cargo build --release` (`opt-level = 3`, zero external Rust dependencies in workspace crates)
- **Hardware:** AMD Ryzen 7 7840HS (8C/16T), 15.3 GiB RAM (Windows host) / 7.4 GiB VM RAM (WSL2 Linux x64 container)
- **Operating Systems:**
  - Windows x64: `Microsoft Windows NT 10.0.26300.0` (bare-metal host)
  - Linux x64: `Linux 6.18.33.2-microsoft-standard-WSL2` (`rust:1-slim-bookworm` container on overlayfs)
- **Compiler Versions:** `rustc 1.99.0 (b940084d7 2026-09-28)` (Windows) / `rustc 1.100.1 (20ddd0171 2026-11-25)` (Linux Docker)
- **PostgreSQL Reference Version:** PostgreSQL `18` (`postgres:18-alpine`, `libpq 180004`)
- **Driver Versions Tested:** Python `psycopg 3.3.10`, Node.js `pg 8.23.1`, Go `pgx/v5 v5.7.4`, .NET `Npgsql 9.0.5.0`, Rust `tokio-postgres 0.7.19`, Rust `sqlx 0.8.6`, PostgreSQL `libpq 180004` (JDBC & PHP PDO: `NOT RUN`, runtimes absent; DBeaver `25.3.5`: partial manual verification)
- **Raw Telemetry Archive:** `docs/validation/raw/` (68 JSON/CSV files across Windows, Linux, and driver baseline/after runs)

---

## Executive Summary

This validation pass audited the entire 53-scenario DovetailDB PG Wire benchmark & reliability harness (`#29–#53`) with strict correctness-first discipline: **zero assertions weakened, zero unmeasured numbers fabricated, and every discovered flaw fixed at its engine/protocol root cause.**

### Validation Scorecard

| Workstream | Priority | Windows x64 | Linux x64 | Correctness Status | Detailed Report |
|---|---:|---|---|---|---|
| `#38` Pipeline Latency Audit | P0-1 | **PASS** (5 depths × 100K+) | **PASS** (5 depths × 100K+) | **FIXED** (removed `batch/depth` bug) | [PGWIRE_LATENCY_AUDIT.md](./PGWIRE_LATENCY_AUDIT.md) |
| `#47` Driver Compatibility Matrix | P0-2 | **PASS** (7/7 drivers = 100% PG18 parity) | `NOT RUN` (host drivers on Win) | **FIXED** (Npgsql `1→23`, `tokio-postgres` `17→23`, `sqlx` `20→22`) | [DRIVER_COMPATIBILITY.md](./DRIVER_COMPATIBILITY.md) |
| Linux x64 Validation | P0-3 | N/A | **PASS** (`72/72` unit + `24/24` harness) | **VERIFIED** (+ all 10 `/proc` metrics) | [WINDOWS_LINUX_COMPARISON.md](./WINDOWS_LINUX_COMPARISON.md) |
| `#53` Repeated Cancellation (10K) | P0-4 | **PASS** (`10,000/10,000` `57014`) | **PASS** (`10,000/10,000` `57014`) | **FIXED** (cancel hooks in all 6 query paths) | [CANCELLATION_STRESS.md](./CANCELLATION_STRESS.md) |
| `#48` Soak (`smoke` 15s, `quick` 5m) | P1-5 | **PASS** (`smoke` + `quick` Fixed & Growing) | **PASS** (`smoke` Fixed & Growing) | **FIXED** (`52.9×` RSS leak fix + `775×` range fix) | [SOAK_TEST_REPORT.md](./SOAK_TEST_REPORT.md) |
| `#48` Soak (`medium` 30m / `extended` 2h / `overnight` 8h / `endurance` 24h) | P1-5 | **`NOT RUN`** (scheduled below) | **`NOT RUN`** | Pending scheduled window | [SOAK_TEST_REPORT.md](./SOAK_TEST_REPORT.md) |
| `#51` Cancel During Checkpoint (1K) | P1-6 | **PASS** (`1,000/1,000` verified overlaps) | **PASS** (`1,000/1,000` verified overlaps) | **VERIFIED** (engine `checkpoint_in_progress` probe) | [CANCELLATION_STRESS.md](./CANCELLATION_STRESS.md) |
| `#50` High-Card GROUP BY Scaling | P1-7 | **PASS** (`10`..`1M` + 7 key types + `work_mem`) | **PASS** (`10`..`1M` + 7 key types + `work_mem`) | **VERIFIED** (`5M/10M` `NOT RUN`; spill=`UNSUPPORTED`) | [GROUP_BY_SCALING.md](./GROUP_BY_SCALING.md) |
| `#52` PG 18 Differential Regression | P1-8 | **PASS** (`12/12` live vs PG 18) | **PASS** (`12/12` live vs PG 18) | **PERMANENT** (`tests/pg_differential.rs`) | [REGRESSION_FINDINGS.md](./REGRESSION_FINDINGS.md) |
| `#49` Streaming Agg Regression (10r) | P1-9 | **PASS** (`4.05×` speed, `337.2×` ΔRSS) | **PASS** (`5.03×` speed, `193.2×` ΔRSS) | **VERIFIED** (median ± 95% CI, guard `< +0.7%`) | [REGRESSION_FINDINGS.md](./REGRESSION_FINDINGS.md) |

---

## Summary of Real Bugs Found & Fixed (Baseline → After → Delta)

| # | Defect Discovered | Severity | Baseline | After Fix | Delta |
|---:|---|---|---|---|---|
| 1 | `#38` reported `batch_elapsed / depth` (`2.6 µs`) as individual query latency | **P0 Audit** | Misleading `p50=2.6 µs` at `d=512` | 7 independent metrics: amort `2.78 µs`, real indiv E2E `p50=1,044.6 µs` / `p99=1,641.3 µs` | Honest latency separation |
| 2 | `.NET Npgsql 9.0` failed startup (`pg_type.typreceive`, `pg_proc.array_recv`, correlated `CASE` scalar subquery) | **P0 Protocol/SQL** | `1/23 PASS` | **`23/23 PASS`** (100% PG 18 parity) | `+22` checks |
| 3 | `tokio-postgres` & `sqlx` failed `COUNT(*)` (`OID_TEXT` instead of `OID_INT8`) & `INTEGER` (`OID_INT8` instead of `OID_INT4`) | **P0 Protocol** | `tokio-postgres 17/23`, `sqlx 20/22` | **`tokio-postgres 23/23`**, **`sqlx 22/22`** | `+8` checks |
| 4 | Unbounded `TxnManager::statuses` memory leak (`Committed` never pruned + read-only `SqlRowCursor` calling `abort()`) | **P0 Reliability / OOM** | Fixed 100K 5m soak: **`814.2 MiB` live / `1,218.5 MiB` peak** | **`15.4 MiB` live / `24.3 MiB` peak** (flat 300s) | **`-98.1%` (`52.9×` lower RSS)** |
| 5 | `Database::checkpoint()` did not call `VersionStore::gc()` | **P1 Memory** | `545.5 KiB` retained after `CHECKPOINT` | **`0 B`** retained after `CHECKPOINT` | `-100%` |
| 6 | `try_extract_pk_range()` missed `BinaryOp::And` (`WHERE id >= lo AND id <= hi`) | **P1 Perf** | Growing 1M soak: `61 ops/s`, `p50=465.1 ms` | **`47,307 ops/s`**, `p50=0.41 ms` | **`775×` higher throughput** |
| 7 | `PRAGMA key = value` syntax rejected by `dovetail-sql` parser; missing cancel checks in `stream.rs` scans | **P1 Control** | Silent `work_mem` ignore; non-cross-join queries uncancellable mid-scan | Bounded `16/64/256 MiB` `work_mem` guard + **`10,000/10,000`** cancels across all 6 query types | `100%` cancel + budget enforcement |

---

## Prioritized Open Technical Risks

1. **[HIGH — Integrity / Resource Limits] No Hash-Aggregate Spill-to-Disk (`#50`):**
   - `ORDER BY` supports external disk spill, but `GROUP BY` hash aggregation is strictly in-memory (`~274–301 B/group` on `INT64`, `~1.3 KiB/group` on `TEXT(256)`). Without configuring `PRAGMA work_mem = <bytes>`, multi-million-group queries can exhaust host RAM. `PRAGMA work_mem` now enforces controlled errors + clean session recovery, and defaults to `0` (unlimited) to preserve backwards compatibility.
2. **[MEDIUM — Concurrency / Durability] Long-Running Multi-Hour Soak (`8h` / `24h`) Not Yet Executed (`#48`):**
   - While 5-minute Fixed (14.8M ops) and Growing (14.1M ops) soaks ran completely flat (`15.4 MiB` and `98.2 MiB`), slow leaks on multi-hour timescales (e.g., B+Tree page fragmentation under sustained random `DELETE`/`INSERT`, or long-lived `Aborted` write-txn tombstones in `TxnManager::statuses`) require the scheduled 8h and 24h runs to rule out completely.
3. **[MEDIUM — Protocol / Persistence] PG `INT4`/`INT2`/`FLOAT4` Column Width Overrides Are In-Memory Only (`#47`):**
   - Because DovetailDB's storage layer stores all integers as 64-bit `Int64`, narrow PG OID overrides (`OID_INT4`, `OID_INT2`, `OID_FLOAT4`) are tracked in `PgWireServer`'s DDL registry for the server lifetime. After a server restart, tables created earlier report `OID_INT8` / `OID_FLOAT8` until recreated.
4. **[LOW — Protocol Coverage] Unverified Secondary Drivers & Auth Methods:**
   - PostgreSQL JDBC and PHP PDO PostgreSQL were `NOT RUN` due to missing local runtimes (`java`, `php`). PG Wire currently implements `trust` and `cleartext` password auth; `SCRAM-SHA-256` and TLS (`SSLRequest` currently declines with `'N'`) are not implemented.
5. **[LOW — Concurrency] Autocommit `read_only_snapshot()` Safety Window Under Extreme Write Bursts:**
   - `TxnManager::prune_committed()` keeps a `16,384`-commit safety window for unregistered `read_only_snapshot()` queries. A non-streaming read query lasting longer than 16,384 concurrent commits without an explicit `BEGIN` could observe a slightly newer commit as visible; registering long non-streaming queries as read-only snapshots would eliminate this edge case.

---

## Proposed Schedule for 8-Hour (`overnight`) & 24-Hour (`endurance`) Soak Tests

See full operational runbook in [SOAK_TEST_REPORT.md](./SOAK_TEST_REPORT.md#8-hour--24-hour-soak-test-schedule-proposal). Summary:

| Phase | Profile | Workload | Duration | Clients | Suggested Window | Command |
|---|---|---|---:|---:|---|---|
| **Stage 1 (Pre-flight)** | `medium` | Fixed 100K | 30 min | 32 | Weekday evening (attended) | `pgwire_bench --scenario 48 --soak-profile medium --soak-workload fixed --soak-clients 32 --telemetry-dir soak_out` |
| **Stage 2 (Gate)** | `extended` | Growing 1M | 2 hours | 32 | Weekday evening (semi-attended) | `pgwire_bench --scenario 48 --soak-profile extended --soak-workload growing --soak-clients 32 --telemetry-dir soak_out` |
| **Stage 3 (Overnight)** | `overnight` | Fixed 100K | **8 hours** | 32 | Overnight (`23:00 → 07:00`) | `pgwire_bench --scenario 48 --soak-profile overnight --soak-workload fixed --soak-clients 32 --telemetry-dir soak_out` |
| **Stage 4 (Endurance)** | `endurance` | Growing 1M | **24 hours** | 32 | Weekend (`Sat 09:00 → Sun 09:00`) | `pgwire_bench --scenario 48 --soak-profile endurance --soak-workload growing --soak-clients 32 --telemetry-dir soak_out` |
