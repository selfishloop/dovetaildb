# Native Rust vs PG Wire Protocol Overhead (§16)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.

- **Unix Domain Socket (UDS):** `UNSUPPORTED` in current `dovetail-pgwire` (TCP loopback `127.0.0.1` only).


## Linux x64 (4 vCPU) — 7 Workloads

| Workload | Native Rust (µs/op) | PG Wire TCP (µs/op) | Abs Overhead (µs) | Overhead % | Native QPS | PG Wire QPS |
|---|---:|---:|---:|---:|---:|---:|
| `select_1` | 0.22 | 22.90 | +22.68 | +10523.5% | 4,639,896 | 43,676 |
| `prepared_pk` | 0.75 | 20.45 | +19.71 | +2634.2% | 1,336,841 | 48,892 |
| `insert_durable` | 357.50 | 379.09 | +21.59 | +6.0% | 2,797 | 2,638 |
| `update_durable` | 396.87 | 388.92 | -7.95 | -2.0% | 2,520 | 2,571 |
| `count_sum_100k` | 2229.99 | 2193.52 | -36.47 | -1.6% | 448 | 456 |
| `range_scan_1k` | 13343.17 | 14418.84 | +1075.67 | +8.1% | 75 | 69 |
| `stream_100k_rows` | 15453.98 | 31389.85 | +15935.88 | +103.1% | 65 | 32 |

### Linux x64 (4 vCPU) — Pipeline Depth Latency Breakdown (Amortized vs Individual vs Batch vs TTFR)

| Depth | QPS | Amortized (µs/q) | Individual p50 (µs) | Individual p95 (µs) | Individual p99 (µs) | Batch p50 (µs) | Batch p99 (µs) | TTFR p50 (µs) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 39,696 | 25.19 | 22.7 | 34.5 | 55.9 | 22.9 | 56.9 | 22.8 |
| 8 | 191,698 | 5.22 | 37.7 | 55.8 | 66.0 | 38.5 | 67.4 | 37.6 |
| 32 | 299,271 | 3.34 | 98.2 | 131.8 | 208.5 | 101.0 | 212.1 | 97.9 |
| 128 | 331,555 | 3.02 | 366.4 | 418.5 | 562.4 | 379.0 | 573.4 | 364.9 |
| 512 | 356,200 | 2.81 | 991.7 | 1484.2 | 1819.5 | 1377.5 | 2064.5 | 547.9 |

## Windows x64 (4 vCPU) — 7 Workloads

| Workload | Native Rust (µs/op) | PG Wire TCP (µs/op) | Abs Overhead (µs) | Overhead % | Native QPS | PG Wire QPS |
|---|---:|---:|---:|---:|---:|---:|
| `select_1` | 0.33 | 39.99 | +39.66 | +12150.6% | 3,063,585 | 25,008 |
| `prepared_pk` | 1.03 | 40.14 | +39.11 | +3805.1% | 972,928 | 24,914 |
| `insert_durable` | 1947.91 | 1818.34 | -129.58 | -6.7% | 513 | 550 |
| `update_durable` | 1909.55 | 1860.63 | -48.92 | -2.6% | 524 | 538 |
| `count_sum_100k` | 1792.63 | 2115.64 | +323.01 | +18.0% | 558 | 473 |
| `range_scan_1k` | 19751.44 | 20824.42 | +1072.99 | +5.4% | 51 | 48 |
| `stream_100k_rows` | 20058.00 | 48547.80 | +28489.80 | +142.0% | 50 | 21 |

### Windows x64 (4 vCPU) — Pipeline Depth Latency Breakdown (Amortized vs Individual vs Batch vs TTFR)

| Depth | QPS | Amortized (µs/q) | Individual p50 (µs) | Individual p95 (µs) | Individual p99 (µs) | Batch p50 (µs) | Batch p99 (µs) | TTFR p50 (µs) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 25,350 | 39.45 | 37.2 | 54.3 | 61.4 | 37.5 | 61.6 | 37.3 |
| 8 | 128,940 | 7.76 | 59.5 | 66.0 | 69.1 | 61.1 | 70.8 | 59.5 |
| 32 | 213,173 | 4.69 | 144.0 | 155.9 | 163.5 | 150.2 | 169.9 | 143.9 |
| 128 | 261,885 | 3.82 | 461.8 | 509.8 | 524.9 | 484.9 | 548.5 | 461.6 |
| 512 | 281,974 | 3.55 | 1250.0 | 1795.3 | 1874.1 | 1833.5 | 1985.5 | 712.3 |
