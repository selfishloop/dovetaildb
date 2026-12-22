# DovetailDB Native Embedded Engine Validation (§7)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.

## 1. Native Rust API & Multi-Process File-Locking Lifecycle

| Platform | Allocator Env | API + Lock Checks | Exclusive RW vs RO Behavior | Status |
|---|---|---:|---|---|
| Linux x64 (4 vCPU) | Default glibc | `17/17` | `blocked_by_exclusive_rw` | **PASS** |
| Linux x64 (4 vCPU) | `MALLOC_ARENA_MAX=2` (env only, no `mallopt` in core) | `17/17` | `blocked_by_exclusive_rw` | **PASS** |
| Windows x64 (4 vCPU) | Windows default heap | `17/17` | `blocked_by_exclusive_rw` | **PASS** |

## 2. Pure Embedded Performance (18 Workloads, Zero PG Wire / Network)

| Workload | Linux Default (ops/s) | Linux Default p99 | Linux Default Peak RSS | Linux Arena-2 (ops/s) | Linux Arena-2 Peak RSS | Windows (ops/s) | Windows p99 | Windows Peak RSS |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `insert_100k_1txn` | 2,575 | 0.0 µs | 11.1 MiB | 2,649 | 11.1 MiB | 408 | 0.0 µs | 9.9 MiB |
| `insert_1m_bulk_4096` | 2,582 | 0.0 µs | 49.1 MiB | 2,538 | 47.7 MiB | 488 | 0.0 µs | 21.5 MiB |
| `checkpoint_1m` | 23 | 43,354.6 µs | 51.1 MiB | 22 | 50.4 MiB | 9 | 116,424.9 µs | 21.5 MiB |
| `prepared_pk_1m_200k` | 1,079,992 | 1.3 µs | 51.1 MiB | 1,044,472 | 50.8 MiB | 846,335 | 1.8 µs | 47.4 MiB |
| `full_scan_1m_stream` | 4,889,248 | 0.0 µs | 51.1 MiB | 4,370,932 | 50.8 MiB | 4,214,830 | 0.0 µs | 47.4 MiB |
| `count_sum_1m` | 22,171,998 | 45,101.9 µs | 51.1 MiB | 19,000,631 | 50.8 MiB | 20,714,098 | 48,276.3 µs | 47.4 MiB |
| `range_scan_10k_x200` | 7 | 164,575.0 µs | 51.9 MiB | 6 | 51.9 MiB | 4 | 244,979.5 µs | 48.4 MiB |
| `group_by_1m_1k` | 16,931,243 | 59,062.4 µs | 51.9 MiB | 15,725,249 | 51.9 MiB | 17,865,980 | 55,972.3 µs | 48.4 MiB |
| `order_by_limit20_1m` | 21,793,527 | 45,885.2 µs | 51.9 MiB | 18,472,776 | 51.9 MiB | 20,635,363 | 48,460.5 µs | 48.4 MiB |
| `concurrent_rw_8r4w_3s` | 2,111,554 | 0.0 µs | 52.2 MiB | 2,046,966 | 52.0 MiB | 1,640,053 | 0.0 µs | 48.4 MiB |
| `vacuum_1m_after_100k_del` | 3,401,655 | 264,577.1 µs | 91.1 MiB | 3,245,961 | 90.7 MiB | 2,213,410 | 406,612.5 µs | 82.8 MiB |
| `join_3table_50k` | 1,099,661 | 45,468.6 µs | 91.1 MiB | 1,042,864 | 90.7 MiB | 550,878 | 90,764.2 µs | 82.8 MiB |
| `jsonb_filter_50k_scan` | 7,800,901 | 6,409.5 µs | 91.1 MiB | 7,239,801 | 90.7 MiB | 8,875,162 | 5,633.7 µs | 82.8 MiB |
| `gin_index_lookup_x200` | 1,163 | 1,095.7 µs | 91.1 MiB | 1,108 | 90.7 MiB | 907 | 1,186.5 µs | 82.8 MiB |
| `fts_bm25_top20_x200` | 1,110 | 1,194.8 µs | 91.1 MiB | 1,123 | 90.7 MiB | 791 | 1,391.5 µs | 82.8 MiB |
| `durable_commit_1w_500` | 2,661 | 1,247.9 µs | 91.1 MiB | 3,003 | 90.7 MiB | 489 | 4,390.9 µs | 82.8 MiB |
| `durable_commit_8w_800` | 6,794 | 2,362.3 µs | 91.1 MiB | 7,362 | 90.7 MiB | 1,640 | 12,042.5 µs | 82.8 MiB |
| `blob_overflow_200x64k` | 756 | 0.0 µs | 91.1 MiB | 777 | 90.7 MiB | 432 | 0.0 µs | 82.8 MiB |
| `wal_recovery_100k` | 1,905,561 | 52,478.0 µs | 91.1 MiB | 2,046,889 | 90.7 MiB | 1,722,169 | 58,066.3 µs | 82.8 MiB |
