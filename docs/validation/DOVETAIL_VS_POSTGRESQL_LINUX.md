# DovetailDB vs PostgreSQL 18 — Linux x64 (§15)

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
| 1 | `select_1` | A/B | 51,719.8 | 17.2 | 31.0 | 101.5 MiB | 49,248.6 | 19.4 | 33.4 | 45.7 MiB (10) | **1.05x** |
| 2 | `prepared_pk` | B/A | 51,932.6 | 18.5 | 30.7 | 101.5 MiB | 32,108.1 | 27.2 | 49.2 | 55.8 MiB (10) | **1.62x** |
| 3 | `concurrent_select_32c` | A/B | 147,292.1 | 208.5 | 402.2 | 102.4 MiB | 87,576.3 | 351.6 | 816.8 | 41.5 MiB (9) | **1.68x** |
| 4 | `concurrent_durable_write_32c` | B/A | 19,767.1 | 1,635.0 | 2,463.5 | 108.3 MiB | 30,806.7 | 989.8 | 1,708.2 | 41.5 MiB (9) | **0.64x** |
| 5 | `mixed_oltp_70_30_32c` | A/B | 58,407.3 | 90.9 | 2,422.1 | 108.4 MiB | 54,584.6 | 321.7 | 2,286.2 | 32.1 MiB (10) | **1.07x** |
| 6 | `batch_insert_100k` | B/A | 241,231.2 | 414.5 | 414.5 | 108.4 MiB | 172,820.3 | 578.6 | 578.6 | 56.0 MiB (10) | **1.40x** |
| 7 | `pipeline_d128_100k` | A/B | 319,044.9 | 375.2 | 458.3 | 108.4 MiB | 177,159.5 | 698.6 | 886.8 | 44.0 MiB (9) | **1.80x** |
| 8 | `range_scan_10k_x50` | B/A | 47.5 | 20,391.3 | 22,069.4 | 108.4 MiB | 302.3 | 2,715.3 | 3,160.3 | 57.4 MiB (10) | **0.16x** |
| 9 | `count_sum_1m` | A/B | 28.4 | 35,003.6 | 36,102.5 | 108.4 MiB | 26.0 | 33,975.0 | 56,910.2 | 120.5 MiB (10) | **1.09x** |
| 10 | `group_by_1m_1k` | B/A | 21.8 | 45,747.9 | 46,567.8 | 108.4 MiB | 13.3 | 74,844.7 | 75,711.9 | 121.4 MiB (10) | **1.63x** |
| 11 | `join_3table_50k` | A/B | 20.8 | 44,786.3 | 61,534.3 | 138.9 MiB | 55.6 | 17,551.0 | 19,462.8 | 55.5 MiB (10) | **0.38x** |
| 12 | `order_by_topk_1m` | B/A | 26.1 | 38,240.1 | 38,811.5 | 106.2 MiB | 15.6 | 63,811.0 | 65,011.6 | 120.5 MiB (10) | **1.68x** |
| 13 | `jsonb_gin_indexed_x100` | A/B | 837.0 | 1,151.5 | 1,424.8 | 106.2 MiB | 708.1 | 1,366.8 | 1,612.0 | 57.6 MiB (10) | **1.18x** |
| 14 | `large_stream_100k` | B/A | 1,684,683.9 | 40,383.6 | 62,207.6 | 106.2 MiB | 2,700,693.3 | 27,113.0 | 28,439.1 | 58.4 MiB (10) | **0.62x** |
| 15 | `conn_memory_100_idle` | A/B | 4,768.3 | 29.0 | 29.0 | 109.0 MiB | 129.4 | 1,317.4 | 1,247.4 | 175.0 MiB (109) | **36.84x** |

**Summary:** DovetailDB outperformed PostgreSQL 18 on **11/15** scenarios on Linux x64.

- **100 Idle Connections Memory:** DovetailDB `open=100 base_pss=106.2M pss100=109.0M delta_pss=2.8M delta_priv=2.8M shared=2.3M procs=1` vs PostgreSQL 18 `open=100 base_pss=46.3M pss100=175.0M delta_pss=128.7M delta_priv=121.8M shared=25.4M procs=109`.


## 2. 8 vCPU Comparison (Reused from §14 CPU Scaling)

| Workload | Clients | DovetailDB PG Wire (ops/s) | PG Wire p99 (µs) | PostgreSQL 18 (ops/s) | PG18 p99 (µs) | DT / PG18 |
|---|---:|---:|---:|---:|---:|---:|
| `read` | 8 | 363,682 | 30.0 | 233,408 | 44.3 | **1.56x** |
| `read` | 32 | 343,280 | 160.2 | 204,031 | 335.8 | **1.68x** |
| `read` | 64 | 328,968 | 329.0 | 183,624 | 744.6 | **1.79x** |
| `read` | 128 | 308,748 | 678.8 | 177,156 | 1697.3 | **1.74x** |
| `read` | 256 | 292,247 | 1474.3 | 156,664 | 5662.6 | **1.87x** |
| `write` | 8 | 9,262 | 1819.3 | 10,617 | 1040.5 | **0.87x** |
| `write` | 32 | 22,934 | 1961.4 | 41,545 | 1114.0 | **0.55x** |
| `write` | 64 | 31,081 | 2922.1 | 58,405 | 1956.7 | **0.53x** |
| `write` | 128 | 48,945 | 3653.2 | 69,449 | 4003.2 | **0.70x** |
| `write` | 256 | 69,200 | 6957.6 | 65,172 | 10920.5 | **1.06x** |
| `mixed` | 8 | 32,539 | 1470.4 | 33,777 | 897.1 | **0.96x** |
| `mixed` | 32 | 69,546 | 1934.9 | 95,029 | 1224.7 | **0.73x** |
| `mixed` | 64 | 89,588 | 3168.2 | 110,062 | 2594.7 | **0.81x** |
| `mixed` | 128 | 130,864 | 4716.6 | 113,415 | 5746.4 | **1.15x** |
| `mixed` | 256 | 143,351 | 10134.8 | 100,010 | 11613.4 | **1.43x** |
