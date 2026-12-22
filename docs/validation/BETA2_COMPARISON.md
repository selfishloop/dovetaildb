# v0.2.0-beta.2 compared with PostgreSQL 18 and SQLite

Measured on 2026-12-22 with commit `f245187`, whose engine code is the same as in `v0.2.0-beta.2`. `1558138` is the build of our previous comparison. Figures are medians; **bold** ratios are the ones where DovetailDB is slower. Raw data and scripts: [cloud/beta2_f245187/](cloud/beta2_f245187/).

- **Linux:** GCP `n2-standard-4`, SQLite 3.45.1. **Windows:** Azure `Standard_D4s_v5`, a different machine and disk, so do not compare the two systems with each other.
- PostgreSQL: 15 scenarios, 4 rounds on Linux, 3 on Windows, new and old build in alternating order. SQLite: 3 rounds per scenario; the core and scale groups ran 3 times that way.
- Correctness on both systems: workspace tests 137/137, durability 9/9, crash failpoints 9/9. Random `ALTER TABLE` scenarios without a wrong answer: 6,000 on Linux, 2,000 on Windows.

## Where DovetailDB is slower

- **Writes next to full table scans:** 1,386 per second, SQLite 58,099. This is the largest gap. It is older than the correctness fixes, which halved the figure again.
- **Index reads inside the application:** 203,413 per second with 4 readers, SQLite 338,322; next to 2 writers 54,402 against 164,785.
- **Durable writes over 32 connections:** 0.70x PostgreSQL on Linux, 0.54x on Windows. Mixed 70/30 work: 1.19x on Linux, but 0.51x on Windows.
- **Recovery of 100K rows from the WAL, churn with `VACUUM`, and encryption** against SQLite (its database is not encrypted here).
- **Slower than `1558138`:** foreign keys with cascade (76.1 against 64.7 ms on Linux, 131.0 against 117.8 ms on Windows) and the insert of 1M rows, 1,133 ms against 887 ms on Linux and 2,020 ms against 1,843 ms on Windows. Cause: not investigated.

## PostgreSQL 18, Linux

| Scenario (per second) | beta.2 | PostgreSQL 18 | beta.2 / PG | Range over rounds | `1558138` | Memory MiB (ours / PG) |
|---|---:|---:|---:|---:|---:|---:|
| select_1 | 56,277 | 48,013 | 1.17x | 1.00-1.46 | 58,779 | 104 / 86 |
| prepared_pk | 50,972 | 35,381 | 1.44x | 1.33-1.60 | 53,897 | 104 / 86 |
| concurrent_select_32c | 154,937 | 92,780 | 1.67x | 1.66-1.72 | 150,918 | 105 / 84 |
| concurrent_durable_write_32c | 25,018 | 35,989 | **0.70x** | 0.67-0.72 | 23,409 | 110 / 73 |
| mixed_oltp_70_30_32c | 73,610 | 61,631 | 1.19x | 1.18-1.23 | 68,636 | 113 / 76 |
| batch_insert_100k | 300,741 | 202,627 | 1.48x | 1.38-1.51 | 294,471 | 113 / 96 |
| pipeline_d128_100k | 374,189 | 196,031 | 1.91x | 1.85-1.92 | 357,730 | 113 / 87 |
| range_scan_10k_x50 | 309.8 | 282.0 | 1.10x | 0.92-1.80 | 49.0 | 113 / 92 |
| count_sum_1m | 27.6 | 29.5 | **0.94x** | 0.87-0.97 | 28.9 | 113 / 151 |
| group_by_1m_1k | 21.2 | 13.6 | 1.56x | 1.49-1.58 | 21.9 | 113 / 153 |
| join_3table_50k | 145.8 | 57.4 | 2.54x | 2.53-2.56 | 18.9 | 113 / 92 |
| order_by_topk_1m | 25.7 | 15.7 | 1.64x | 1.55-1.70 | 26.4 | 113 / 152 |
| jsonb_gin_indexed_x100 | 887.0 | 667.8 | 1.33x | 1.29-1.48 | 909.2 | 113 / 92 |
| large_stream_100k | 2,464,258 | 2,902,480 | **0.85x** | 0.80-0.87 | 2,153,774 | 113 / 91 |
| conn_memory_100_idle | 5,015 | 147.4 | 34.03x | 31.90-36.89 | 5,053 | 116 / 215 |

