# DovetailDB Embedded Startup & Shutdown Benchmark (§9)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.

- **Linux Cold Page-Cache Drop Verified (`drop_caches=3`):** `True`

- **Windows Cold Page-Cache Drop Verified:** `False` (Windows lacks `/proc/sys/vm/drop_caches`; OS page cache may remain warm across copies — explicitly reported).


## Linux x64 (4 vCPU)

| Scale | State | Cache | Drop? | DB MiB | WAL MiB | Open (ms) | Usable (ms) | 1st Q (µs) | 1st Prep (µs) | CKPT (ms) | Close (ms) | Peak RSS |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `empty` | `clean` | `cold` | True | 0.0 | 0.2 | 6.17 | 11.63 | 5466.9 | 1525.1 | 2.38 | 0.11 | 4.7 MiB |
| `empty` | `clean` | `warm` | False | 0.0 | 0.2 | 0.35 | 0.39 | 44.9 | 9.0 | 4.24 | 0.09 | 4.7 MiB |
| `empty` | `pending_wal` | `cold` | True | 0.1 | 2.0 | 14.34 | 17.23 | 2889.9 | 21.4 | 10.11 | 0.15 | 6.1 MiB |
| `empty` | `pending_wal` | `warm` | False | 0.1 | 2.0 | 4.57 | 4.64 | 64.7 | 12.7 | 9.44 | 0.13 | 6.2 MiB |
| `empty` | `controlled_crash` | `cold` | True | 0.1 | 1.0 | 6.96 | 9.75 | 2791.6 | 21.2 | 6.03 | 0.12 | 5.7 MiB |
| `empty` | `controlled_crash` | `warm` | False | 0.1 | 1.0 | 2.55 | 2.61 | 58.5 | 14.5 | 7.59 | 0.13 | 5.7 MiB |
| `empty` | `post_vacuum` | `cold` | True | 0.0 | 0.0 | 1.09 | 1.53 | 439.4 | 11.9 | 2.40 | 0.09 | 4.7 MiB |
| `empty` | `post_vacuum` | `warm` | False | 0.0 | 0.0 | 0.23 | 0.25 | 20.4 | 7.0 | 4.14 | 0.08 | 4.6 MiB |
| `100k` | `clean` | `cold` | True | 3.6 | 0.2 | 6.97 | 10.17 | 3197.6 | 47.8 | 3.05 | 0.14 | 5.3 MiB |
| `100k` | `clean` | `warm` | False | 3.6 | 0.2 | 0.43 | 0.53 | 97.5 | 15.4 | 8.42 | 0.13 | 5.2 MiB |
| `100k` | `pending_wal` | `cold` | True | 3.6 | 2.0 | 26.75 | 28.97 | 2220.0 | 22.2 | 6.69 | 0.20 | 6.2 MiB |
| `100k` | `pending_wal` | `warm` | False | 3.6 | 2.0 | 4.76 | 4.84 | 78.6 | 14.3 | 10.23 | 0.18 | 6.2 MiB |
| `100k` | `controlled_crash` | `cold` | True | 3.6 | 1.0 | 16.26 | 18.75 | 2483.1 | 21.8 | 6.19 | 0.13 | 5.9 MiB |
| `100k` | `controlled_crash` | `warm` | False | 3.6 | 1.0 | 2.56 | 2.63 | 79.6 | 13.4 | 9.12 | 0.11 | 5.8 MiB |
| `100k` | `post_vacuum` | `cold` | True | 3.2 | 0.0 | 1.48 | 4.37 | 2885.1 | 26.3 | 2.43 | 0.11 | 5.2 MiB |
| `100k` | `post_vacuum` | `warm` | False | 3.2 | 0.0 | 0.27 | 0.36 | 89.1 | 13.2 | 7.26 | 0.09 | 5.2 MiB |
| `1m` | `clean` | `cold` | True | 35.6 | 0.2 | 6.59 | 13.02 | 6433.2 | 38.5 | 3.19 | 0.14 | 5.3 MiB |
| `1m` | `clean` | `warm` | False | 35.6 | 0.2 | 0.43 | 0.54 | 102.3 | 16.4 | 72.40 | 0.12 | 5.3 MiB |
| `1m` | `pending_wal` | `cold` | True | 35.6 | 2.0 | 9.12 | 11.33 | 2209.9 | 22.5 | 8.99 | 0.20 | 6.2 MiB |
| `1m` | `pending_wal` | `warm` | False | 35.6 | 2.0 | 4.91 | 4.99 | 84.8 | 16.0 | 75.38 | 0.18 | 6.4 MiB |
| `1m` | `controlled_crash` | `cold` | True | 35.6 | 1.0 | 9.04 | 11.62 | 2578.4 | 27.0 | 6.12 | 0.14 | 5.8 MiB |
| `1m` | `controlled_crash` | `warm` | False | 35.6 | 1.0 | 2.46 | 2.55 | 81.9 | 13.7 | 73.64 | 0.13 | 5.8 MiB |
| `1m` | `post_vacuum` | `cold` | True | 31.7 | 0.0 | 1.53 | 4.93 | 3400.3 | 29.2 | 2.61 | 0.11 | 5.2 MiB |
| `1m` | `post_vacuum` | `warm` | False | 31.7 | 0.0 | 0.29 | 0.40 | 108.7 | 15.0 | 54.86 | 0.11 | 5.3 MiB |
| `10m` | `clean` | `cold` | True | 355.2 | 0.2 | 3.33 | 7.95 | 4617.4 | 34.9 | 2.56 | 0.09 | 5.1 MiB |
| `10m` | `clean` | `warm` | False | 355.2 | 0.2 | 0.41 | 0.51 | 105.8 | 14.3 | 1404.15 | 0.17 | 5.3 MiB |
| `10m` | `pending_wal` | `cold` | True | 355.2 | 2.0 | 15.94 | 19.62 | 3681.0 | 24.4 | 8.06 | 0.18 | 6.2 MiB |
| `10m` | `pending_wal` | `warm` | False | 355.2 | 2.0 | 4.42 | 4.49 | 71.6 | 14.0 | 1407.24 | 0.19 | 6.4 MiB |
| `10m` | `controlled_crash` | `cold` | True | 355.2 | 1.0 | 11.68 | 14.38 | 2708.1 | 21.3 | 6.51 | 0.15 | 5.8 MiB |
| `10m` | `controlled_crash` | `warm` | False | 355.2 | 1.0 | 2.57 | 2.65 | 84.7 | 13.8 | 1407.13 | 0.14 | 5.8 MiB |
| `10m` | `post_vacuum` | `cold` | True | 316.5 | 0.0 | 2.41 | 6.52 | 4110.8 | 23.9 | 2.26 | 0.12 | 5.2 MiB |
| `10m` | `post_vacuum` | `warm` | False | 316.5 | 0.0 | 0.27 | 0.36 | 99.4 | 13.5 | 1244.86 | 0.38 | 5.3 MiB |

