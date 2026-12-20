# P1-8 & P1-9 — Differential Regression Suite, Streaming Aggregation CI & Findings Ledger (`REGRESSION_FINDINGS.md`)

## Metadata
- **Git Commit:** `cee891c` (+ permanent regression tests & root-cause fixes)
- **Build Profile:** `--release` (`opt-level = 3`) for benchmarks; `cargo test --workspace` for automated regression gates
- **Hardware:** AMD Ryzen 7 7840HS (8C/16T), 15.3 GiB RAM (Windows host) / 7.4 GiB VM RAM (Linux WSL2 container)
- **Operating Systems / Compilers:** Windows `10.0.26300.0` (`rustc 1.99.0`) and Linux `6.18.33.2-microsoft-standard-WSL2` (`rustc 1.100.1`)
- **PostgreSQL Reference Version:** PostgreSQL `18` (`postgres:18-alpine`)
- **Raw Data:** [windows/streaming_49_rounds.csv](./raw/windows/streaming_49_rounds.csv), [linux/streaming_49_rounds.csv](./raw/linux/streaming_49_rounds.csv), [win_49_10r.json](./raw/windows/win_49_10r.json), [linux_49_10r.json](./raw/linux/linux_49_10r.json)

---

## 1. P1-8 — `#52` Permanent PostgreSQL 18 Differential Regression Suite

Created permanent integration test [crates/dovetail-pgwire/tests/pg_differential.rs](../../crates/dovetail-pgwire/tests/pg_differential.rs), automatically executed by `cargo test -p dovetail-pgwire` and `cargo test --workspace`:
- **Offline Mode (Default CI):** Asserts exact PostgreSQL 18 wire traces (message sequence, message type, SQLSTATE, `ReadyForQuery` `I`/`T`/`E`, `CommandComplete` tag, `ParameterDescription`/`RowDescription` OIDs, binary `DataRow` payloads, portal cleanup, and logical table state).
- **Live Differential Mode (`DOVETAIL_PG_REF_ADDR=127.0.0.1:5432`):** Runs the exact same 12 flows against real PostgreSQL 18 and asserts **token-for-token equality**.

### Verified 12/12 Flows (Windows x64 & Linux x64 — BOTH Live vs PostgreSQL 18)

| # | Flow | Verified Invariants | Windows vs PG 18 | Linux vs PG 18 |
|---:|---|---|---|---|
| 1 | `01_p45_H_Q_S` | Extended error recovery + Flush (`H`) + discarded Simple Query (`Q`) + `Sync` + `COUNT=0` | **IDENTICAL** | **IDENTICAL** |
| 2 | `02_p45_Q_S_noH` | Skip-until-Sync discarding queued `Q` without `H` | **IDENTICAL** | **IDENTICAL** |
| 3 | `03_p45_H_S_noQ` | Immediate `ErrorResponse` flush before `Sync` | **IDENTICAL** | **IDENTICAL** |
| 4 | `04_p45_Q_H_S_swapped` | Queued `Q` before `H` during failed extended cycle | **IDENTICAL** | **IDENTICAL** |
| 5 | `05_txn_abort_ROLLBACK` | `BEGIN` → error → `Z(E)` → `25P02` → `ROLLBACK` → `Z(I)` → `COUNT=0` | **IDENTICAL** | **IDENTICAL** |
| 6 | `06_txn_abort_COMMIT` | `COMMIT` on aborted txn returns `C(ROLLBACK)`, `Z(I)`, `COUNT=0` | **IDENTICAL** | **IDENTICAL** |
| 7 | `07_txn_abort_END` | `END` on aborted txn returns `C(ROLLBACK)`, `Z(I)`, `COUNT=0` | **IDENTICAL** | **IDENTICAL** |
| 8 | `08_dup_stmt_42P05` | Duplicate named prepared statement → `E(42P05)` | **IDENTICAL** | **IDENTICAL** |
| 9 | `09_bind_wrong_count_08P01` | Invalid Bind parameter count → `E(08P01)` + skip Execute until Sync | **IDENTICAL** | **IDENTICAL** |
| 10 | `10_exec_pk_dup_23505` | Duplicate PK in Extended Query → `E(23505)` + existing row preserved (`777`) | **IDENTICAL** | **IDENTICAL** |
| 11 | `11_portal_cleanup_34000` | `PortalSuspended ('s')` → `Close('P')` → `CloseComplete ('3')` → `E(34000)` | **IDENTICAL** | **IDENTICAL** |
| 12 | `12_metadata_oids_and_binary_int4_int8` | `COUNT(*)`=`OID 20`, `INTEGER`=`OID 23` (4B binary `0x00000002`), `BIGINT`=`OID 20` (8B binary `0x0000000000000014`) | **IDENTICAL** | **IDENTICAL** |
| + | `npgsql_pg_type_catalog_startup` | Npgsql 9.0 `pg_type` + `pg_proc.array_recv` + `pg_range` correlated `CASE` subquery | **PASS** | **PASS** |