## PostgreSQL 18, Windows

| Scenario (per second) | beta.2 | PostgreSQL 18 | beta.2 / PG | Range over rounds | `1558138` | Memory MiB (ours / PG) |
|---|---:|---:|---:|---:|---:|---:|
| select_1 | 27,422 | 26,356 | 1.04x | 1.00-1.08 | 27,447 | 104 / 35 |
| prepared_pk | 27,325 | 22,590 | 1.21x | 1.19-1.23 | 27,120 | 104 / 35 |
| concurrent_select_32c | 99,677 | 76,490 | 1.30x | 1.30-1.32 | 97,484 | 104 / 30 |
| concurrent_durable_write_32c | 4,830 | 8,892 | **0.54x** | 0.49-0.55 | 4,845 | 105 / 30 |
| mixed_oltp_70_30_32c | 15,693 | 30,712 | **0.51x** | 0.48-0.52 | 16,083 | 105 / 30 |
| batch_insert_100k | 149,239 | 131,222 | 1.14x | 1.14-1.29 | 149,440 | 106 / 35 |
| pipeline_d128_100k | 241,603 | 187,923 | 1.29x | 1.27-1.39 | 234,531 | 106 / 30 |
| range_scan_10k_x50 | 295.1 | 256.5 | 1.15x | 0.54-1.47 | 35.5 | 106 / 35 |
| count_sum_1m | 32.3 | 11.5 | 2.80x | 2.75-2.92 | 33.2 | 106 / 35 |
| group_by_1m_1k | 23.4 | 7.56 | 3.10x | 3.05-3.29 | 23.7 | 106 / 36 |
| join_3table_50k | 159.2 | 39.0 | 4.08x | 3.98-4.08 | 10.7 | 106 / 36 |
| order_by_topk_1m | 31.2 | 11.7 | 2.67x | 2.65-2.67 | 31.7 | 106 / 35 |
| jsonb_gin_indexed_x100 | 708.3 | 638.6 | 1.11x | 1.09-1.19 | 716.9 | 106 / 36 |
| large_stream_100k | 1,999,831 | 2,046,001 | **0.98x** | 0.94-1.00 | 1,414,913 | 106 / 35 |
| conn_memory_100_idle | 3,300 | 21.2 | 155.43x | 127.65-173.95 | 3,297 | 110 / 472 |

Memory is what the benchmark reports as PSS; on Windows it is not measured the same way as on Linux.

## SQLite, Linux: 24 of 32 scenarios at least as fast

