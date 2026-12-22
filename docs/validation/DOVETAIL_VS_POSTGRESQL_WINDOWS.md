# DovetailDB vs PostgreSQL 18 — Windows x64 (§15)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.

- **Durability Parity:** PostgreSQL 18 (`fsync=on`, `synchronous_commit=on`, `full_page_writes=on`, `max_connections=300`) vs DovetailDB (`WAL + SyncMode::Full + Doublewrite`).
- **Memory Accounting:** PostgreSQL uses multi-process shared memory; naive `VmRSS` sums double-count shared buffers. Linux reports kernel `PSS` + `Private` + `Shared`; Windows reports summed `Private Bytes` + `Shared`.
- **Isolation Note:** DovetailDB enforces Snapshot Isolation (`40001` First-Committer-Wins on hot-row concurrent UPDATEs); PostgreSQL default `READ COMMITTED` acquires row locks and waits without `40001`.


## 1. 4 vCPU Comprehensive Comparison (15 Scenarios, Alternating A/B & B/A)

| # | Scenario | Order | DovetailDB (ops/s) | DT p50 (µs) | DT p99 (µs) | DT PSS/Priv | PG 18 (ops/s) | PG p50 (µs) | PG p99 (µs) | PG PSS/Priv (Procs) | DT / PG18 |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | `select_1` | A/B | 25,026.8 | 39.1 | 58.0 | 100.9 MiB | 24,285.1 | 38.6 | 64.0 | 35.1 MiB (11) | **1.03x** |
| 2 | `prepared_pk` | B/A | 24,139.9 | 39.1 | 63.0 | 101.0 MiB | 20,873.2 | 45.8 | 68.6 | 34.9 MiB (11) | **1.16x** |
| 3 | `concurrent_select_32c` | A/B | 91,799.1 | 40.0 | 334.0 | 101.0 MiB | 72,607.8 | 53.2 | 283.0 | 30.2 MiB (10) | **1.26x** |
| 4 | `concurrent_durable_write_32c` | B/A | 7,671.4 | 3,926.0 | 7,508.8 | 101.3 MiB | 10,432.9 | 2,746.7 | 5,617.5 | 30.2 MiB (10) | **0.73x** |
| 5 | `mixed_oltp_70_30_32c` | A/B | 26,616.2 | 150.0 | 5,710.4 | 101.3 MiB | 35,896.7 | 188.4 | 3,940.6 | 30.2 MiB (10) | **0.74x** |
| 6 | `batch_insert_100k` | B/A | 216,894.0 | 461.1 | 461.1 | 101.7 MiB | 121,899.6 | 820.4 | 820.4 | 34.7 MiB (11) | **1.78x** |
| 7 | `pipeline_d128_100k` | A/B | 246,063.3 | 499.1 | 615.5 | 101.7 MiB | 199,974.6 | 620.8 | 786.0 | 30.2 MiB (10) | **1.23x** |
| 8 | `range_scan_10k_x50` | B/A | 38.2 | 25,455.0 | 29,123.4 | 101.8 MiB | 284.2 | 2,798.5 | 5,575.0 | 35.0 MiB (11) | **0.13x** |
| 9 | `count_sum_1m` | A/B | 34.4 | 28,954.8 | 31,403.6 | 101.8 MiB | 11.8 | 83,034.0 | 96,953.3 | 35.0 MiB (11) | **2.92x** |
| 10 | `group_by_1m_1k` | B/A | 23.5 | 42,684.6 | 44,301.7 | 101.8 MiB | 7.8 | 128,355.6 | 130,753.9 | 36.2 MiB (11) | **3.01x** |
| 11 | `join_3table_50k` | A/B | 11.3 | 89,000.0 | 91,864.7 | 98.8 MiB | 40.3 | 23,954.9 | 27,962.4 | 35.5 MiB (11) | **0.28x** |
| 12 | `order_by_topk_1m` | B/A | 33.6 | 29,339.4 | 30,838.4 | 98.8 MiB | 11.8 | 82,676.5 | 91,457.6 | 35.0 MiB (11) | **2.84x** |
| 13 | `jsonb_gin_indexed_x100` | A/B | 733.1 | 1,310.2 | 1,539.4 | 99.1 MiB | 653.2 | 1,453.5 | 1,907.2 | 35.3 MiB (11) | **1.12x** |
| 14 | `large_stream_100k` | B/A | 1,436,792.6 | 55,263.3 | 57,048.2 | 99.1 MiB | 2,151,746.9 | 32,735.2 | 35,142.6 | 34.7 MiB (11) | **0.67x** |
| 15 | `conn_memory_100_idle` | A/B | 3,296.7 | 46.9 | 46.9 | 103.7 MiB | 27.3 | 4,550.9 | 4,550.9 | 474.6 MiB (110) | **120.79x** |

**Summary:** DovetailDB outperformed PostgreSQL 18 on **10/15** scenarios on Windows x64.

- **100 Idle Connections Memory:** DovetailDB `open=100 base_pss=99.1M pss100=103.7M delta_pss=4.6M delta_priv=4.6M shared=0.0M procs=1` vs PostgreSQL 18 `open=100 base_pss=30.2M pss100=474.6M delta_pss=444.4M delta_priv=444.4M shared=1017.9M procs=110`.

