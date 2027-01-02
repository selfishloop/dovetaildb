# 0.2.0 compared with SQLite, PostgreSQL 18 and beta 4

Measured on 2027-01-02 with commit `c35ff06`. All figures are medians of 3 rounds; in the 32 scenarios the 3 rounds are inside one run. A **bold** figure of another database or of beta 4 is more than 2 % better than ours. Raw data and the script that makes the tables: [v0.2.0_c35ff06](cloud/v0.2.0_c35ff06/).

- **Linux:** Google `n2-standard-4`. **Windows:** Azure `Standard_D4s_v5`, another machine and disk, so do not compare the two systems with each other. Both have 4 vCPUs.
- **The Linux machine is not the one of [BETA4_COMPARISON.md](BETA4_COMPARISON.md)**, and it is slower. So compare 0.2.0 only with the beta 4 figures on this page, which were measured again on this machine, in turns with 0.2.0. Beta 4 was not measured again on Windows.
- **Embedded** means calls inside the process; **PG Wire** means a server and a client over 127.0.0.1.
- The server ran with its defaults, a cache of 128 MB and checkpoints at 64 MB. PostgreSQL 18.7 ran with the settings in [pg_settings.txt](cloud/v0.2.0_c35ff06/linux/pg_settings.txt).
- PostgreSQL on Windows uses `wal_sync_method = fdatasync`, which makes a commit as durable as ours. The last column of the first PG Wire table is its default, `open_datasync`.
- The comparison with SQLite uses the allocator `dovetail_common::memory::Memory` for DovetailDB, as the server and the C library do. A program in Rust has to choose it with `#[global_allocator]`; without it, peaks of RAM on Linux are higher.
- `_c1` and `_c32` are 1 and 32 connections.

## Where we are behind

**SQLite**

- **Size:** the file is 19 to 23 % larger. While a database is open, its log also keeps up to 32 MB.
- **RAM:** with the second part of the work the peak is 19 % higher on Linux and 7 % on Windows. It is also higher in most of the 32 small scenarios.
- **Reopening** with 100K rows in the log takes 1.7 times as long on Linux and 1.4 times on Windows, and after a crash 2.1 against 1.3 ms on Linux and 12.1 against 11.1 on Windows. Opening a file again after its process was killed takes 10.2 against 8.3 ms on Windows.
- **Triggers with foreign keys** take 13 % longer on Linux and 10 % on Windows, and encryption costs 7 and 6 % more time.
- In the 32 embedded scenarios, DovetailDB is at least as fast as SQLite (within 2 %) in 28 on Linux and 27 on Windows.

**PostgreSQL**

- **Windows:** single inserts with a deferrable key are 11 to 12 % behind, updates that notify a listener with 32 connections 8 %, and with its default way to sync, PostgreSQL is ahead by 3 to 5 % in `upd_c1`, `tx_c1` and `tx_c32`.
- **Loading long texts on Linux** takes 28 % longer in this table. It is one statement per round and varies from 393 to 684 ms. Alone and repeated 20 times it took 232 ms, against 391 on PostgreSQL: [raw data](cloud/v0.2.0_c35ff06/linux/long_text_load.txt).
- **Streaming 100K rows** gives 10 % fewer rows per second.

**Beta 4, on Linux**

- Streaming 100K rows is 8 % slower, in all three rounds.
- 8 connections with 50 durable commits each take 35 against 29 ms, transfers between a few rows 7 % longer. Other durable writes with many connections are up to 5 % slower, counting 1M rows through the server 6 %.
- Building the index on long texts varies from 156 to 276 ms, with beta 4 from 164 to 176.

## Correctness

The engine code of these checks is `58bb510`. Later commits change only the version number and documents. The drivers and libraries on Linux, and the drivers on Windows, ran with `c35ff06`.