| Scenario | beta.2 ms | SQLite ms | Speedup | `1558138` ms | Peak memory (ours / SQLite) | Disk (ours / SQLite) |
|---|---:|---:|---:|---:|---:|---:|
| 10K Prepared SQL PK Reads | 4.0 | 14.7 | 3.67x | 3.9 | 7.5 MiB / 5.1 MiB | 1.1 MiB / 0.2 MiB |
| 10K PK Reads (C-ABI vs C-ABI) | 5.8 | 14.6 | 2.51x | 5.3 | 8.6 MiB / 5.1 MiB | 1.1 MiB / 0.2 MiB |
| 10K SQL INSERT (1 Txn, FULL) | 6.0 | 6.6 | 1.10x | 5.7 | 8.8 MiB / 6.1 MiB | 1.1 MiB / 0.4 MiB |
| Durable Commit 1W x 400 (FULL) | 121.7 | 372.9 | 3.06x | 117.2 | 5.5 MiB / 5.2 MiB | 0.3 MiB / 0.0 MiB |
| Durable Commit 8W x 50 (FULL) | 35.8 | 579.7 | 16.19x | 34.1 | 5.6 MiB / 6.4 MiB | 0.3 MiB / 0.0 MiB |
| Durable Commit 8W (SQ AppMutex) | 36.7 | 365.4 | 9.96x | 35.7 | 5.7 MiB / 6.4 MiB | 0.3 MiB / 0.0 MiB |
| 3-Table Star JOIN + GROUP BY | 5.4 | 24.9 | 4.61x | 5.1 | 15.7 MiB / 7.1 MiB | 2.1 MiB / 0.9 MiB |
| 50K JSONB Load + @> Filter | 38.7 | 42.0 | 1.09x | 37.4 | 20.8 MiB / 14.5 MiB | 4.1 MiB / 3.0 MiB |
| 50K FTS Index Build + Top-20 | 104.8 | 151.5 | 1.45x | 105.2 | 41.9 MiB / 29.8 MiB | 13.6 MiB / 10.4 MiB |
| 1M SQL INSERT (4096/txn)+ckpt | 1132.6 | 1269.6 | 1.12x | 887.2 | 86.6 MiB / 71.5 MiB | 87.8 MiB / 72.2 MiB |
| 1M SQL SELECT * (5 col, 64M) | 118.2 | 226.2 | 1.91x | 116.9 | 70.1 MiB / 71.0 MiB | 87.8 MiB / 72.1 MiB |
| 1M SQL SELECT * (5 col, 16M) | 98.6 | 209.1 | 2.12x | 97.7 | 21.3 MiB / 21.2 MiB | 87.8 MiB / 72.1 MiB |
| 1M SQL COUNT+SUM & GROUP BY | 151.2 | 427.9 | 2.83x | 148.9 | 70.2 MiB / 116.8 MiB | 87.8 MiB / 72.1 MiB |
| 1M SQL ORDER BY DESC LIMIT 20 | 78.0 | 99.9 | 1.28x | 75.7 | 70.1 MiB / 71.0 MiB | 87.8 MiB / 72.1 MiB |
| 1M SQL SELECT * LIMIT 10 | 0.4 | 0.3 | **0.75x** | 0.4 | 5.8 MiB / 4.7 MiB | 87.8 MiB / 72.1 MiB |
| 250K Shuffled PK (16M) + Zipf | 514.9 | 2307.0 | 4.48x | 635.5 | 30.0 MiB / 23.7 MiB | 22.9 MiB / 15.6 MiB |
| Churn 100K->Upd/Del->VACUUM | 310.2 | 185.8 | **0.60x** | 314.8 | 41.9 MiB / 15.8 MiB | 5.6 MiB / 5.1 MiB |
| YCSB Mixed 8R+4W (WAL+FULL) | 34.0 | 227.2 | 6.68x | 30.0 | 9.3 MiB / 8.1 MiB | 1.3 MiB / 1.1 MiB |
| Long Snapshot + 20K Hot Upd | 20.2 | 15.3 | **0.76x** | 17.8 | 10.6 MiB / 5.1 MiB | 0.5 MiB / 0.1 MiB |
| 2x Secondary Idx 100K + Range | 156.3 | 180.7 | 1.16x | 155.5 | 18.5 MiB / 9.9 MiB | 6.7 MiB / 4.2 MiB |
| 100K Uncheckpointed WAL Replay | 18.2 | 3.4 | **0.19x** | 17.9 | 13.0 MiB / 10.1 MiB | 6.0 MiB / 5.2 MiB |
| 500x64KiB Overflow + VACUUM | 239.6 | 524.9 | 2.19x | 245.1 | 54.1 MiB / 55.8 MiB | 0.4 MiB / 15.9 MiB |
| OS Kill + Torn WAL/DWB Recovery | 1.1 | 0.9 | **0.82x** | 1.1 | 6.1 MiB / 5.1 MiB | 0.3 MiB / 0.5 MiB |
| 8W Hotspot Transfer (Conflicts) | 101.5 | 449.6 | 4.43x | 94.8 | 6.3 MiB / 6.6 MiB | 0.3 MiB / 0.0 MiB |
| 50MiB Single Txn RB+CMT (16M) | 276.6 | 710.1 | 2.57x | 270.0 | 22.0 MiB / 21.6 MiB | 8.4 MiB / 59.1 MiB |
| FK CASCADE + UNIQUE+CHECK+TRIG | 76.1 | 72.7 | **0.96x** | 64.7 | 15.7 MiB / 5.8 MiB | 3.6 MiB / 0.8 MiB |
| 300Kx50K JOIN+GB+Sort (16M) | 127.9 | 533.3 | 4.17x | 134.9 | 31.0 MiB / 44.6 MiB | 19.3 MiB / 15.8 MiB |
| S3-FIFO 128M Scan vs 8M Hot | 63.9 | 152.4 | 2.38x | 60.4 | 76.3 MiB / 71.6 MiB | 140.6 MiB / 172.3 MiB |
| Multi-Proc Lock + Kill Release | 1.5 | 1.1 | **0.73x** | 1.5 | 5.6 MiB / 5.1 MiB | 0.3 MiB / 0.1 MiB |
| ChaCha20-Poly1305 AEAD vs Plain | 111.8 | 74.9 | **0.67x** | 112.5 | 13.7 MiB / 13.8 MiB | 3.3 MiB / 3.3 MiB |
| GIN+FTS 15K->5K Upd->5K Del+VAC | 192.8 | 432.5 | 2.24x | 200.2 | 20.8 MiB / 10.2 MiB | 2.2 MiB / 2.0 MiB |
| Steady-State AutoCkpt Open-Loop | 699.7 | 699.7 | 1.00x | 699.7 | 22.4 MiB / 15.5 MiB | 12.8 MiB / 10.8 MiB |

