# Critical Correctness & Concurrency Analysis (§6)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.


## Linux x64 (4 vCPU)

- **DML Atomicity:** `12/12 PASS`
- **MVCC Long Snapshot (20K Hot Updates + GC + Reopen):** `PASS` (Peak RSS `17.82 MiB` -> Post-CKPT `17.82 MiB`)
- **Concurrent Matrix (35 cells, 1..64 writers × 5 distributions):** **`lost_updates = 0`**, `per_key_ok = True`, `integrity_ok = True`, `client_retry_cap_aborts = 0`


| Distribution | Writers | Logical OK | Attempts | 40001 Conflicts | Retry Rate % | Max Retries | Cap Aborts | p99 (µs) | Lost Updates | Per-Key & IC |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `same_hot_key` | 1 | 150 | 150 | 0 | 0.00% | 0 | 0 | 1257 | **0** | OK |
| `same_hot_key` | 2 | 300 | 370 | 70 | 18.92% | 70 | 0 | 1468 | **0** | OK |
| `same_hot_key` | 4 | 600 | 1034 | 434 | 41.97% | 103 | 0 | 1997 | **0** | OK |
| `same_hot_key` | 8 | 640 | 1705 | 1065 | 62.46% | 147 | 0 | 56302 | **0** | OK |
| `same_hot_key` | 16 | 1280 | 5530 | 4250 | 76.85% | 237 | 0 | 112787 | **0** | OK |
| `same_hot_key` | 32 | 1280 | 8754 | 7474 | 85.38% | 278 | 0 | 230361 | **0** | OK |
| `same_hot_key` | 64 | 2560 | 35581 | 33021 | 92.81% | 447 | 0 | 428021 | **0** | OK |
| `multi_hot_16` | 1 | 150 | 150 | 0 | 0.00% | 0 | 0 | 1237 | **0** | OK |
| `multi_hot_16` | 2 | 300 | 350 | 50 | 14.29% | 5 | 0 | 1581 | **0** | OK |
| `multi_hot_16` | 4 | 600 | 1097 | 497 | 45.30% | 12 | 0 | 2358 | **0** | OK |
| `multi_hot_16` | 8 | 1200 | 3544 | 2344 | 66.14% | 21 | 0 | 3634 | **0** | OK |
| `multi_hot_16` | 16 | 2400 | 11780 | 9380 | 79.63% | 41 | 0 | 7612 | **0** | OK |
| `multi_hot_16` | 32 | 3200 | 23837 | 20637 | 86.58% | 63 | 0 | 17234 | **0** | OK |
| `multi_hot_16` | 64 | 6400 | 70462 | 64062 | 90.92% | 114 | 0 | 42092 | **0** | OK |
| `disjoint_keys` | 1 | 150 | 150 | 0 | 0.00% | 0 | 0 | 1470 | **0** | OK |
| `disjoint_keys` | 2 | 300 | 300 | 0 | 0.00% | 0 | 0 | 1353 | **0** | OK |
| `disjoint_keys` | 4 | 600 | 600 | 0 | 0.00% | 0 | 0 | 1530 | **0** | OK |
| `disjoint_keys` | 8 | 1200 | 1200 | 0 | 0.00% | 0 | 0 | 1857 | **0** | OK |
| `disjoint_keys` | 16 | 2400 | 2400 | 0 | 0.00% | 0 | 0 | 2025 | **0** | OK |
| `disjoint_keys` | 32 | 3200 | 3200 | 0 | 0.00% | 0 | 0 | 2634 | **0** | OK |
| `disjoint_keys` | 64 | 6400 | 6400 | 0 | 0.00% | 0 | 0 | 3202 | **0** | OK |
| `uniform_1k` | 1 | 150 | 150 | 0 | 0.00% | 0 | 0 | 1183 | **0** | OK |
| `uniform_1k` | 2 | 300 | 300 | 0 | 0.00% | 0 | 0 | 1374 | **0** | OK |
| `uniform_1k` | 4 | 600 | 615 | 15 | 2.44% | 5 | 0 | 1507 | **0** | OK |
| `uniform_1k` | 8 | 1200 | 1233 | 33 | 2.68% | 8 | 0 | 2158 | **0** | OK |
| `uniform_1k` | 16 | 2400 | 2560 | 160 | 6.25% | 12 | 0 | 1982 | **0** | OK |
| `uniform_1k` | 32 | 3200 | 3881 | 681 | 17.55% | 14 | 0 | 2421 | **0** | OK |
| `uniform_1k` | 64 | 6400 | 10060 | 3660 | 36.38% | 22 | 0 | 4570 | **0** | OK |
| `zipf_1k` | 1 | 150 | 150 | 0 | 0.00% | 0 | 0 | 1206 | **0** | OK |
| `zipf_1k` | 2 | 300 | 310 | 10 | 3.23% | 5 | 0 | 1568 | **0** | OK |
| `zipf_1k` | 4 | 600 | 715 | 115 | 16.08% | 13 | 0 | 2010 | **0** | OK |
| `zipf_1k` | 8 | 1200 | 1806 | 606 | 33.55% | 27 | 0 | 2728 | **0** | OK |
| `zipf_1k` | 16 | 2400 | 5443 | 3043 | 55.91% | 107 | 0 | 12196 | **0** | OK |
| `zipf_1k` | 32 | 3200 | 10665 | 7465 | 70.00% | 151 | 0 | 40042 | **0** | OK |
| `zipf_1k` | 64 | 6400 | 30688 | 24288 | 79.14% | 263 | 0 | 111192 | **0** | OK |

