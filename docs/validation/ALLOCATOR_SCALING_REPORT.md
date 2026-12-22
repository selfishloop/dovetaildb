# Linux glibc Allocator CPU Scaling Report (§13)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.

## 1. 4 vCPU Verified Reference (from `P2_REVALIDATION_FINAL.md`, 3× 22-min rounds)

| Profile (4 vCPU) | Peak RSS | Post-CKPT RSS | TPS | Read p99 | Write p99 | CPU/op | Lost Updates | Status |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `default_glibc` | 134.4 MiB | 128.4 MiB | 61,026 | 356.5 µs | 2,449.9 µs | 33.72 µs | 0 | **PASS** |
| `MALLOC_ARENA_MAX=2` (env) | 23.4 MiB | 23.1 MiB | 61,824 | 376.6 µs | 2,537.0 µs | 33.97 µs | 0 | **PASS** |
| `mallopt(M_ARENA_MAX, 2)` (prog) | **23.4 MiB (-82.6%)** | **23.1 MiB (-82.0%)** | **61,440 (+0.7%)** | 376.7 µs | 2,565.6 µs | 33.99 µs | 0 | **PASS** |
| `jemalloc` (`LD_PRELOAD`) | 30.5 MiB | 20.0 MiB | 62,205 | 339.5 µs | 2,474.8 µs | 32.11 µs | 0 | **PASS** |

## 2. 8 vCPU Allocator Screening & 3-Round Confirmation (`n2-standard-8`, Fixed 100K, 32c, 70/30, WAL+FULL)

> Short screening runs (30s warm-up + 90s measurement + 15s idle/checkpoint) measure arena contention & working memory and are NOT presented as multi-hour retention proof.

| Phase / Profile (8 vCPU) | Peak RSS | Post-CKPT RSS | TPS | Read p99 | Write p99 | CPU/op | Conflicts | Lost Updates | Status |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| Screen: `default_glibc` | 82.96 MiB | 83.04 MiB | 57,914 | 153.8 µs | 2858.7 µs | 34.35 µs | 2520 | 0 | **PASS** |
| Screen: `arena_2` | 26.98 MiB | 26.69 MiB | 56,379 | 177.5 µs | 2911.9 µs | 37.72 µs | 2447 | 0 | **PASS** |
| Screen: `arena_4` | 37.70 MiB | 37.05 MiB | 58,394 | 160.8 µs | 2765.6 µs | 36.05 µs | 2484 | 0 | **PASS** |
| Screen: `arena_8` | 50.98 MiB | 50.53 MiB | 58,650 | 158.3 µs | 2774.6 µs | 35.37 µs | 2678 | 0 | **PASS** |
| **3x Median: `arena_4`** | **37.96 MiB** | **37.60 MiB** | **58,536** | **160.8 µs** | **2799.8 µs** | **35.91 µs** | 2419 | 0 | **PASS** |
| **3x Median: `arena_8`** | **49.41 MiB** | **48.93 MiB** | **59,898** | **150.7 µs** | **2703.4 µs** | **34.60 µs** | 2681 | 0 | **PASS** |

## 3. 16 vCPU & 32 vCPU Status

- **16 vCPU (`n2-standard-16`):** **`NOT RUN`** — GCP project quota `CPUS_ALL_REGIONS = 16`, with 4 vCPUs actively held by untouched `siftwake-bench-linux` (12 vCPU free headroom).

- **32 vCPU (`n2-standard-32`):** **`NOT RUN`** — Exceeds GCP project quota `CPUS_ALL_REGIONS = 16`.


## 4. Data-Driven Production Policy Recommendation

- **`<= 4 vCPU`:** Keep **`M_ARENA_MAX = 2`** (already deployed in `4972a63`: `-82.6%` Peak RSS, `+0.7%` TPS, zero lost updates).
- **`5..=8 vCPU`:** Measured 8 vCPU data proves `arena_2` degrades Read p99 by `+15.4%` (`153.8 -> 177.5 µs`) due to arena lock contention, whereas **`M_ARENA_MAX = 4`** cuts Peak RSS by **`-54.2%` (`83.0 -> 38.0 MiB`)** while **increasing TPS (`+1.1%`)** and **improving Write p99 (`-2.1%`)** (and `arena_8` delivers max TPS `+3.4%` at `49.4 MiB`, `-40.4%`). Recommended candidate for 5–8 vCPU: **`M_ARENA_MAX = 4`** (or `8` for latency-first profiles).
- **`> 8 vCPU`:** Keep system default until 16/32 vCPU hardware is directly benchmarked (never extrapolate `cpu_count / 2` blindly).

