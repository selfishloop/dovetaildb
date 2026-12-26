# Beta 3 compared with SQLite, PostgreSQL 18 and beta 2

Measured on 2026-12-26 with commit `66a8f24`. All figures are medians. A **bold** figure of another database is more than 2 % better than ours. Raw data and scripts: [cloud/beta3_66a8f24/](cloud/beta3_66a8f24/).

- **Linux:** Google `n2-standard-4`. **Windows:** Azure `Standard_D4s_v5`, another machine and disk, so do not compare the two systems with each other.
- **Embedded** means calls inside the process; **PG Wire** means a server and a client over 127.0.0.1.
- 3 rounds each. In the 32 scenarios 3 rounds inside one run.
- Beta 2 was measured on the same Linux machine in the same session, not on Windows.
- PostgreSQL on Windows uses `wal_sync_method = fdatasync` here, which makes a commit as durable as ours. The last column of the PG Wire table is its default, `open_datasync`.

## Correctness

| Check | Linux | Windows |
|---|---|---|
| Workspace tests | 334 passed, 0 failed | 333 passed, 0 failed |
| Tests with injected failures | 233 passed, 0 failed | 232 passed, 0 failed |
| Rehearsal, 10 minutes of mixed work | PASS, 35,277 ops/s, 0 problems, RAM peak 135.7 MiB | PASS, 15,276 ops/s, 0 problems, RAM peak 110.6 MiB |
| Longest insert in the rehearsal | 163 ms | 2.05 s |
| Longest large text write in the rehearsal | 62 ms | 2.60 s |
| Longest commit, 1 writer / 8 writers (60 s, 2 rounds) | not measured in this round | 126 / 126 ms |
| All queries of the PG Wire table give PostgreSQL's rows | yes | yes |

A purchasing application (NestJS, Prisma) ran 444 steps on DovetailDB and on PostgreSQL 18, 3 rounds each on Linux. The answers have the same content; rows whose order the application does not define change places, also between two runs on PostgreSQL. Time of all steps, median: 5.21 s against 6.17 s. RAM of our server at most 24 MiB.

Nine PostgreSQL drivers, 23 checks each, against PostgreSQL 18 and DovetailDB:

