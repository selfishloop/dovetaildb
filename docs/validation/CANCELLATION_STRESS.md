# P0-4 & P1-6 — Query Cancellation Stress & Checkpoint Overlap Report (`CANCELLATION_STRESS.md`)

## Metadata
- **Git Commit:** `cee891c` (+ cooperative cancel checks in `crates/dovetail-db/src/exec/{stream.rs,mod.rs}` and checkpoint instrumentation in `crates/dovetail-db/src/lib.rs`)
- **Build Profile:** `--release` (`opt-level = 3`)
- **Hardware:** AMD Ryzen 7 7840HS (8C/16T), 15.3 GiB RAM (Windows host) / 7.4 GiB VM RAM (Linux WSL2 container)
- **Operating Systems / Compilers:** Windows `10.0.26300.0` (`rustc 1.99.0`) and Linux `6.18.33.2-microsoft-standard-WSL2` (`rustc 1.100.1`)
- **Raw Data:**
  - Windows `#53`: [win_53_10k.json](./raw/windows/win_53_10k.json), [cancel_53_telemetry.csv](./raw/windows/cancel_53_telemetry.csv)
  - Linux `#53`: [linux_53_10k.json](./raw/linux/linux_53_10k.json), [cancel_53_telemetry.csv](./raw/linux/cancel_53_telemetry.csv)
  - Windows `#51`: [win_51_1k.json](./raw/windows/win_51_1k.json), [cancel_ckpt_51.json](./raw/windows/cancel_ckpt_51.json)
  - Linux `#51`: [linux_51_1k.json](./raw/linux/linux_51_1k.json), [cancel_ckpt_51.json](./raw/linux/cancel_ckpt_51.json)

---

## 1. P0-4 — `#53` Repeated Query Cancellation (`10,000` Real Cancellations × 6 Query Types)

### Root Cause Hardening Applied (Baseline → After)
- **Baseline:** Only `hash_join.rs` and `exec/mod.rs` checked `check_query_canceled()?`; single-table streaming scans, Top-K `ORDER BY`, external sort, streaming `GROUP BY`, and complex aggregations in `stream.rs` did not poll cancellation mid-scan. Baseline `#53` only tested `200` CROSS JOIN cancellations.
- **After Fix:** Added lightweight 1-per-1024-row `check_query_canceled()` checks across `BTreeStreamState::refill`, `try_exec_streaming_topk_select`, `try_exec_external_sort_single_table`, `try_exec_streaming_single_table_agg` (ungrouped, text GROUP BY, int GROUP BY, general GROUP BY), and `scan_table_rows_with_filter`. Expanded `#53` to **10,000 real cancellations** cycling across all 6 query types, including transactional `BEGIN` + `ROLLBACK` recovery every 10th iteration, a concurrent canary connection, and 100-iteration telemetry sampling.

### Summary Table (Windows x64 vs Linux x64 — Separate Runs)

| Metric | Acceptance Criteria | Windows x64 (`10,000` reps) | Linux x64 (`10,000` reps) |
|---|---|---:|---:|
| **Cancellation Success (`57014`)** | `>= 95%` (target 100%) | **`10,000 / 10,000` (100.0%)** | **`10,000 / 10,000` (100.0%)** |
| **Late Finishes** | Low / 0 | **`0`** | **`0`** |
| **Timeouts** | `0` | **`0`** | **`0`** |
| **Next-Query Spillover** | **`0`** | **`0`** | **`0`** |
| **Wrong-Session Cancellation** | **`0`** | **`0`** | **`0`** |
| **Canary `SELECT 1` (Ok / Err)** | `0` err | `9,012 / 0 err` | `6,710 / 0 err` |
| **Cancel Latency p50** | — | `1,196.7 µs` (`1.20 ms`) | `633.3 µs` (`0.63 ms`) |
| **Cancel Latency p95** | — | `3,551.8 µs` (`3.55 ms`) | `2,240.0 µs` (`2.24 ms`) |
| **Cancel Latency p99** | — | `6,994.5 µs` (`6.99 ms`) | `4,638.9 µs` (`4.64 ms`) |
| **Cancel Latency p99.9** | — | `12,018.1 µs` (`12.02 ms`) | `14,211.8 µs` (`14.21 ms`) |
| **Total Elapsed** | — | `63.49 s` | `53.30 s` |
| **Status** | — | **PASS** | **PASS** |

### Breakdown Across All 6 Query Types (Both Platforms)

| Query Type | SQL Pattern | Windows `57014` | Linux `57014` |
|---|---|---:|---:|
| Full Table Scan | `SELECT COUNT(*) FROM big WHERE (v + id) > 0 AND pad <> ''` | `1,667 / 1,667` | `1,667 / 1,667` |
| CROSS JOIN | `SELECT a.grp, COUNT(*) FROM cj a CROSS JOIN cj b GROUP BY a.grp` | `1,667 / 1,667` | `1,667 / 1,667` |
| GROUP BY | `SELECT grp, SUM(v) FROM big GROUP BY grp` | `1,667 / 1,667` | `1,667 / 1,667` |
| ORDER BY | `SELECT id, v FROM big ORDER BY v DESC, id DESC LIMIT 100000` | `1,667 / 1,667` | `1,667 / 1,667` |
| Large Result Streaming | `SELECT id, v, pad FROM big` | `1,666 / 1,666` | `1,666 / 1,666` |
| Complex Aggregation | `SELECT grp, COUNT(*), SUM(v), AVG(v), MIN(v), MAX(v) FROM big GROUP BY grp` | `1,666 / 1,666` | `1,666 / 1,666` |