---

## 2. P1-9 — `#49` Streaming Aggregation Regression (`10` Independent Rounds, Median ± 95% CI)

Dataset: `1,000 × 1,000 = 1,000,000` CROSS JOIN pairs (`25` groups) for uncancelled; `4,000 × 4,000 = 16,000,000` pairs canceled at `60 ms` for cancelled. Every round runs in isolated server processes with exact 25-row checksum equality (`10/10` rounds matched on both platforms).

| Metric | Reference Baseline | Windows x64 (`n=10`) | Linux x64 (`n=10`) | Status |
|---|---|---|---|---|
| **Materialized Time (Median ± 95% CI)** | 375 ms | `363.4 ± 5.6 ms` | `451.5 ± 25.5 ms` | Preserved |
| **Streaming Time (Median ± 95% CI)** | 94 ms | **`89.8 ± 0.4 ms`** | **`89.8 ± 2.4 ms`** | **PASS** |
| **Execution Speedup** | `~4.0×` | **`4.05×`** | **`5.03×`** | **PASS** |
| **Materialized Peak RSS (ΔRSS)** | 320 MiB | `320.1 MiB` (`+314.8 MiB`) | `318.1 MiB` (`+314.3 MiB`) | Preserved |
| **Streaming Peak RSS (ΔRSS)** | 6.2 MiB | **`6.2 MiB` (`+0.9 MiB`)** | **`5.4 MiB` (`+1.6 MiB`)** | **PASS** |
| **Incremental Memory Reduction** | `~344×` | **`337.2×`** | **`193.2×`** | **PASS** |
| **Cancel@60ms: Materialized vs Streaming** | — | `31.56 ms` → **`1.34 ms`** (`23.6×`) | `9.66 ms` → **`0.76 ms`** (`12.7×`) | **PASS** |
| **`QueryCancelGuard` Overhead (Off → On)** | — | `88.6 ± 1.2` → `89.2 ± 0.7 ms` (**`+0.62%`**) | `88.8 ± 0.6` → `88.8 ± 0.4 ms` (**`+0.06%`**) | **PASS** (statistically negligible, overlapping 95% CIs) |

*Baseline-relative regression gate recommendation:* Alert only when streaming latency exceeds `1.15×` environment-local median (`> 103 ms` here) or streaming `ΔRSS` exceeds `5.0 MiB` (rather than fixed cross-hardware millisecond thresholds).

---

## 3. Complete Validation Hardening Findings Ledger (Reproduce → Root Cause → Fix → Test → Re-Benchmark)