## SQLite, Windows: 25 of 32 scenarios at least as fast

| Scenario | beta.2 ms | SQLite ms | Speedup | `1558138` ms | Peak memory (ours / SQLite) | Disk (ours / SQLite) |
|---|---:|---:|---:|---:|---:|---:|
| 10K Prepared SQL PK Reads | 6.9 | 22.2 | 3.22x | 6.5 | 6.8 MiB / 4.2 MiB | 1.1 MiB / 0.2 MiB |
| 10K PK Reads (C-ABI vs C-ABI) | 9.7 | 22.3 | 2.30x | 8.8 | 7.0 MiB / 4.3 MiB | 1.1 MiB / 0.2 MiB |
| 10K SQL INSERT (1 Txn, FULL) | 9.7 | 16.4 | 1.69x | 10.3 | 8.1 MiB / 5.3 MiB | 1.1 MiB / 0.4 MiB |
| Durable Commit 1W x 400 (FULL) | 1226.1 | 1268.9 | 1.03x | 1246.2 | 4.0 MiB / 4.2 MiB | 0.3 MiB / 0.0 MiB |
| Durable Commit 8W x 50 (FULL) | 307.1 | 1690.0 | 5.50x | 294.3 | 4.3 MiB / 5.5 MiB | 0.3 MiB / 0.0 MiB |
| Durable Commit 8W (SQ AppMutex) | 309.1 | 1374.9 | 4.45x | 316.0 | 4.3 MiB / 5.5 MiB | 0.3 MiB / 0.0 MiB |
| 3-Table Star JOIN + GROUP BY | 5.3 | 24.6 | 4.64x | 5.0 | 15.3 MiB / 6.1 MiB | 2.1 MiB / 0.9 MiB |
| 50K JSONB Load + @> Filter | 65.3 | 49.5 | **0.76x** | 57.4 | 20.7 MiB / 14.1 MiB | 4.1 MiB / 3.0 MiB |
| 50K FTS Index Build + Top-20 | 169.7 | 186.7 | 1.10x | 168.4 | 41.3 MiB / 30.8 MiB | 13.6 MiB / 10.4 MiB |
| 1M SQL INSERT (4096/txn)+ckpt | 2020.1 | 2159.8 | 1.07x | 1842.7 | 86.3 MiB / 75.2 MiB | 87.8 MiB / 72.2 MiB |
| 1M SQL SELECT * (5 col, 64M) | 146.5 | 280.8 | 1.92x | 145.2 | 68.5 MiB / 74.9 MiB | 87.8 MiB / 72.1 MiB |
| 1M SQL SELECT * (5 col, 16M) | 124.8 | 262.2 | 2.10x | 123.9 | 19.8 MiB / 21.8 MiB | 87.8 MiB / 72.1 MiB |
| 1M SQL COUNT+SUM & GROUP BY | 196.2 | 626.6 | 3.19x | 191.3 | 68.7 MiB / 120.8 MiB | 87.8 MiB / 72.1 MiB |
| 1M SQL ORDER BY DESC LIMIT 20 | 106.1 | 149.4 | 1.41x | 101.5 | 68.5 MiB / 74.9 MiB | 87.8 MiB / 72.1 MiB |
| 1M SQL SELECT * LIMIT 10 | 0.6 | 0.5 | **0.83x** | 0.6 | 3.9 MiB / 4.0 MiB | 87.8 MiB / 72.1 MiB |
| 250K Shuffled PK (16M) + Zipf | 869.2 | 3593.7 | 4.13x | 963.6 | 29.4 MiB / 24.3 MiB | 22.9 MiB / 15.6 MiB |
| Churn 100K->Upd/Del->VACUUM | 558.2 | 351.0 | **0.63x** | 542.6 | 41.7 MiB / 16.0 MiB | 5.6 MiB / 5.1 MiB |
| YCSB Mixed 8R+4W (WAL+FULL) | 328.2 | 825.0 | 2.51x | 332.4 | 8.3 MiB / 7.8 MiB | 1.3 MiB / 1.1 MiB |
| Long Snapshot + 20K Hot Upd | 37.0 | 45.4 | 1.23x | 34.6 | 10.2 MiB / 4.3 MiB | 0.5 MiB / 0.1 MiB |
| 2x Secondary Idx 100K + Range | 214.1 | 223.5 | 1.04x | 213.6 | 17.5 MiB / 9.1 MiB | 6.7 MiB / 4.2 MiB |
| 100K Uncheckpointed WAL Replay | 30.3 | 14.6 | **0.48x** | 29.0 | 12.8 MiB / 10.6 MiB | 6.0 MiB / 5.2 MiB |
| 500x64KiB Overflow + VACUUM | 553.6 | 787.9 | 1.42x | 496.7 | 52.8 MiB / 58.8 MiB | 0.4 MiB / 15.9 MiB |
| OS Kill + Torn WAL/DWB Recovery | 10.1 | 12.7 | 1.26x | 8.8 | 5.3 MiB / 5.1 MiB | 0.3 MiB / 0.5 MiB |
| 8W Hotspot Transfer (Conflicts) | 1068.4 | 1617.0 | 1.51x | 1096.3 | 4.6 MiB / 5.4 MiB | 0.3 MiB / 0.0 MiB |
| 50MiB Single Txn RB+CMT (16M) | 379.5 | 1183.2 | 3.12x | 371.0 | 21.6 MiB / 22.3 MiB | 8.4 MiB / 59.1 MiB |
| FK CASCADE + UNIQUE+CHECK+TRIG | 131.0 | 108.6 | **0.83x** | 117.8 | 13.8 MiB / 5.2 MiB | 3.6 MiB / 0.8 MiB |
| 300Kx50K JOIN+GB+Sort (16M) | 159.9 | 566.9 | 3.55x | 157.1 | 28.6 MiB / 35.6 MiB | 19.3 MiB / 15.8 MiB |
| S3-FIFO 128M Scan vs 8M Hot | 95.9 | 320.5 | 3.34x | 97.4 | 76.8 MiB / 75.5 MiB | 140.6 MiB / 172.3 MiB |
| Multi-Proc Lock + Kill Release | 10.3 | 6.1 | **0.59x** | 11.2 | 4.1 MiB / 4.4 MiB | 0.3 MiB / 0.1 MiB |
| ChaCha20-Poly1305 AEAD vs Plain | 513.1 | 473.5 | **0.92x** | 527.0 | 12.5 MiB / 12.4 MiB | 3.3 MiB / 3.3 MiB |
| GIN+FTS 15K->5K Upd->5K Del+VAC | 418.4 | 559.4 | 1.34x | 432.3 | 19.2 MiB / 10.3 MiB | 2.2 MiB / 2.0 MiB |
| Steady-State AutoCkpt Open-Loop | 1843.6 | 2343.2 | 1.27x | 1917.3 | 21.3 MiB / 15.4 MiB | 12.8 MiB / 10.8 MiB |