## Windows x64 (4 vCPU)

| Scale | State | Cache | Drop? | DB MiB | WAL MiB | Open (ms) | Usable (ms) | 1st Q (µs) | 1st Prep (µs) | CKPT (ms) | Close (ms) | Peak RSS |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `empty` | `clean` | `cold` | False | 0.0 | 0.2 | 10.80 | 10.90 | 98.4 | 24.2 | 14.17 | 0.47 | 3.9 MiB |
| `empty` | `clean` | `warm` | False | 0.0 | 0.2 | 5.82 | 5.91 | 93.9 | 22.6 | 11.95 | 0.68 | 3.9 MiB |
| `empty` | `pending_wal` | `cold` | False | 0.1 | 2.0 | 16.92 | 17.06 | 139.9 | 24.9 | 18.95 | 0.79 | 5.3 MiB |
| `empty` | `pending_wal` | `warm` | False | 0.1 | 2.0 | 11.29 | 11.43 | 133.5 | 24.6 | 21.39 | 0.87 | 5.3 MiB |
| `empty` | `controlled_crash` | `cold` | False | 0.1 | 1.0 | 18.82 | 18.96 | 136.9 | 25.9 | 17.11 | 0.74 | 4.8 MiB |
| `empty` | `controlled_crash` | `warm` | False | 0.1 | 1.0 | 12.97 | 13.10 | 128.8 | 22.9 | 16.34 | 0.61 | 4.8 MiB |
| `empty` | `post_vacuum` | `cold` | False | 0.0 | 0.0 | 9.96 | 10.03 | 63.1 | 13.4 | 12.42 | 0.60 | 4.2 MiB |
| `empty` | `post_vacuum` | `warm` | False | 0.0 | 0.0 | 1.74 | 1.81 | 70.1 | 25.5 | 11.91 | 0.66 | 4.2 MiB |
| `100k` | `clean` | `cold` | False | 3.6 | 0.2 | 10.82 | 11.02 | 204.6 | 27.9 | 22.02 | 0.71 | 4.4 MiB |
| `100k` | `clean` | `warm` | False | 3.6 | 0.2 | 6.21 | 6.40 | 188.5 | 25.7 | 18.94 | 0.53 | 4.4 MiB |
| `100k` | `pending_wal` | `cold` | False | 3.6 | 2.0 | 14.79 | 14.94 | 154.7 | 23.7 | 35.80 | 0.88 | 5.5 MiB |
| `100k` | `pending_wal` | `warm` | False | 3.6 | 2.0 | 10.30 | 10.46 | 161.0 | 25.3 | 23.57 | 0.82 | 5.5 MiB |
| `100k` | `controlled_crash` | `cold` | False | 3.6 | 1.0 | 14.27 | 14.44 | 167.5 | 24.3 | 21.98 | 0.81 | 4.9 MiB |
| `100k` | `controlled_crash` | `warm` | False | 3.6 | 1.0 | 8.69 | 8.85 | 164.2 | 25.3 | 22.50 | 0.79 | 4.9 MiB |
| `100k` | `post_vacuum` | `cold` | False | 3.2 | 0.0 | 10.61 | 10.81 | 201.5 | 27.5 | 22.73 | 0.74 | 4.4 MiB |
| `100k` | `post_vacuum` | `warm` | False | 3.2 | 0.0 | 1.55 | 1.74 | 190.6 | 26.4 | 21.82 | 0.69 | 4.4 MiB |
| `1m` | `clean` | `cold` | False | 35.6 | 0.2 | 15.41 | 15.61 | 198.6 | 24.7 | 141.47 | 0.64 | 4.5 MiB |
| `1m` | `clean` | `warm` | False | 35.6 | 0.2 | 10.14 | 10.33 | 198.1 | 25.0 | 145.21 | 0.86 | 4.5 MiB |
| `1m` | `pending_wal` | `cold` | False | 35.6 | 2.0 | 15.61 | 15.78 | 163.9 | 24.8 | 258.81 | 1.06 | 5.6 MiB |
| `1m` | `pending_wal` | `warm` | False | 35.6 | 2.0 | 11.98 | 12.14 | 163.5 | 25.3 | 267.22 | 1.03 | 5.6 MiB |
| `1m` | `controlled_crash` | `cold` | False | 35.6 | 1.0 | 15.24 | 15.42 | 176.1 | 24.7 | 158.44 | 0.90 | 5.0 MiB |
| `1m` | `controlled_crash` | `warm` | False | 35.6 | 1.0 | 9.90 | 10.08 | 180.7 | 24.7 | 179.23 | 0.86 | 5.0 MiB |
| `1m` | `post_vacuum` | `cold` | False | 31.7 | 0.0 | 11.04 | 11.25 | 213.5 | 26.3 | 162.76 | 0.90 | 4.5 MiB |
| `1m` | `post_vacuum` | `warm` | False | 31.7 | 0.0 | 1.98 | 2.24 | 259.1 | 35.1 | 129.11 | 0.97 | 4.5 MiB |
| `10m` | `clean` | `cold` | False | 355.2 | 0.2 | 11.61 | 11.83 | 221.5 | 26.2 | 2666.26 | 0.80 | 4.5 MiB |
| `10m` | `clean` | `warm` | False | 355.2 | 0.2 | 7.71 | 8.00 | 282.3 | 28.9 | 2774.95 | 0.85 | 4.5 MiB |
| `10m` | `pending_wal` | `cold` | False | 355.2 | 2.0 | 15.79 | 15.96 | 166.6 | 25.2 | 2490.84 | 1.07 | 5.6 MiB |
| `10m` | `pending_wal` | `warm` | False | 355.2 | 2.0 | 12.90 | 13.06 | 166.1 | 25.5 | 2340.79 | 0.86 | 5.6 MiB |
| `10m` | `controlled_crash` | `cold` | False | 355.2 | 1.0 | 14.60 | 14.78 | 180.8 | 25.8 | 2660.91 | 1.00 | 5.0 MiB |
| `10m` | `controlled_crash` | `warm` | False | 355.2 | 1.0 | 11.68 | 11.86 | 181.2 | 25.3 | 2622.45 | 0.92 | 5.0 MiB |
| `10m` | `post_vacuum` | `cold` | False | 316.5 | 0.0 | 11.29 | 11.49 | 207.6 | 25.7 | 2614.72 | 0.84 | 4.5 MiB |
| `10m` | `post_vacuum` | `warm` | False | 316.5 | 0.0 | 2.09 | 2.36 | 263.0 | 35.9 | 2685.93 | 0.80 | 4.5 MiB |