| ID | Component | Issue Reproduced | Root Cause | Minimal Fix | Regression Test | Before → After |
|---|---|---|---|---|---|---|
| **F-01** | `pgwire_bench` (`#38`) | Reported `2.6 µs` as p50 query latency at `d=512` | Divided batch time by depth (`batch_elapsed / depth`) | Measured all 7 metrics independently + uninst vs inst passes | `pgwire_bench --scenario 38` | `2.6 µs` *(invalid)* → amort `2.78 µs` / real indiv `p50=1,045 µs`, `p99=1,641 µs` |
| **F-02** | `dovetail-db` (`sys.rs`, `tvf.rs`) | `.NET Npgsql 9.0` failed startup (`1/23 PASS`) | Missing `pg_type.typreceive`, `pg_proc.array_recv`, and `Expr::Case` recursion in correlated subquery binding | Added `typreceive`/`typsend`, array types, `array_recv`, and `Expr::Case` handling in `tvf.rs` | `pg_differential.rs` (`npgsql_pg_type_catalog_startup`) + live Npgsql | `1/23` → **`23/23 PASS`** (100% PG 18 parity) |
| **F-03** | `dovetail-pgwire` (`session.rs`, `wire.rs`, `lib.rs`) | `tokio-postgres` panicked on `COUNT(*)` and failed `i32` on `INTEGER` cols (`17/23`); `sqlx` `20/22` | `infer_statement_columns` returned `OID_TEXT` for aggregates; all integer cols emitted `OID_INT8` | Inferred aggregate OIDs + added server-level `ColOidRegistry` & `encode_pg_value_with_oid` | `pg_differential.rs` (Flow #12) + live `tokio-postgres`/`sqlx` | `tokio-postgres 17→23/23`, `sqlx 20→22/22` |
| **F-04** | `dovetail-txn` (`snapshot.rs`), `dovetail-db` (`connection.rs`, `stream.rs`) | **Critical OOM leak** on 5-min Fixed 100K soak: `814.2 MiB` live / `1,218.5 MiB` peak | `TxnManager::statuses` never pruned `Committed` entries AND read-only `SELECT`s called `abort()` leaving `Aborted` tombstones | Added `prune_committed()` + `end_read_only()` replacing read-only `abort()` calls | `dovetail_txn::tests::txn_statuses_pruned_and_bounded` | Fixed 5m RSS **`814.2 → 15.4 MiB`** (`52.9×` drop); Growing 5m **`496.8 → 98.2 MiB`** |
| **F-05** | `dovetail-db` (`lib.rs`) | `545.5 KiB` `VersionStore` retained after `CHECKPOINT` | `checkpoint_inner()` did not trigger `version_store.gc()` | Added `version_store.gc(...)` + `txn_mgr.prune_committed()` in `checkpoint_inner()` | Verified in `#48` post-checkpoint telemetry | `545.5 KiB` → **`0 B`** after `CHECKPOINT` |
| **F-06** | `dovetail-db` (`exec/mod.rs`, `exec/stream.rs`) | `WHERE id >= lo AND id <= hi` full-scanned 1M rows (`61 ops/s` in Growing soak) | `try_extract_pk_range()` did not handle `BinaryOp::And` | Added recursive `BinaryOp::And` bound intersection + wired into streaming agg/topk/sort | Verified in `#48` Growing 1M smoke & 5m soak | **`61 → 47,307 ops/s` (`775×` speedup)**, `p50 465.1 → 0.41 ms` |
| **F-07** | `dovetail-sql` (`parser.rs`), `dovetail-db` (`stream.rs`, `mod.rs`) | `PRAGMA k = v` parse error; single-table scans uncancellable mid-scan | `PRAGMA` parser only accepted `PRAGMA k(v)`; `stream.rs` lacked cancel checks | Added `PRAGMA k = v` support + 1/1024-row cancel checks + `PRAGMA work_mem` budget guard | `#50` (`16/64/256M` budgets) + `#53` (`10,000` cancels × 6 types) | `10,000/10,000` `57014` on Win & Linux; bounded RSS under `work_mem` |

---

## 4. Prioritized Open Technical Risks

1. **P1 — Data Safety / Memory Bounds:** Hash `GROUP BY` has no spill-to-disk; users running unbounded multi-million-group queries should configure `PRAGMA work_mem = <bytes>`.
2. **P1 — Multi-Hour Endurance:** 8-hour (`overnight`) and 24-hour (`endurance`) soak runs are `NOT RUN` and pending scheduled execution to validate B+Tree fragmentation and long-term write-abort stability.
3. **P2 — Protocol Persistence:** Narrow PG wire column OIDs (`INT4`/`INT2`/`FLOAT4`) are tracked in-memory per `PgWireServer` session lifetime rather than persisted in the embedded table catalog.
4. **P2 — Transport Security / Auth:** PG Wire supports `trust` and `cleartext` password auth on plaintext TCP (`SSLRequest` declined); `SCRAM-SHA-256` and TLS are unimplemented.
5. **P3 — Driver Coverage:** PostgreSQL JDBC and PHP PDO PostgreSQL remain `NOT RUN` pending JDK/PHP runtime availability.