`ChaCha20-Poly1305 AEAD vs Plain` compares our encrypted database with a plain SQLite one.

## Readers next to writers, Linux

Embedded, 5 rounds of 0.7 s per case. `2r_2w` means 2 readers and 2 writers. DovetailDB parses its scan and index queries every time, like the first SQLite column. Its writes outside a transaction (all cases without `txn`) and its point reads use the direct row API without SQL, which is an advantage over SQLite. A prepared DovetailDB query was not measured.

| Case (per second) | beta.2 | SQLite, SQL parsed each time | SQLite, prepared |
|---|---:|---:|---:|
| scan_2r_0w_reads | 2,056 | 2,029 | 2,054 |
| scan_2r_2w_reads | 1,725 | 1,304 | 1,172 |
| scan_2r_2w_writes | 1,386 | 58,099 | 77,128 |
| scan_2r_2w_txn_reads | 1,349 | 1,385 | 1,068 |
| scan_2r_2w_txn_writes | 1,116 | 50,159 | 56,895 |
| index_4r_0w_reads | 203,413 | 338,322 | 1,248,269 |
| index_2r_2w_reads | 54,402 | 164,785 | 317,785 |
| index_2r_2w_writes | 139,556 | 40,533 | 38,738 |
| index_2r_2w_txn_reads | 60,649 | 200,711 | 373,838 |
| index_2r_2w_txn_writes | 99,298 | 37,024 | 43,956 |
| point_2r_2w_reads | 1,207,625 | 238,465 | 337,234 |
| point_2r_2w_writes | 170,445 | 43,917 | 40,794 |
| point_2r_2w_txn_reads | 951,976 | 267,082 | 380,641 |
| point_2r_2w_txn_writes | 62,481 | 36,623 | 37,389 |
| write_0r_2w_writes | 293,558 | 97,839 | 83,982 |
| write_0r_2w_txn_writes | 205,413 | 66,207 | 80,279 |