### Resource Growth & Leak Telemetry (Sampled Every 100 Cancellations)

| Sample Point | Win RSS / Priv | Win Thr / Hnd | Win Sess / Snap / CancelReg / Tmp / VS | Linux RSS / Priv | Linux Thr / FDs | Linux Sess / Snap / CancelReg / Tmp / VS |
|---|---:|---:|---|---:|---:|---|
| `iter = 0` (cold) | `5.71 / 1.57 MiB` | `7 / 86` | `3 / 0 / 3 / 0 / 0 B` | `4.71 / 0.61 MiB` | `4 / 13` | `3 / 0 / 3 / 0 / 0 B` |
| `iter = 100` (warm) | `21.50 / 17.23 MiB` | `7 / 86` | `3 / 0 / 3 / 0 / 0 B` | `23.02 / 18.48 MiB` | `4 / 13` | `3 / 0 / 3 / 0 / 0 B` |
| `iter = 1,000` | `22.32 / 18.37 MiB` | `7 / 86` | `3 / 0 / 3 / 0 / 0 B` | `24.35 / 19.82 MiB` | `4 / 13` | `3 / 0 / 3 / 0 / 0 B` |
| `iter = 9,000` | `26.79 / 22.41 MiB` | `4 / 86` | `3 / 0 / 3 / 0 / 0 B` | `27.00 / 22.46 MiB` | `4 / 13` | `3 / 0 / 3 / 0 / 0 B` |
| `iter = 10,000` | `27.48 / 23.00 MiB` | `4 / 86` | `3 / 0 / 3 / 0 / 0 B` | `27.00 / 22.46 MiB` | `4 / 13` | `3 / 0 / 3 / 0 / 0 B` |
| **Post-Close Final** | `27.4 / 32.5 pk` | `1 / 74 (d=+0)` | **Zero leaks** | `27.0 / 27.0 pk` | `1 / 7 (d=+0)` | **Zero leaks** |

*Analysis:* The `+16–18 MiB` jump between `iter = 0` and `iter = 100` is 100% BufferPool warm-up of the 250,000-row `big` table; between `iter = 1,000` and `iter = 10,000` (9,000 cancellations), Linux RSS moved only `+2.65 MiB` (flat at `27.00 MiB` across the entire final 1,200 cancels), and `active_snapshots`, `temp_files`, `version_store_bytes`, `cancel_registry_size`, and FD/handle deltas are all **exact zero**.

---

## 2. P1-6 — `#51` Cancellation During Active `CHECKPOINT` (`1,000` Verified Overlaps)

### Engine Instrumentation Verification
Added `checkpoint_in_progress: AtomicBool` and `checkpoints_completed: AtomicU64` (exposed via `PRAGMA dovetail_stats`) inside `Database::checkpoint_inner()` with a RAII drop guard. Each iteration in `#51` verifies that `checkpoint_in_progress == 1` OR `checkpoints_completed` advanced strictly during the active query window as `CancelRequest` fires, concurrently with:
- A continuous durable writer (`INSERT INTO durable_log`)
- A continuous `CHECKPOINT;` loop
- A continuous reader (`SELECT COUNT(*) FROM durable_log`)

### Results (Baseline 8 overlaps → After 1,000 Verified Overlaps)

| Metric | Baseline (Windows, 8 reps) | Windows x64 (`1,000` overlaps) | Linux x64 (`1,000` overlaps) |
|---|---:|---:|---:|
| **Verified Overlaps / Attempts** | `8 / 8` | **`1,000 / 1,000`** | **`1,000 / 1,000`** |
| **Engine Checkpoints Completed** | ~6 | `933` | `461` |
| **Cancel Latency p50 / p95 / p99** | p99 ~2 ms | `1.29 / 1.98 / 2.22 ms` | `0.50 / 0.65 / 0.71 ms` |
| **Writer Durable Commits (Reopen / Acked)** | 100% | **`3,522 / 3,522` (100%)** | **`1,463 / 1,463` (100%)** |
| **Writer Commit p99 / Errors** | 0 err | `3.19 ms` / **`0 err`** | `3.18 ms` / **`0 err`** |
| **Concurrent Reader Errors** | N/A | **`0 err`** | **`0 err`** |
| **Next-Query Spillover** | `0` | **`0`** | **`0`** |
| **Checkpoint Avg / p99 Duration** | ~2 ms | `1.75 / 2.75 ms` | `2.31 / 3.24 ms` |
| **Reopen Recovery Duration** | — | `7.0 ms` | `0.3 ms` |
| **Deep `PRAGMA integrity_check`** | `OK` | **`OK`** | **`OK`** |
| **Total Elapsed** | ~1.5 s | `3.82 s` | `2.04 s` |
| **Status** | PASS | **PASS** | **PASS** |

## Known Limitations
- Cooperative cancellation polls every 1,024 rows/iterations (`< 0.1–1.2 ms` p50). A query blocked inside a single huge JSONB/regex evaluation on a multi-megabyte cell will observe cancellation on the next row boundary.
- `10,000`-overlap `#51` was not run separately (`1,000` minimum verified overlaps achieved on both Windows and Linux with `0` errors and `100%` durability).