| Driver | Linux | Windows |
|---|---|---|
| Npgsql 9.0.5 (C#), pgx 5.7.4 (Go), node-postgres 8.23.1, JDBC 42.7, sqlx 0.8, PDO (PHP) | same as PostgreSQL | same as PostgreSQL |
| tokio-postgres 0.7 | same as PostgreSQL | FAIL in the check of the query cancel, the other 22 pass |
| psycopg 3.3.10 (Python), libpq | same as PostgreSQL | NOT RUN (psycopg is not installed there) |

The failed check cancels a query after 80 ms, which takes 86 ms on that machine, so it can end first. 80 of 80 cancels sent directly to the server worked there, the slowest after 1.1 ms. sqlx and PDO cannot cancel, so they have 22 checks.

The bindings for C, Python and Node.js pass on both systems. They were tested with the fix that came after `66a8f24`: a transaction with an error can no longer be committed.

NOT RUN: 8 h soak.

Key reads over the C interface on Windows were measured later the same day with the same code on the same machine (10 runs of 3 rounds, 11.4-11.6 ms), because the library was missing from the build command of the round.

## Known gaps

- Triggers with foreign keys take 2.6 times as long as SQLite and 2.5 times as long as beta 2 on Linux.
- Reading 1M whole rows takes 1.8-2.0 times as long as beta 2; SQLite is a little slower than ours.
- `EXISTS` takes 2.4 times as long as PostgreSQL on Linux; `LIKE`, window functions, a simple filter and a join of two tables are also behind there.
- The file is 19 % larger than that of SQLite in the 1M row test, and RAM is higher in most small scenarios.
- Reopening with 100K rows in the log, `LIMIT 10` repeated 20,000 times, and the encrypted database are slower than SQLite (its database is not encrypted here).
- Some writes on Windows wait for seconds under the mixed load of the rehearsal.

## Embedded, against SQLite and beta 2 (1M rows)

| Work | Unit | Linux: beta 3 | SQLite | beta 2 | Windows: beta 3 | SQLite |
|---|---:|---:|---:|---:|---:|---:|
| load | ms | 951.0 | **914.2** | 1,691 | 1,454 | 1,570 |
| create_index | ms | 25.6 | 29.4 | **21.9** | 41.6 | 66.6 |
| count_sum | ms | 18.3 | 46.2 | 36.2 | 12.4 | 40.0 |
| filter | ms | 40.8 | **35.9** | 138.6 | 31.1 | 32.4 |
| group | ms | 62.9 | 522.9 | **58.6** | 48.6 | 669.1 |
| group_many | ms | 131.3 | 397.2 | **84.1** | 178.1 | 311.3 |
| topk | ms | 37.2 | 78.3 | 43.4 | 26.5 | 67.6 |
| order_pk_limit | ms | 0.00 | 0.00 | 0.00 | 0.00 | 0.00 |
| order_pk_desc | ms | 0.00 | 0.00 | 147.6 | 0.00 | 0.00 |
| join2 | ms | 60.6 | **54.5** | **55.6** | 51.2 | **49.2** |
| join3 | ms | 167.0 | 628.0 | 1,277 | 185.5 | 774.5 |
| distinct | ms | 88.8 | 149.5 | 177.4 | 104.9 | 150.3 |
| window | ms | 47.5 | 93.7 | **42.3** | 63.5 | 101.7 |
| like | ms | 65.0 | 69.8 | 244.5 | 56.5 | 64.4 |
| exists | ms | 16.1 | 26.4 | 72.5 | 19.1 | 25.1 |
| read_all | ms | 55.8 | 80.2 | 141.9 | 48.1 | 100.1 |
| read_by_id | /s | 1,680,875 | 479,778 | 1,518,948 | 1,446,803 | 327,980 |
| read_by_index | /s | 171,451 | 162,424 | 107,553 | 151,454 | 135,978 |
| read_range | /s | 59,659 | 56,058 | 36,013 | 63,294 | 52,356 |
| insert | /s | 3,530 | 3,509 | **3,768** | 666.1 | 336.5 |
| update | /s | 3,576 | 3,402 | 3,468 | 675.5 | 322.3 |
| delete | /s | 3,612 | 3,303 | 3,595 | 713.5 | 325.7 |
| insert_in_txn | /s | 2,314,648 | 1,865,172 | 1,805,101 | 1,793,719 | 1,509,947 |
| update_in_txn | /s | 1,381,100 | 1,295,044 | 477,272 | 1,023,325 | **1,046,453** |
| delete_in_txn | /s | 2,066,100 | 1,907,402 | 439,424 | 1,568,556 | **1,668,062** |
| update_all | ms | 27.5 | **24.6** | 185.4 | 54.9 | 116.9 |
| delete_half | ms | 13.4 | **11.4** | 114.6 | 20.7 | 66.2 |
| 4_read_by_id | /s | 2,991,358 | 1,369,021 | 2,414,577 | 2,768,096 | 1,748,002 |
| 4_scan | /s | 615.3 | 412.0 | 458.7 | 907.0 | 577.7 |
| 8_write | /s | 24,169 | 3,330 | 11,898 | 4,834 | 334.0 |
| 2_read_by_id_next_to_2_write | /s | 2,128,448 | 669,097 | 1,732,996 | 1,814,212 | 439,579 |
| 2_write_next_to_2_read_by_id | /s | 6,834 | 3,018 | 4,112 | 1,352 | 259.0 |
| 2_scan_next_to_2_write | /s | 549.7 | 357.7 | 484.7 | 788.0 | 282.7 |
| 2_write_next_to_2_scan | /s | 2,607 | 2,431 | 260.0 | 966.7 | 308.3 |
| ram_end | MB | 68.6 | 74.8 | 435.0 | 9.8 | **5.5** |
| ram_peak | MB | 97.2 | **83.7** | 1,324 | 90.4 | **84.8** |
| disk | MB | 38.2 | **32.0** | 61.6 | 38.2 | **32.0** |

## Embedded, 32 scenarios (ms)

| Scenario | Linux: beta 3 | SQLite | beta 2 | Windows: beta 3 | SQLite | RAM peak MiB, Linux (ours / SQLite) | Disk MiB, Linux (ours / SQLite) |
|---|---:|---:|---:|---:|---:|---:|---:|
| 10K Prepared SQL PK Reads | 5.8 | 14.6 | **4.2** | 8.3 | 21.9 | 9.4 / 5.3 | 1.0 / 0.2 |
| 10K PK Reads (C-ABI vs C-ABI) | 7.3 | 14.6 | **5.8** | 11.5 | 22.1 | 10.5 / 5.2 | 1.0 / 0.2 |
| 10K SQL INSERT (1 Txn, FULL) | 6.4 | 6.3 | **5.6** | 10.6 | 14.4 | 10.4 / 6.1 | 1.0 / 0.4 |
| Durable Commit 1W x 400 (FULL) | 114.6 | 330.0 | 120.6 | 620.8 | 1,325 | 8.4 / 5.5 | 0.1 / 0.0 |
| Durable Commit 8W x 50 (FULL) | 20.6 | 574.5 | 34.3 | 105.7 | 1,618 | 8.6 / 6.7 | 0.1 / 0.0 |
| Durable Commit 8W (SQ AppMutex) | 19.9 | 354.5 | 33.6 | 108.2 | 1,349 | 8.7 / 6.8 | 0.1 / 0.0 |
| 3-Table Star JOIN + GROUP BY | 8.2 | 24.8 | **5.3** | 10.0 | 24.9 | 12.6 / 7.2 | 2.0 / 0.9 |
| 50K JSONB Load + @> Filter | 37.1 | 41.3 | **36.1** | 46.9 | 49.5 | 19.7 / 14.7 | 4.0 / 3.0 |
| 50K FTS Index Build + Top-20 | 71.9 | 149.0 | 100.9 | 138.2 | 190.9 | 42.6 / 29.9 | 13.6 / 10.4 |
| 1M SQL INSERT (4096/txn)+ckpt | 906.8 | 1,262 | 1,126 | 1,338 | 1,772 | 82.0 / 71.6 | 77.8 / 72.2 |
| 1M SQL SELECT * (5 col, 64M) | 213.3 | 228.9 | **118.0** | 261.8 | 280.2 | 72.6 / 71.3 | 77.6 / 72.1 |
| 1M SQL SELECT * (5 col, 16M) | 193.2 | 210.1 | **96.3** | 242.2 | 262.1 | 24.2 / 21.4 | 77.6 / 72.1 |
| 1M SQL COUNT+SUM & GROUP BY | 163.7 | 426.5 | **146.8** | 214.3 | 643.3 | 73.9 / 117.0 | 77.6 / 72.1 |
| 1M SQL ORDER BY DESC LIMIT 20 | 97.4 | 100.5 | **76.9** | 138.6 | 150.5 | 73.0 / 71.3 | 77.6 / 72.1 |
| 1M SQL SELECT * LIMIT 10 | 83.3 | **63.8** | - (100 repeats only) | 110.9 | **93.2** | 8.1 / 4.9 | 77.6 / 72.1 |
| 250K Shuffled PK (16M) + Zipf | 405.9 | 2,287 | 502.0 | 600.8 | 3,687 | 31.6 / 23.8 | 22.2 / 15.6 |
| Churn 100K->Upd/Del->VACUUM | 162.9 | 190.7 | 283.0 | 335.2 | 343.7 | 25.0 / 16.0 | 5.3 / 5.1 |
| YCSB Mixed 8R+4W (WAL+FULL) | 19.6 | 223.0 | 27.9 | 99.1 | 724.6 | 10.4 / 8.2 | 0.7 / 1.1 |
| Long Snapshot + 20K Hot Upd | 16.3 | **14.5** | 18.7 | 33.7 | 49.5 | 10.0 / 5.2 | 0.5 / 0.1 |
| 2x Secondary Idx 100K + Range | 142.1 | 179.2 | 156.2 | 173.7 | 226.5 | 19.2 / 10.0 | 6.4 / 4.2 |
| 100K Uncheckpointed WAL Replay | 7.4 | **4.3** | 17.0 | 23.4 | **15.0** | 16.1 / 10.2 | 6.0 / 5.2 |
| 500x64KiB Overflow + VACUUM | 241.9 | 524.6 | **236.3** | 477.5 | 780.2 | 43.0 / 55.8 | 0.3 / 15.9 |
| OS Kill + Torn WAL/DWB Recovery | 1.3 | **0.90** | **1.0** | 9.4 | 11.8 | 9.1 / 5.3 | 0.1 / 0.5 |
| 8W Hotspot Transfer (Conflicts) | 105.9 | 423.6 | **97.4** | 511.8 | 1,514 | 9.4 / 7.0 | 0.3 / 0.0 |
| 50MiB Single Txn RB+CMT (16M) | 248.5 | 706.0 | 270.7 | 461.4 | 1,214 | 20.0 / 21.7 | 8.3 / 59.1 |
| FK CASCADE + UNIQUE+CHECK+TRIG | 188.4 | **72.5** | **75.4** | 270.2 | **136.2** | 13.8 / 5.9 | 1.5 / 0.8 |
| 300Kx50K JOIN+GB+Sort (16M) | 145.3 | 504.0 | **129.4** | 199.8 | 566.6 | 51.6 / 44.7 | 17.9 / 15.8 |
| S3-FIFO 128M Scan vs 8M Hot | 92.7 | 148.8 | **61.9** | 154.6 | 321.4 | 86.0 / 71.7 | 140.4 / 172.3 |
| Multi-Proc Lock + Kill Release | 0.80 | 1.2 | 1.4 | 8.6 | **6.7** | 8.7 / 5.2 | 0.3 / 0.1 |
| ChaCha20-Poly1305 AEAD vs Plain | 93.5 | **83.1** | 106.1 | 322.3 | **296.2** | 15.3 / 15.1 | 3.0 / 3.0 |
| GIN+FTS 15K->5K Upd->5K Del+VAC | 163.4 | 435.2 | 189.9 | 328.6 | 593.9 | 20.9 / 10.2 | 2.1 / 2.0 |
| Steady-State AutoCkpt Open-Loop | 699.7 | 699.7 | 699.7 | 922.8 | 2,116 | 24.1 / 15.5 | 10.9 / 10.8 |

## PG Wire, against PostgreSQL 18 and beta 2

| Work | Unit | Linux: beta 3 | PostgreSQL | beta 2 | Windows: beta 3 | PostgreSQL | PostgreSQL, its default sync |
|---|---:|---:|---:|---:|---:|---:|---:|
| load_ms | ms | 1,127 | 2,697 | - (loaded another way) | 1,781 | 3,362 | - |
| count_sum | ms | 16.8 | 39.4 | 37.3 | 18.7 | 97.1 | - |
| filter | ms | 40.9 | **37.5** | 138.3 | 34.7 | 74.3 | - |
| group | ms | 61.6 | 87.6 | **59.0** | 57.6 | 156.7 | - |
| group_many | ms | 130.9 | 151.9 | **93.8** | 173.2 | 181.3 | - |
| topk | ms | 37.4 | 70.3 | 42.6 | 32.6 | 98.4 | - |
| order_pk_limit | ms | 0.10 | 0.72 | 0.15 | 0.21 | 2.3 | - |
| order_pk_desc | ms | 0.10 | 0.67 | 144.5 | 0.22 | 2.3 | - |
| join2 | ms | 60.9 | **57.9** | **56.6** | 52.6 | 100.1 | - |
| join3 | ms | 164.6 | 211.5 | 1,681 | 185.4 | 308.7 | - |
| distinct | ms | 87.4 | 201.2 | 177.0 | 111.0 | 259.8 | - |
| window | ms | 65.0 | **53.6** | **57.4** | 66.5 | **61.5** | - |
| like | ms | 65.2 | **46.8** | 251.4 | 60.6 | 87.9 | - |
| exists | ms | 16.4 | **6.8** | 76.9 | 19.6 | **11.7** | - |
| read_all | ms | 31.0 | 60.9 | 47.8 | 29.5 | 69.3 | - |
| one_c1 | /s | 56,001 | 30,285 | 51,694 | 28,170 | 25,266 | - |
| one_c32 | /s | 188,008 | 82,297 | 184,729 | 121,195 | 94,674 | - |
| pk_c1 | /s | 49,648 | 24,400 | 43,828 | 25,995 | 21,376 | - |
| pk_c32 | /s | 166,533 | 62,840 | 144,950 | 111,150 | 71,493 | - |
| upd_c1 | /s | 3,114 | 2,575 | 3,022 | 647.1 | 605.9 | **684.4** |
| upd_c32 | /s | 46,126 | 28,244 | 26,156 | 13,410 | 9,309 | 10,314 |
| tx_c1 | /s | 2,661 | 1,971 | 2,503 | 609.9 | 565.0 | **646.8** |
| tx_c32 | /s | 27,601 | 12,915 | 21,765 | 9,366 | 8,981 | **10,182** |
| range_c1 | /s | 24,479 | 8,924 | error | 17,339 | 9,741 | - |
| range_c32 | /s | 64,429 | 22,058 | error | 57,955 | 25,017 | - |
| RAM peak | MiB | 89.0 | 197.0 | 1,268 | 76.0 | 249.0 | - |
| Disk | MiB | 36.0 | 105.7 | 44.0 | 36.1 | 105.5 | - |

## PG Wire, 15 scenarios, Linux (per second)

| Scenario | beta 3 | PostgreSQL | beta 3 / PostgreSQL | Range over 3 rounds | beta 2 |
|---|---:|---:|---:|---:|---:|
| select_1 | 58,128 | 49,373 | 1.21x | 0.92-1.26 | 52,165 |
| prepared_pk | 58,369 | 39,408 | 1.50x | 1.48-1.73 | 43,451 |
| concurrent_select_32c | 181,213 | 90,598 | 2.00x | 1.99-2.00 | 154,319 |
| concurrent_durable_write_32c | 48,421 | 35,768 | 1.36x | 1.27-1.36 | 27,337 |
| mixed_oltp_70_30_32c | 110,944 | 60,791 | 1.80x | 1.76-1.85 | 78,563 |
| batch_insert_100k | 380,030 | 208,254 | 1.80x | 1.77-1.89 | 304,988 |
| pipeline_d128_100k | 528,468 | 202,803 | 2.59x | 2.55-2.76 | 325,627 |
| range_scan_10k_x50 | 386.1 | 297.3 | 1.25x | 1.25-1.38 | 343.0 |
| count_sum_1m | 59.3 | 30.1 | 1.96x | 1.92-1.98 | 28.4 |
| group_by_1m_1k | 17.9 | 13.5 | 1.33x | 1.32-1.34 | **22.2** |
| join_3table_50k | 85.7 | 58.1 | 1.47x | 1.47-1.48 | **144.2** |
| order_by_topk_1m | 26.6 | 16.0 | 1.68x | 1.66-1.69 | 26.4 |
| jsonb_gin_indexed_x100 | 1,540 | 687.7 | 2.22x | 2.10-2.24 | 790.5 |
| large_stream_100k | 2,529,499 | 2,510,538 | 1.01x | 1.01-1.06 | 2,468,979 |
| conn_memory_100_idle | 4,175 | 148.3 | 27.81x | 27.42-30.53 | **4,965** |