## Windows x64 (4 vCPU)

- **DML Atomicity:** `12/12 PASS`
- **MVCC Long Snapshot (20K Hot Updates + GC + Reopen):** `PASS` (Peak RSS `13.93 MiB` -> Post-CKPT `8.05 MiB`)
- **Concurrent Matrix (35 cells, 1..64 writers × 5 distributions):** **`lost_updates = 0`**, `per_key_ok = True`, `integrity_ok = True`, `client_retry_cap_aborts = 219`


| Distribution | Writers | Logical OK | Attempts | 40001 Conflicts | Retry Rate % | Max Retries | Cap Aborts | p99 (µs) | Lost Updates | Per-Key & IC |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `same_hot_key` | 1 | 150 | 150 | 0 | 0.00% | 0 | 0 | 4402 | **0** | OK |
| `same_hot_key` | 2 | 300 | 504 | 204 | 40.48% | 203 | 0 | 4096 | **0** | OK |
| `same_hot_key` | 4 | 600 | 1700 | 1100 | 64.71% | 351 | 0 | 4918 | **0** | OK |
| `same_hot_key` | 8 | 639 | 4035 | 3396 | 84.16% | 512 | 1 | 297366 | **0** | OK |
| `same_hot_key` | 16 | 1266 | 14998 | 13732 | 91.56% | 512 | 14 | 378650 | **0** | OK |
| `same_hot_key` | 32 | 1247 | 31606 | 30359 | 96.06% | 512 | 33 | 660139 | **0** | OK |
| `same_hot_key` | 64 | 2416 | 99359 | 96943 | 97.57% | 512 | 144 | 648759 | **0** | OK |
| `multi_hot_16` | 1 | 150 | 150 | 0 | 0.00% | 0 | 0 | 5117 | **0** | OK |
| `multi_hot_16` | 2 | 300 | 439 | 139 | 31.66% | 13 | 0 | 6779 | **0** | OK |
| `multi_hot_16` | 4 | 600 | 1324 | 724 | 54.68% | 35 | 0 | 9830 | **0** | OK |
| `multi_hot_16` | 8 | 1200 | 4744 | 3544 | 74.70% | 41 | 0 | 17155 | **0** | OK |
| `multi_hot_16` | 16 | 2400 | 16870 | 14470 | 85.77% | 84 | 0 | 36400 | **0** | OK |
| `multi_hot_16` | 32 | 3200 | 36071 | 32871 | 91.13% | 129 | 0 | 71461 | **0** | OK |
| `multi_hot_16` | 64 | 6400 | 111839 | 105439 | 94.28% | 318 | 0 | 165357 | **0** | OK |
| `disjoint_keys` | 1 | 150 | 150 | 0 | 0.00% | 0 | 0 | 4079 | **0** | OK |
| `disjoint_keys` | 2 | 300 | 300 | 0 | 0.00% | 0 | 0 | 6811 | **0** | OK |
| `disjoint_keys` | 4 | 600 | 600 | 0 | 0.00% | 0 | 0 | 8145 | **0** | OK |
| `disjoint_keys` | 8 | 1200 | 1200 | 0 | 0.00% | 0 | 0 | 6727 | **0** | OK |
| `disjoint_keys` | 16 | 2400 | 2400 | 0 | 0.00% | 0 | 0 | 7726 | **0** | OK |
| `disjoint_keys` | 32 | 3200 | 3200 | 0 | 0.00% | 0 | 0 | 6318 | **0** | OK |
| `disjoint_keys` | 64 | 6400 | 6400 | 0 | 0.00% | 0 | 0 | 7556 | **0** | OK |
| `uniform_1k` | 1 | 150 | 150 | 0 | 0.00% | 0 | 0 | 5646 | **0** | OK |
| `uniform_1k` | 2 | 300 | 300 | 0 | 0.00% | 0 | 0 | 9697 | **0** | OK |
| `uniform_1k` | 4 | 600 | 601 | 1 | 0.17% | 1 | 0 | 9034 | **0** | OK |
| `uniform_1k` | 8 | 1200 | 1260 | 60 | 4.76% | 15 | 0 | 7710 | **0** | OK |
| `uniform_1k` | 16 | 2400 | 2586 | 186 | 7.19% | 12 | 0 | 7729 | **0** | OK |
| `uniform_1k` | 32 | 3200 | 3869 | 669 | 17.29% | 19 | 0 | 11220 | **0** | OK |
| `uniform_1k` | 64 | 6400 | 9255 | 2855 | 30.85% | 28 | 0 | 9432 | **0** | OK |
| `zipf_1k` | 1 | 150 | 150 | 0 | 0.00% | 0 | 0 | 5377 | **0** | OK |
| `zipf_1k` | 2 | 300 | 325 | 25 | 7.69% | 11 | 0 | 7548 | **0** | OK |
| `zipf_1k` | 4 | 600 | 796 | 196 | 24.62% | 15 | 0 | 8491 | **0** | OK |
| `zipf_1k` | 8 | 1200 | 2341 | 1141 | 48.74% | 53 | 0 | 37074 | **0** | OK |
| `zipf_1k` | 16 | 2400 | 8620 | 6220 | 72.16% | 160 | 0 | 74514 | **0** | OK |
| `zipf_1k` | 32 | 3200 | 20288 | 17088 | 84.23% | 446 | 0 | 233492 | **0** | OK |
| `zipf_1k` | 64 | 6373 | 67271 | 60898 | 90.53% | 512 | 27 | 408982 | **0** | OK |