| Check | Linux | Windows |
|---|---|---|
| Workspace tests | 443 passed, 0 failed | 444 passed, 0 failed (one test is for Windows only) |
| Tests with injected failures | 269 passed, 0 failed | all passed |
| Workspace tests without optimization, on GitHub | 443 passed, 0 failed (macOS too) | 444 passed, 0 failed |
| C, C#, Python and Node.js libraries | pass | pass |
| Dapper with the C# library | pass | NOT RUN |
| Nine PostgreSQL drivers, 23 checks each | same as PostgreSQL 18 | seven are the same as PostgreSQL 18; psycopg and libpq NOT RUN (not installed there) |
| SQLancer, 6 checks of 10 minutes | 2.23 million queries, no wrong answer, no crash | NOT RUN |
| [8 hours of mixed load](#mixed-load-8-hours-pg-wire) | PASS, 804.9 million operations | PASS, 355.9 million operations |

The drivers are Npgsql 9.0.5 (C#), pgx 5.7.4 (Go), node-postgres 8.23.1, JDBC 42.7, sqlx 0.8, tokio-postgres 0.7, PDO (PHP 8.3 on Linux, 8.6 on Windows), psycopg 3.3.10 and libpq 18. sqlx and PDO cannot cancel a query, so they have 22 checks. Results: [Linux](cloud/v0.2.0_c35ff06/linux/drivers.md), [Windows](cloud/v0.2.0_c35ff06/windows/drivers.txt).

## Mixed load, 8 hours, PG Wire

On 2027-01-01 with `58bb510`, 32 connections, the same work as in the run with [beta 4](BETA4_COMPARISON.md#mixed-load-8-hours-pg-wire): 2 hours of short reads and updates (part 1), 4 hours of all kinds of work (part 2), 2 hours of the same next to long transactions (part 3). Speeds and the slowest 1 % are medians of short samples taken every 5 minutes. Raw data: [Linux](cloud/v0.2.0_c35ff06/linux/soak8h.txt), [Windows](cloud/v0.2.0_c35ff06/windows/soak8h.txt).

| | Linux: 0.2.0 | beta 4 | Windows: 0.2.0 | beta 4 |
|---|---:|---:|---:|---:|
| Result | PASS | PASS | PASS | **FAIL** |
| Problems | 0 | 0 | 0 | 2 lock timeouts |
| Operations | 804.9 million | 893.6 million | 355.9 million | 338.8 million |
| Part 1, per second | 52,716 | 59,396 | 29,961 | 31,088 |
| Part 2, first two hours, per second | 21,689 | 23,169 | 6,218 | 4,536 |
| Part 2, last two hours, per second | 19,008 | 20,912 | 4,208 | 3,130 |
| Part 3, per second | 17,022 | 18,180 | 3,969 | 2,292 |
| Part 2, first two hours, slowest 1 % of writes | 12 ms | 11 ms | 509 ms | 570 ms |
| Part 3, slowest 1 % of writes | 15 ms | 14 ms | 925 ms | 1,018 ms |
| Longest single write | 2.0 s | 1.7 s | 7.5 s | 6.5 s |
| Peak RAM | 453 MB | 469 MB | 305 MB | 292 MB |
| Rows compared after the server was killed | all the same | all the same | all the same | all the same |

- **Windows:** the server now waits for locks without a limit, as PostgreSQL does. That is one reason why no statement failed. The slow writes after hours of this load are still there.
- **Linux:** the run was 10 % slower than the one with beta 4, two days before. Both versions in turns on that machine show that the machine had become slower, not the code. Per second, averages of 3 rounds of 8 minutes (a second machine gave the same picture, [raw data](cloud/v0.2.0_c35ff06/mixed_ab/)):

| | 0.2.0 | beta 4 |
|---|---:|---:|
| Short reads and updates | 52,731 | 53,464 |
| All kinds of work | 31,897 | 29,464 |
| Next to long transactions | 25,851 | 25,249 |

### One hour, against PostgreSQL 18, Windows

The same three parts within one hour on 2027-01-01, first DovetailDB, then PostgreSQL with `fdatasync`, one run each on the same machine, 32 connections: [raw data](cloud/v0.2.0_c35ff06/windows/mixed1h_postgres.txt). No statement failed on either side.

| | DovetailDB | PostgreSQL 18 |
|---|---:|---:|
| Operations | 57.1 million | 41.8 million |
| Reads of accounts, average | 0.23 ms | 0.36 ms |
| Inserts, average | 12.5 ms | 16.9 ms |
| Updates of accounts, average | 5.76 ms | **5.64 ms** |
| Longest single write | 2.1 s | 16.3 s |

## PG Wire

| Work | Unit | Linux: 0.2.0 | PostgreSQL | beta 4 | Windows: 0.2.0 | PostgreSQL | with its default sync |
|---|---|---:|---:|---:|---:|---:|---:|
| load | ms | 1,037 | 3,447 | 1,406 | 1,188 | 3,331 | - |
| count_sum | ms | 18.0 | 51.1 | 18.4 | 15.4 | 95.0 | - |
| filter | ms | 26.0 | 47.3 | **25.4** | 20.7 | 72.3 | - |
| group | ms | 72.5 | 109.1 | 79.3 | 50.8 | 153.1 | - |
| group_many | ms | 155.1 | 257.7 | 170.8 | 148.7 | 177.1 | - |
| topk | ms | 44.8 | 94.0 | 47.6 | 28.4 | 96.2 | - |
| order_pk_limit | ms | 0.21 | 1.2 | 0.21 | 0.22 | 2.3 | - |
| order_pk_desc | ms | 0.23 | 1.2 | **0.23** | 0.20 | 2.2 | - |
| join2 | ms | 51.7 | 79.7 | 53.9 | 41.0 | 98.0 | - |
| join3 | ms | 205.9 | 294.8 | 232.0 | 170.8 | 304.3 | - |
| distinct | ms | 108.5 | 276.5 | 131.7 | 68.3 | 257.6 | - |
| window | ms | 50.5 | 68.8 | 49.5 | 43.4 | 60.9 | - |
| like | ms | 44.8 | 66.0 | **43.0** | 30.1 | 86.2 | - |
| exists | ms | 8.8 | 9.7 | 9.2 | 10.6 | 11.8 | - |
| read_all | ms | 42.0 | 78.4 | 43.4 | 29.2 | 68.6 | - |
| one_c1 | /s | 35,149 | 19,972 | 34,090 | 27,405 | 25,452 | - |
| one_c32 | /s | 118,477 | 55,268 | 119,766 | 123,640 | 98,038 | - |
| pk_c1 | /s | 31,707 | 14,689 | 30,442 | 26,613 | 21,495 | - |
| pk_c32 | /s | 106,131 | 42,693 | 104,278 | 112,445 | 73,127 | - |
| range_c1 | /s | 16,647 | 6,315 | 16,129 | 17,595 | 9,865 | - |
| range_c32 | /s | 46,012 | 16,027 | 44,846 | 59,762 | 25,838 | - |
| upd_c1 | /s | 1,905 | 1,529 | 1,887 | 595.4 | 579.9 | **612.2** |
| upd_c32 | /s | 32,417 | 19,064 | 32,253 | 12,762 | 8,988 | 9,711 |
| tx_c1 | /s | 1,549 | 1,173 | **1,633** | 564.8 | 538.2 | **592.7** |
| tx_c32 | /s | 17,273 | 8,109 | 17,138 | 8,973 | 8,379 | **9,271** |
| RAM peak, this table | MiB | 72.0 | 200.0 | 85.0 | 64.0 | 259.0 | - |
| RAM peak, with the next table | MiB | 162.0 | 263.0 | 201.0 | 168.0 | 290.0 | - |
| Disk | MiB | 36.0 | 105.6 | 36.0 | 36.1 | 105.5 | - |

On Linux, RAM is the largest sum over all processes of a server, with shared memory counted once (PSS).

### Views, JSON, notifications, long texts, constraints and indexes

PostgreSQL cannot build `longer_text_index`: its index rows end at 2,704 bytes.

| Work | Unit | Linux: 0.2.0 | PostgreSQL | beta 4 | Windows: 0.2.0 | PostgreSQL |
|---|---|---:|---:|---:|---:|---:|
| table_update_c1 | /s | 1,893 | 1,519 | 1,906 | 577.0 | 556.0 |
| view_update_c1 | /s | 1,894 | 1,594 | 1,912 | 583.0 | 571.0 |
| table_update_c32 | /s | 29,910 | 18,809 | **31,567** | 13,001 | 8,556 |
| view_update_c32 | /s | 30,880 | 18,485 | 31,349 | 13,085 | 8,511 |
| table_insert_100k | ms | 39.2 | 214.2 | 60.4 | 45.4 | 214.5 |
| view_insert_100k | ms | 64.3 | 226.3 | **62.3** | 71.5 | 214.8 |
| table_update_100k | ms | 20.4 | 479.1 | 28.2 | 23.7 | 432.2 |
| view_update_100k | ms | 23.8 | 479.0 | 37.8 | 26.7 | 435.6 |
| table_delete_100k | ms | 19.6 | 145.4 | 20.4 | 18.7 | 137.9 |
| view_delete_100k | ms | 20.4 | 149.1 | 24.6 | 17.9 | 139.5 |
| matview_create | ms | 24.7 | 49.2 | 26.4 | 21.8 | 107.1 |
| matview_create_200k | ms | 139.1 | 211.0 | 149.0 | 143.6 | 213.9 |
| matview_refresh | ms | 21.6 | 36.1 | 24.1 | 21.8 | 72.9 |
| matview_refresh_200k | ms | 181.5 | 253.7 | 207.2 | 175.6 | 305.3 |
| matview_refresh_conc_200k | ms | 166.3 | 2,501 | 185.3 | 186.3 | 2,134 |
| matview_read | ms | 14.2 | 18.3 | 14.7 | 14.0 | 35.3 |
| json_arrow | ms | 10.9 | 18.6 | 11.1 | 15.6 | 21.4 |
| json_value | ms | 12.7 | 27.5 | 13.3 | 18.0 | 29.4 |
| json_value_int | ms | 12.1 | 47.2 | 12.3 | 13.3 | 46.7 |
| json_query | ms | 36.4 | 46.0 | 39.1 | 48.7 | 68.4 |
| json_exists | ms | 29.4 | 82.1 | 30.7 | 42.5 | 74.7 |
| json_table | ms | 101.4 | 236.1 | 228.6 | 143.1 | 202.7 |
| jsonb_array_elements | ms | 45.3 | 145.1 | 85.7 | 61.0 | 120.0 |
| is_json | ms | 16.1 | 48.7 | 15.9 | 17.3 | 45.5 |
| notify_c1 | /s | 34,657 | 20,686 | **37,042** | 27,366 | 23,629 |
| notify_c32 | /s | 133,098 | 21,308 | 132,777 | 131,638 | 70,664 |
| notify_listener_c1 | /s | 25,321 | 14,111 | 25,424 | 28,786 | 11,954 |
| update_notify_listener_c1 | /s | 1,514 | 1,126 | **1,547** | 522.0 | 479.0 |
| notify_listener_c32 | /s | 100,450 | 17,793 | 98,959 | 101,215 | 4,632 |
| update_notify_listener_c32 | /s | 2,177 | 1,904 | 2,184 | 510.0 | **555.0** |
| notify_received | /s | 647,170 | 171,101 | 638,262 | 683,981 | 84,287 |
| long_text_load | ms | 587.1 | **459.8** | 768.4 | 400.0 | 486.4 |
| long_text_index | ms | 223.6 | 802.1 | **171.4** | 199.7 | 1,253 |
| long_text_insert_10k | ms | 120.6 | 442.3 | 165.6 | 188.4 | 572.4 |
| long_text_lookup_c1 | /s | 24,755 | 10,420 | 21,302 | 22,029 | 9,214 |
| long_text_lookup_c32 | /s | 79,172 | 28,639 | 73,665 | 89,152 | 33,726 |
| longer_text_index | ms | 894.3 | - | **874.2** | 673.8 | - |
| create_index_200k | ms | 78.9 | 180.9 | 88.0 | 76.1 | 773.0 |
| reindex_index_200k | ms | 68.1 | 176.9 | 79.1 | 70.6 | 763.2 |
| reindex_table_200k | ms | 181.1 | 494.4 | 211.1 | 185.3 | 1,693 |
| kn_insert_100k | ms | 162.2 | 381.4 | 173.1 | 151.5 | 348.2 |
| kn_update_100k | ms | 334.3 | 618.2 | 393.6 | 317.2 | 557.0 |
| ki_insert_100k | ms | 264.3 | 404.3 | 275.6 | 252.1 | 460.4 |
| ki_update_100k | ms | 362.0 | 666.5 | 433.1 | 405.0 | 733.4 |
| kd_insert_100k | ms | 253.3 | 401.2 | 266.4 | 248.7 | 454.6 |
| kd_update_100k | ms | 365.0 | 691.4 | 436.6 | 359.8 | 642.1 |
| ki_shift_100k | ms | 421.8 | 1,072 | 510.4 | 488.3 | 1,122 |
| kd_shift_100k | ms | 455.9 | 1,079 | 535.9 | 452.9 | 1,167 |
| kn_insert_c1 | /s | 1,735 | 1,584 | 1,651 | 584.0 | 400.0 |
| kn_insert_c32 | /s | 30,641 | 19,900 | 29,109 | 10,422 | 7,746 |
| ki_insert_c1 | /s | 1,880 | 1,494 | 1,789 | 519.0 | **587.0** |
| ki_insert_c32 | /s | 30,795 | 14,953 | 31,182 | 10,321 | 8,166 |
| kd_insert_c1 | /s | 1,865 | 1,528 | 1,854 | 496.0 | **558.0** |
| kd_insert_c32 | /s | 31,595 | 19,722 | 31,498 | 11,351 | 8,171 |
| index_newest_20 | ms | 1.2 | 4.2 | 1.3 | 1.1 | 6.0 |
| index_state_newest_20 | ms | 0.33 | 1.4 | 0.36 | 0.29 | 3.4 |
| index_offset_2000 | ms | 0.99 | 1.7 | 1.3 | 0.77 | 3.1 |
| index_only_count | ms | 11.0 | 48.2 | 30.1 | 10.0 | 66.1 |
| index_only_month | ms | 1.4 | 2.6 | 3.1 | 1.2 | 4.8 |
| foreign_key_insert_100k | ms | 56.1 | 955.1 | 171.2 | 56.9 | 847.3 |
| foreign_key_cascade_50k | ms | 103.0 | 387.2 | 363.3 | 114.6 | 368.6 |
| check | ms | 27.9 | 75.8 | 28.0 | 51.1 | 75.7 |

### 15 scenarios, Linux

| Scenario, per second | 0.2.0 | PostgreSQL | beta 4 |
|---|---:|---:|---:|
| select_1 | 36,170 | 34,053 | 36,212 |
| prepared_pk | 36,612 | 23,110 | **38,056** |
| concurrent_select_32c | 112,799 | 60,330 | 113,340 |
| concurrent_durable_write_32c | 31,040 | 22,902 | **32,217** |
| mixed_oltp_70_30_32c | 70,600 | 38,600 | 70,080 |
| batch_insert_100k | 259,038 | 146,559 | 231,137 |
| pipeline_d128_100k | 384,480 | 134,265 | 344,506 |
| range_scan_10k_x50 | 240.5 | 213.2 | 242.9 |
| count_sum_1m | 51.0 | 21.8 | **54.4** |
| group_by_1m_1k | 16.3 | 11.1 | 14.6 |
| join_3table_50k | 77.4 | 45.9 | 67.8 |
| order_by_topk_1m | 25.4 | 12.1 | 22.9 |
| jsonb_gin_indexed_x100 | 1,050 | 511.0 | 1,007 |
| large_stream_100k | 1,561,158 | **1,730,327** | **1,700,592** |
| conn_memory_100_idle | 2,606 | 86.3 | **2,825** |

## Embedded, against SQLite

| Work | Unit | Linux: 0.2.0 | SQLite | beta 4 | Windows: 0.2.0 | SQLite |
|---|---|---:|---:|---:|---:|---:|
| load | ms | 951.1 | 1,111 | 1,135 | 1,054 | 1,770 |
| create_index | ms | 19.3 | 39.8 | 24.3 | 28.8 | 72.6 |
| count_sum | ms | 22.4 | 66.8 | 23.8 | 12.4 | 38.5 |
| filter | ms | 29.4 | 54.0 | **28.4** | 16.3 | 32.2 |
| group | ms | 71.8 | 998.4 | 76.5 | 48.4 | 630.5 |
| group_many | ms | 140.7 | 573.5 | 168.4 | 147.7 | 297.2 |
| topk | ms | 44.3 | 108.3 | 47.0 | 23.5 | 64.8 |
| order_pk_limit | ms | 0.0 | 0.0 | 0.0 | 0.0 | 0.0 |
| order_pk_desc | ms | 0.0 | 0.0 | 0.0 | 0.0 | 0.0 |
| join2 | ms | 53.9 | 82.7 | 54.0 | 38.5 | 48.0 |
| join3 | ms | 205.2 | 1,064 | 230.1 | 167.9 | 707.5 |
| distinct | ms | 106.2 | 185.5 | 129.3 | 62.7 | 145.7 |
| window | ms | 49.6 | 117.8 | **48.6** | 44.0 | 99.9 |
| like | ms | 44.2 | 100.6 | **43.2** | 24.7 | 61.4 |
| exists | ms | 8.8 | 34.2 | **8.6** | 8.7 | 24.1 |
| read_all | ms | 70.6 | 98.5 | 74.6 | 47.0 | 99.2 |
| read_by_id | /s | 1,431,402 | 338,344 | 1,232,374 | 1,695,740 | 333,142 |
| read_by_index | /s | 142,830 | 115,972 | 122,113 | 185,543 | 137,951 |
| read_range | /s | 49,688 | 41,282 | 47,172 | 69,278 | 53,041 |
| insert | /s | 2,475 | 2,142 | 2,241 | 614.6 | 326.9 |
| update | /s | 2,353 | 2,293 | 2,284 | 638.6 | 312.1 |
| delete | /s | 2,338 | 2,144 | 2,375 | 623.6 | 311.3 |
| insert_in_txn | /s | 1,861,624 | 1,451,782 | 1,815,609 | 2,041,395 | 1,565,078 |
| update_in_txn | /s | 1,284,162 | 1,073,327 | 1,098,683 | 1,388,843 | 1,073,332 |
| delete_in_txn | /s | 1,675,799 | 1,532,526 | 1,673,012 | 1,771,420 | 1,706,948 |
| update_all | ms | 26.8 | 33.1 | 38.2 | 36.5 | 128.0 |
| delete_half | ms | 13.0 | 16.8 | 18.7 | 12.3 | 76.3 |
| 4_read_by_id | /s | 2,370,918 | 618,317 | 2,211,571 | 3,180,043 | 1,658,665 |
| 4_scan | /s | 517.3 | 330.0 | 488.0 | 938.3 | 599.7 |
| 8_write | /s | 15,215 | 2,088 | **15,746** | 4,643 | 323.7 |
| 2_read_by_id_next_to_2_write | /s | 1,559,812 | 445,430 | 1,468,547 | 2,140,972 | 452,949 |
| 2_write_next_to_2_read_by_id | /s | 4,691 | 2,135 | **4,924** | 1,225 | 252.0 |
| 2_scan_next_to_2_write | /s | 464.0 | 224.0 | 437.0 | 830.0 | 292.3 |
| 2_write_next_to_2_scan | /s | 4,757 | 2,081 | 1,699 | 1,196 | 294.7 |
| ram_end | MB | 23.7 | 75.8 | 66.8 | 11.0 | 12.2 |
| ram_peak | MB | 81.2 | 85.0 | 97.6 | 77.6 | 91.4 |
| disk | MB | 38.2 | **32.0** | 38.2 | 38.2 | **32.0** |
| json_load | ms | 205.4 | 215.9 | 257.2 | 223.7 | 372.9 |
| json_arrow | ms | 10.7 | 19.7 | 10.5 | 9.7 | 14.5 |
| json_value | ms | 12.9 | 18.5 | **12.6** | 12.4 | 13.0 |
| json_value_int | ms | 11.7 | 27.5 | 11.8 | 8.1 | 19.6 |
| json_table | ms | 101.6 | 216.7 | 236.0 | 123.0 | 181.2 |
| json_index | ms | 42.0 | 72.5 | 45.6 | 47.4 | 86.7 |
| json_by_index | ms | 0.10 | 0.20 | 1.0 | 0.10 | 0.10 |
| table_insert_select | ms | 55.2 | 64.3 | 77.7 | 64.4 | 79.6 |
| view_insert_select | ms | 54.6 | 126.7 | 74.6 | 66.3 | 223.2 |
| view_update_half | ms | 26.3 | 119.2 | 35.9 | 42.7 | 136.1 |
| view_delete_half | ms | 20.7 | 93.2 | 20.7 | 17.5 | 82.1 |
| index_two_columns | ms | 42.4 | 53.4 | 44.0 | 36.6 | 102.0 |
| count_by_index | ms | 2.4 | 6.1 | 8.9 | 2.2 | 4.2 |
| newest_of_one | ms | 0.0 | 0.0 | 0.0 | 0.0 | 0.0 |
| reindex | ms | 42.8 | 53.0 | 43.9 | 36.0 | 70.0 |
| long_text_index | ms | 82.3 | 205.3 | 93.1 | 86.2 | 639.5 |
| long_text_lookup | /s | 291,278 | 237,780 | 187,766 | 330,130 | 268,611 |
| foreign_key_insert | ms | 59.6 | 100.6 | 181.0 | 57.1 | 114.4 |
| foreign_key_cascade | ms | 127.9 | 180.8 | 434.5 | 123.2 | 287.2 |
| ram_peak_with_more | MB | 114.5 | **96.3** | 155.0 | 112.4 | **104.8** |
| disk_with_more | MB | 116.3 | **94.9** | 119.3 | 116.3 | **94.9** |

### 32 scenarios

The disk column includes the log, which 0.2.0 keeps at up to 32 MB while a database is open.

| Scenario, ms | Linux: 0.2.0 | SQLite | beta 4 | Windows: 0.2.0 | SQLite | RAM peak MiB, Linux (ours / SQLite) | Disk MiB, Linux (ours / SQLite) |
|---|---:|---:|---:|---:|---:|---:|---:|
| 10K Prepared SQL PK Reads | 6.0 | 21.0 | 6.9 | 7.7 | 21.5 | 10.0 / 5.3 | 1.0 / 0.2 |
| 10K PK Reads (C-ABI vs C-ABI) | 8.9 | 20.7 | 9.3 | 10.8 | 22.0 | 11.5 / 5.3 | 1.0 / 0.2 |
| 10K SQL INSERT (1 Txn, FULL) | 9.0 | 9.0 | **8.6** | 11.8 | 17.0 | 10.9 / 6.3 | 1.0 / 0.4 |
| Durable Commit 1W x 400 (FULL) | 165.2 | 539.4 | 179.9 | 644.8 | 1,246 | 8.9 / 5.4 | 0.1 / 0.0 |
| Durable Commit 8W x 50 (FULL) | 35.2 | 800.5 | **29.2** | 152.1 | 1,678 | 9.3 / 6.8 | 0.1 / 0.0 |
| Durable Commit 8W (SQ AppMutex) | 29.7 | 552.2 | 29.9 | 104.9 | 1,338 | 9.3 / 6.8 | 0.1 / 0.0 |
| 3-Table Star JOIN + GROUP BY | 8.9 | 31.0 | 9.6 | 9.3 | 24.1 | 13.3 / 7.2 | 2.0 / 0.9 |
| 50K JSONB Load + @> Filter | 48.4 | 53.3 | 49.5 | 43.3 | 48.2 | 20.7 / 14.7 | 4.0 / 3.0 |
| 50K FTS Index Build + Top-20 | 108.3 | 203.1 | 108.9 | 117.5 | 185.3 | 46.2 / 29.9 | 21.3 / 10.4 |
| 1M SQL INSERT (4096/txn)+ckpt | 1,140 | 1,662 | **1,108** | 1,210 | 1,743 | 76.5 / 71.7 | 109.6 / 72.2 |
| 1M SQL SELECT * (5 col, 64M) | 268.1 | 300.5 | 288.5 | 247.8 | 273.0 | 73.3 / 71.2 | 77.6 / 72.1 |
| 1M SQL SELECT * (5 col, 16M) | 250.0 | 277.5 | 263.7 | 224.5 | 254.7 | 24.3 / 21.4 | 77.6 / 72.1 |
| 1M SQL COUNT+SUM & GROUP BY | 130.3 | 601.1 | 138.0 | 112.1 | 612.1 | 74.4 / 117.0 | 77.6 / 72.1 |
| 1M SQL ORDER BY DESC LIMIT 20 | 73.9 | 143.0 | 85.4 | 58.4 | 146.9 | 73.5 / 71.2 | 77.6 / 72.1 |
| 1M SQL SELECT * LIMIT 10 | 61.2 | 89.0 | 95.4 | 63.5 | 91.4 | 9.0 / 4.8 | 77.6 / 72.1 |
| 250K Shuffled PK (16M) + Zipf | 533.4 | 2,677 | 545.9 | 557.8 | 3,651 | 29.4 / 23.9 | 38.0 / 15.6 |
| Churn 100K->Upd/Del->VACUUM | 205.9 | 238.9 | 218.8 | 326.3 | 351.5 | 27.0 / 16.0 | 5.3 / 5.1 |
| YCSB Mixed 8R+4W (WAL+FULL) | 28.7 | 391.9 | **27.9** | 96.6 | 704.0 | 11.3 / 8.0 | 1.5 / 1.1 |
| Long Snapshot + 20K Hot Upd | 19.1 | 19.1 | 21.6 | 30.8 | 40.2 | 10.5 / 5.3 | 2.3 / 0.1 |
| 2x Secondary Idx 100K + Range | 155.5 | 226.4 | 178.2 | 135.4 | 218.4 | 19.1 / 10.1 | 9.2 / 4.2 |
| 100K Uncheckpointed WAL Replay | 11.5 | **6.6** | **10.8** | 22.0 | **15.4** | 15.8 / 10.2 | 6.0 / 5.2 |
| 500x64KiB Overflow + VACUUM | 343.6 | 573.0 | 343.4 | 473.2 | 941.1 | 43.6 / 55.8 | 0.3 / 15.9 |
| OS Kill + Torn WAL/DWB Recovery | 2.1 | **1.3** | **2.0** | 12.1 | **11.1** | 9.6 / 5.4 | 0.1 / 0.5 |
| 8W Hotspot Transfer (Conflicts) | 164.8 | 641.5 | **153.5** | 540.2 | 1,595 | 10.2 / 7.0 | 0.3 / 0.0 |
| 50MiB Single Txn RB+CMT (16M) | 286.3 | 794.5 | 309.7 | 334.9 | 1,189 | 21.8 / 21.8 | 40.0 / 59.1 |
| FK CASCADE + UNIQUE+CHECK+TRIG | 105.7 | **93.4** | **102.2** | 118.3 | **108.0** | 14.3 / 6.0 | 3.3 / 0.8 |
| 300Kx50K JOIN+GB+Sort (16M) | 186.9 | 801.0 | 198.1 | 172.4 | 538.2 | 43.9 / 44.8 | 17.9 / 15.8 |
| S3-FIFO 128M Scan vs 8M Hot | 64.7 | 247.0 | 73.3 | 78.4 | 310.8 | 78.5 / 71.6 | 140.4 / 172.3 |
| Multi-Proc Lock + Kill Release | 1.2 | 1.7 | 1.2 | 10.2 | **8.3** | 9.2 / 5.3 | 0.3 / 0.1 |
| ChaCha20-Poly1305 AEAD vs Plain | 123.9 | **115.7** | 127.6 | 323.4 | **304.4** | 15.6 / 15.6 | 3.0 / 3.0 |
| GIN+FTS 15K->5K Upd->5K Del+VAC | 207.6 | 525.0 | 217.0 | 322.7 | 572.2 | 22.6 / 10.3 | 2.1 / 2.0 |
| Steady-State AutoCkpt Open-Loop | 699.7 | 699.7 | 699.7 | 1,010 | 2,214 | 23.8 / 15.6 | 19.9 / 10.8 |