Over the network, with `pgbench`, 5 rounds of 6 s:

| Case (per second) | beta.2 server | PostgreSQL 18 |
|---|---:|---:|
| 2 index readers, no writers | 44,001 | 20,333 |
| 2 index readers next to 2 writers: reads | 36,966 | 14,413 |
| the same: durable writes, both writers | 3,135 | 2,757 |

## Which fixes made concurrent work slower

3 rounds on Linux. `72a4893` makes index queries find older row versions, `ac63aea` keeps row versions for reads outside a transaction. Both close bugs that returned wrong rows.

| State after | Index reads next to writers | Writes next to index reads | Writes next to full scans |
|---|---:|---:|---:|
| `10c5937` | 98,402 | 203,166 | 2,566 |
| `9924d5e` | 97,740 | 226,393 | 2,479 |
| `72a4893` | 72,743 | 175,727 | 2,575 |
| `72eeefc` | 73,022 | 172,906 | 3,061 |
| `ac63aea` | 52,555 | 134,051 | 1,197 |
| `f245187` | 52,245 | 137,207 | 1,305 |

## Problems during the measurement

- The first SQLite run reported `FAIL` for the C-ABI scenario, because the C library had not been built. It ran in the repeat; the first result files still show the failure.
- A trial of the readers-next-to-writers test ran during round 3 of `1558138` against PostgreSQL on Linux. That round is left out here and was replaced by round 4.
