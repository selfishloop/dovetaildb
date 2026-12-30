# Beta 4 compared with SQLite, PostgreSQL 18 and beta 3

Measured on 2026-12-30 with commit `ceb6c1c`. All figures are medians of 3 rounds; in the 32 scenarios the 3 rounds are inside one run. A **bold** figure of another database or of beta 3 is more than 2 % better than ours. Raw data and the script that makes the tables: [cloud/beta4_ceb6c1c](cloud/beta4_ceb6c1c/).

- **Linux:** Google `n2-standard-4`. **Windows:** Azure `Standard_D4s_v5`, another machine and disk, so do not compare the two systems with each other. Both have 4 vCPUs.
- **Embedded** means calls inside the process; **PG Wire** means a server and a client over 127.0.0.1.
- The server ran with its defaults, a cache of 128 MB and checkpoints at 64 MB. PostgreSQL 18.7 ran with the settings in [pg_settings.txt](cloud/beta4_ceb6c1c/linux/pg_settings.txt).
- Beta 3 was measured on the same Linux machine in the same session, not on Windows.
- PostgreSQL on Windows uses `wal_sync_method = fdatasync`, which makes a commit as durable as ours. The last column of the first PG Wire table is its default, `open_datasync`.
- `_c1` and `_c32` are 1 and 32 connections.

## Where we are behind

- **Writes on Windows get slow during hours of heavy mixed load.** The slowest 1 % took about a second in the last two hours, and the 8 hour test failed with 2 lock timeouts, as with beta 3.
- **`JSON_TABLE`** takes 26 % longer than on PostgreSQL on Windows, and adding a `CHECK` 34 %. Deleting with `CASCADE`, loading long texts, single inserts and notifications with one listener are 3 to 8 % behind there. On Linux, an index-only count of one month takes 24 % longer.
- **Foreign keys:** inserting 100K rows takes 1.6 to 1.7 times as long as SQLite, and deleting with `CASCADE` 1.6 to 2.2 times. The scenario with triggers and foreign keys takes 1.2 times as long, after 2.6 times in beta 3.
- **JSON, embedded:** loading takes 20 % longer than SQLite on Linux, `json_table` 17 % on Linux and 33 % on Windows, and one lookup through a JSON index 0.8 ms against 0.1.
- **Counting through an index**, embedded, takes 1.9 times as long as SQLite on Linux and 1.5 times on Windows. Looking up long texts gives 27 % fewer per second on Linux.
- **Reopening** with 100K rows in the log takes 1.8 times as long as SQLite on Linux and 1.6 times on Windows.
- **Loading** 1M rows takes 3 % longer than SQLite on Linux and 6 % longer on Windows.
- **Size:** the file is 19 % larger than that of SQLite, and RAM is higher in most small scenarios.
- **Slower than beta 3, on Linux:** loading through the server by 8 %, joining 3 tables there by 8 %, durable commits in the 32 scenarios by 5 to 16 %, and transfers between a few rows by 17 %. Small durable statements vary between runs: in the measurement of the day before, one writer and the transfers were as fast as with beta 3.
- In the 32 embedded scenarios, DovetailDB is at least as fast as SQLite (within 2 %) in 25 on Linux and 25 on Windows.

## Correctness

After these checks, `19d0194` changed how deeply nested joins and `NESTED` paths are read. With it, the workspace tests, those with injected failures and SQLancer (6 checks of 1 minute) ran again on Linux: 399 and 240 passed, 0 failed.

| Check, `ceb6c1c` | Linux | Windows |
|---|---|---|
| Workspace tests | 399 passed, 0 failed | 399 passed, 0 failed |
| Tests with injected failures | 240 passed, 0 failed | 239 passed, 0 failed |
| C# library, Python and Node.js | pass | pass |
| Nine PostgreSQL drivers, 23 checks each | same as PostgreSQL 18 | seven are the same as PostgreSQL 18; psycopg and libpq NOT RUN (not installed there) |
| SQLancer, 6 checks of 10 minutes | 2.24 million queries, no wrong answer, no crash | NOT RUN |
| Queries of the PG Wire tables | same rows as PostgreSQL | same rows as PostgreSQL |
| [8 hours of mixed load](#mixed-load-8-hours-pg-wire) | PASS, 893.6 million operations | **FAIL**, 2 lock timeouts, no row wrong or lost |

The drivers are Npgsql 9.0.5 (C#), pgx 5.7.4 (Go), node-postgres 8.23.1, JDBC 42.7, sqlx 0.8, tokio-postgres 0.7, PDO (PHP 8.3), psycopg 3.3.10 and libpq 18. sqlx and PDO cannot cancel a query, so they have 22 checks. Results: [Linux](cloud/beta4_ceb6c1c/linux/drivers.md), [Windows](cloud/beta4_ceb6c1c/windows/drivers.txt).

## Mixed load, 8 hours, PG Wire

Release version `0.2.0-beta.4` on 2026-12-30, 32 connections, the same work as in the run with [beta 3](BETA3_COMPARISON.md#mixed-load): 2 hours of short reads and updates (part 1), 4 hours of all kinds of work (part 2), 2 hours of the same next to long transactions (part 3). Speeds and the slowest 1 % are medians of short samples taken every 5 minutes. Raw data: [Linux](cloud/beta4_ceb6c1c/linux/soak8h.txt), [Windows](cloud/beta4_ceb6c1c/windows/soak8h.txt).

| | Linux: beta 4 | beta 3 | Windows: beta 4 | beta 3 |
|---|---:|---:|---:|---:|
| Result | PASS | PASS | **FAIL** | **FAIL** |
| Problems | 0 | 0 | 2 lock timeouts | 2 lock timeouts |
| Operations | 893.6 million | 879.7 million | 338.8 million | 328.5 million |
| Part 1, per second | 59,396 | 58,925 | 31,088 | 29,158 |
| Part 2, first two hours, per second | 23,169 | 22,664 | 4,536 | 5,331 |
| Part 2, last two hours, per second | 20,912 | 20,892 | 3,130 | 3,164 |
| Part 3, per second | 18,180 | 17,306 | 2,292 | 2,579 |
| Part 2, first two hours, slowest 1 % of writes | 11 ms | 12 ms | 570 ms | 283 ms |
| Part 3, slowest 1 % of writes | 14 ms | 16 ms | 1,018 ms | 963 ms |
| Longest single write | 1.7 s | 2.4 s | 6.5 s | 4.3 s |
| Peak RAM | 469 MB | 956 MB | 292 MB | 330 MB |
| Rows compared after the server was killed | all the same | all the same | all the same | all the same |

On Windows two transfers ended with SQLSTATE 55P03 after 22,882 and 25,813 seconds, because they had waited 5 seconds for a row lock. The slow writes there are **not solved**: the changes to checkpoints in beta 4 help in tests of minutes, but not over hours of this load. Old row versions on disk halve the peak RAM on Linux.

## PG Wire

The rows are equal to those of PostgreSQL in every query.

| Work | Unit | Linux: beta 4 | PostgreSQL | beta 3 | Windows: beta 4 | PostgreSQL | with its default sync |
|---|---|---:|---:|---:|---:|---:|---:|
| load | ms | 1,235 | 2,648 | **1,144** | 1,658 | 3,291 | - |
| count_sum | ms | 16.7 | 39.4 | 17.0 | 17.4 | 93.6 | - |
| filter | ms | 20.9 | 37.5 | 41.1 | 21.8 | 71.4 | - |
| group | ms | 63.8 | 87.8 | 62.6 | 56.2 | 150.9 | - |
| group_many | ms | 133.3 | 152.5 | 134.4 | 165.9 | 172.1 | - |
| topk | ms | 37.7 | 70.3 | 37.5 | 31.7 | 96.0 | - |
| order_pk_limit | ms | 0.11 | 0.72 | 0.11 | 0.19 | 2.2 | - |
| order_pk_desc | ms | 0.10 | 0.71 | 0.10 | 0.19 | 2.2 | - |
| join2 | ms | 45.7 | 57.8 | 62.1 | 42.8 | 97.4 | - |
| join3 | ms | 177.6 | 214.2 | **163.7** | 187.9 | 291.8 | - |
| distinct | ms | 87.9 | 200.8 | 89.6 | 107.8 | 252.2 | - |
| window | ms | 38.7 | 53.6 | 60.2 | 47.1 | 59.5 | - |
| like | ms | 32.9 | 46.6 | 65.2 | 31.2 | 85.3 | - |
| exists | ms | 7.0 | 7.0 | 16.5 | 10.7 | 11.4 | - |
| read_all | ms | 32.3 | 61.0 | **31.4** | 29.0 | 67.2 | - |
| one_c1 | /s | 51,065 | 32,124 | **53,403** | 27,923 | 25,962 | - |
| one_c32 | /s | 186,539 | 75,727 | 188,664 | 125,889 | 98,844 | - |
| pk_c1 | /s | 49,175 | 23,599 | 46,804 | 26,368 | 22,049 | - |
| pk_c32 | /s | 163,634 | 58,775 | 165,346 | 114,654 | 74,521 | - |
| range_c1 | /s | 23,748 | 8,808 | 23,567 | 17,739 | 10,128 | - |
| range_c32 | /s | 64,631 | 22,292 | 64,336 | 60,076 | 26,404 | - |
| upd_c1 | /s | 3,181 | 2,686 | 3,189 | 601.1 | 580.4 | 600.4 |
| upd_c32 | /s | 45,772 | 28,570 | 45,880 | 12,956 | 8,537 | 9,470 |
| tx_c1 | /s | 2,597 | 1,915 | **2,865** | 556.9 | 541.7 | **577.9** |
| tx_c32 | /s | 27,652 | 13,098 | 27,787 | 8,952 | 8,696 | 9,091 |
| RAM peak, this table | MiB | 90.0 | 145.0 | 89.0 | 69.0 | 257.0 | - |
| RAM peak, with the next table | MiB | 205.0 | 263.0 | - | 200.0 | 290.0 | - |
| Disk | MiB | 36.0 | 105.7 | 36.0 | 36.1 | 105.5 | - |

### Views, JSON, notifications, long texts, constraints and indexes

Beta 3 does not have most of these. PostgreSQL cannot build `longer_text_index`: its index rows end at 2,704 bytes.

| Work | Unit | Linux: beta 4 | PostgreSQL | Windows: beta 4 | PostgreSQL |
|---|---|---:|---:|---:|---:|
| table_update_c1 | /s | 3,117 | 2,489 | 555.0 | 562.0 |
| view_update_c1 | /s | 3,069 | 2,625 | 575.0 | 584.0 |
| table_update_c32 | /s | 46,033 | 27,027 | 12,621 | 8,541 |
| view_update_c32 | /s | 45,641 | 27,497 | 12,453 | 8,695 |
| table_insert_100k | ms | 47.4 | 163.4 | 71.0 | 195.3 |
| view_insert_100k | ms | 48.3 | 166.4 | 86.9 | 203.6 |
| table_update_100k | ms | 20.7 | 374.8 | 38.9 | 429.0 |
| view_update_100k | ms | 25.1 | 384.1 | 45.7 | 436.6 |
| table_delete_100k | ms | 15.4 | 101.3 | 22.9 | 135.2 |
| view_delete_100k | ms | 18.1 | 104.6 | 24.3 | 138.5 |
| matview_create | ms | 20.5 | 36.5 | 27.6 | 113.7 |
| matview_create_200k | ms | 115.4 | 129.4 | 170.5 | 213.7 |
| matview_refresh | ms | 18.6 | 25.7 | 22.9 | 77.7 |
| matview_refresh_200k | ms | 143.5 | 179.2 | 220.1 | 304.9 |
| matview_refresh_conc_200k | ms | 143.4 | 2,211 | 244.3 | 2,098 |
| matview_read | ms | 12.4 | 12.4 | 15.5 | 36.8 |
| json_arrow | ms | 10.4 | 13.3 | 16.9 | 24.6 |
| json_value | ms | 12.2 | 19.9 | 18.1 | 35.2 |
| json_value_int | ms | 11.6 | 37.1 | 13.5 | 51.4 |
| json_query | ms | 32.3 | 36.5 | 60.3 | 69.6 |
| json_exists | ms | 25.7 | 64.7 | 47.1 | 78.1 |
| json_table | ms | 205.1 | 208.8 | 258.1 | **205.1** |
| jsonb_array_elements | ms | 69.4 | 119.4 | 105.5 | 123.4 |
| is_json | ms | 12.8 | 34.4 | 16.2 | 44.8 |
| notify_c1 | /s | 55,357 | 32,166 | 28,856 | 24,105 |
| notify_c32 | /s | 206,200 | 36,201 | 131,930 | 71,689 |
| notify_listener_c1 | /s | 38,601 | 21,043 | 29,541 | 12,033 |
| update_notify_listener_c1 | /s | 2,489 | 1,892 | 536.0 | 465.0 |
| notify_listener_c32 | /s | 157,895 | 28,577 | 105,348 | 5,184 |
| update_notify_listener_c32 | /s | 3,449 | 3,056 | 516.0 | **554.0** |
| notify_received | /s | 1,012,170 | 268,669 | 688,532 | 86,090 |
| long_text_load | ms | 227.0 | 253.6 | 496.4 | **479.0** |
| long_text_index | ms | 70.9 | 508.3 | 105.9 | 1,326 |
| long_text_insert_10k | ms | 87.2 | 264.0 | 207.7 | 574.4 |
| long_text_lookup_c1 | /s | 37,181 | 17,787 | 21,940 | 9,356 |
| long_text_lookup_c32 | /s | 115,554 | 43,760 | 90,022 | 35,053 |
| longer_text_index | ms | 656.9 | - | 640.9 | - |
| create_index_200k | ms | 58.2 | 143.1 | 104.3 | 708.0 |
| reindex_index_200k | ms | 51.7 | 133.4 | 97.9 | 721.1 |
| reindex_table_200k | ms | 142.4 | 419.3 | 259.1 | 1,658 |
| kn_insert_100k | ms | 131.1 | 355.0 | 181.8 | 389.8 |
| kn_update_100k | ms | 296.6 | 483.5 | 388.9 | 540.6 |
| ki_insert_100k | ms | 202.3 | 363.6 | 268.0 | 359.8 |
| ki_update_100k | ms | 326.3 | 510.3 | 491.8 | 735.8 |
| kd_insert_100k | ms | 204.1 | 355.1 | 278.1 | 436.7 |
| kd_update_100k | ms | 324.4 | 518.0 | 434.5 | 747.3 |
| ki_shift_100k | ms | 385.6 | 906.4 | 520.9 | 1,139 |
| kd_shift_100k | ms | 396.4 | 1,316 | 531.4 | 1,133 |
| kn_insert_c1 | /s | 3,265 | 2,615 | 613.0 | 518.0 |
| kn_insert_c32 | /s | 43,850 | 31,222 | 10,690 | 7,668 |
| ki_insert_c1 | /s | 3,041 | 2,679 | 518.0 | **532.0** |
| ki_insert_c32 | /s | 46,113 | 30,797 | 10,851 | 7,920 |
| kd_insert_c1 | /s | 3,059 | 2,587 | 502.0 | **543.0** |
| kd_insert_c32 | /s | 46,744 | 28,061 | 10,642 | 7,860 |
| index_newest_20 | ms | 0.67 | 2.5 | 1.2 | 5.9 |
| index_state_newest_20 | ms | 0.16 | 0.86 | 0.30 | 3.6 |
| index_offset_2000 | ms | 0.73 | 1.0 | 0.92 | 3.7 |
| index_only_count | ms | 23.9 | 34.5 | 29.8 | 69.0 |
| index_only_month | ms | 2.2 | **1.8** | 2.3 | 4.8 |
| foreign_key_insert_100k | ms | 124.4 | 744.9 | 198.8 | 829.8 |
| foreign_key_cascade_50k | ms | 274.1 | 290.6 | 386.8 | **357.6** |
| check | ms | 17.7 | 42.2 | 96.3 | **72.1** |

### 15 scenarios, Linux

`prepared_pk` varies from round to round on this machine: 41,156 to 56,999 per second with beta 4, 51,306 to 58,997 with beta 3. The day before, beta 4 had 58,929 to 60,153 and beta 3 45,297 to 60,130.

| Scenario, per second | beta 4 | PostgreSQL | beta 3 |
|---|---:|---:|---:|
| select_1 | 61,306 | 48,200 | 58,007 |
| prepared_pk | 41,665 | 34,304 | **58,629** |
| concurrent_select_32c | 180,455 | 92,461 | 183,088 |
| concurrent_durable_write_32c | 48,072 | 37,430 | 47,281 |
| mixed_oltp_70_30_32c | 111,645 | 64,046 | 110,628 |
| batch_insert_100k | 348,411 | 207,327 | **357,961** |
| pipeline_d128_100k | 529,874 | 197,198 | 445,380 |
| range_scan_10k_x50 | 369.4 | 309.5 | 361.3 |
| count_sum_1m | 60.4 | 29.7 | 59.2 |
| group_by_1m_1k | 17.8 | 13.7 | 17.9 |
| join_3table_50k | 83.1 | 57.5 | **86.4** |
| order_by_topk_1m | 26.5 | 16.2 | 26.1 |
| jsonb_gin_indexed_x100 | 1,481 | 619.7 | **1,521** |
| large_stream_100k | 2,497,720 | 2,371,482 | 2,501,536 |
| conn_memory_100_idle | 4,508 | 148.3 | 4,582 |

### jemalloc instead of the allocator of glibc, Linux

Measured on 2026-12-29 with `94f9529`, not repeated: [raw data](cloud/beta4_94f9529/linux/). The server ran with `LD_PRELOAD=libjemalloc.so.2`. These are the figures that differ by more than 5 %; the others do not. jemalloc takes more memory and is not faster on the whole, so the default stays.

| Work | Unit | glibc | jemalloc |
|---|---|---:|---:|
| group_many | ms | 129.7 | 139.6 |
| distinct | ms | 87.4 | 94.1 |
| window | ms | 38.7 | 43.8 |
| exists | ms | 7.2 | 8.0 |
| pk_c1 | /s | 52,189 | 48,480 |
| range_c1 | /s | 25,023 | 23,190 |
| range_c32 | /s | 64,493 | **68,044** |
| idle_after_mb | MiB | 151.0 | 189.0 |
| ram_whole_run | MiB | 194.0 | 226.0 |
| table_delete_100k | ms | 15.1 | 16.5 |
| view_delete_100k | ms | 17.2 | 19.0 |
| json_table | ms | 202.3 | **188.3** |
| jsonb_array_elements | ms | 69.9 | **66.0** |
| long_text_lookup_c32 | /s | 115,707 | **124,595** |
| index_only_month | ms | 2.2 | 2.5 |

## Embedded, against SQLite

| Work | Unit | Linux: beta 4 | SQLite | beta 3 | Windows: beta 4 | SQLite |
|---|---|---:|---:|---:|---:|---:|
| load | ms | 953.9 | **921.9** | 1,041 | 1,269 | **1,200** |
| create_index | ms | 19.9 | 30.0 | 25.7 | 38.0 | 51.4 |
| count_sum | ms | 18.6 | 49.3 | 19.0 | 11.9 | 38.4 |
| filter | ms | 23.4 | 41.3 | 41.3 | 15.4 | 32.1 |
| group | ms | 65.6 | 661.5 | **62.4** | 53.0 | 625.3 |
| group_many | ms | 134.6 | 447.6 | 135.2 | 174.3 | 289.1 |
| topk | ms | 38.1 | 79.9 | 37.7 | 25.3 | 64.4 |
| order_pk_limit | ms | 0.0 | 0.0 | 0.0 | 0.0 | 0.0 |
| order_pk_desc | ms | 0.0 | 0.0 | 0.0 | 0.0 | 0.0 |
| join2 | ms | 46.5 | 55.0 | 62.1 | 36.9 | 47.7 |
| join3 | ms | 189.4 | 816.8 | **182.4** | 191.7 | 713.1 |
| distinct | ms | 99.2 | 152.3 | 98.2 | 101.4 | 145.3 |
| window | ms | 37.7 | 93.9 | 49.4 | 45.4 | 98.8 |
| like | ms | 33.3 | 72.8 | 67.0 | 24.8 | 61.2 |
| exists | ms | 7.0 | 26.9 | 16.4 | 9.1 | 23.9 |
| read_all | ms | 56.9 | 82.0 | **55.6** | 48.1 | 97.6 |
| read_by_id | /s | 1,610,350 | 478,409 | 1,620,145 | 1,465,122 | 334,474 |
| read_by_index | /s | 155,694 | **159,790** | **160,264** | 135,492 | **140,132** |
| read_range | /s | 60,506 | 54,610 | 60,153 | 63,878 | 53,365 |
| insert | /s | 3,655 | 3,229 | **3,822** | 614.4 | 299.8 |
| update | /s | 3,585 | 3,029 | **3,848** | 610.2 | 300.4 |
| delete | /s | 3,777 | 3,151 | **4,031** | 618.2 | 306.1 |
| insert_in_txn | /s | 2,282,029 | 1,858,539 | 2,024,635 | 1,817,296 | 1,566,477 |
| update_in_txn | /s | 1,261,496 | **1,302,121** | 1,216,439 | 1,060,994 | 1,080,894 |
| delete_in_txn | /s | 2,002,817 | 1,911,612 | 1,962,212 | 1,653,275 | **1,726,650** |
| update_all | ms | 28.2 | **24.7** | 28.5 | 52.6 | 87.3 |
| delete_half | ms | 13.3 | **12.0** | 13.8 | 23.6 | 36.0 |
| 4_read_by_id | /s | 2,715,900 | 1,206,972 | **2,934,476** | 2,743,574 | 1,565,281 |
| 4_scan | /s | 627.0 | 409.3 | 615.0 | 951.3 | 603.3 |
| 8_write | /s | 23,394 | 3,184 | 23,810 | 4,147 | 307.3 |
| 2_read_by_id_next_to_2_write | /s | 1,819,505 | 647,677 | **1,996,712** | 1,819,317 | 466,355 |
| 2_write_next_to_2_read_by_id | /s | 6,759 | 2,821 | 6,736 | 1,178 | 239.0 |
| 2_scan_next_to_2_write | /s | 558.7 | 343.3 | 553.0 | 808.0 | 279.3 |
| 2_write_next_to_2_scan | /s | 2,699 | 2,434 | 2,539 | 966.0 | 301.3 |
| ram_end | MB | 64.3 | 75.7 | 67.1 | 10.4 | **5.6** |
| ram_peak | MB | 97.3 | **84.7** | 97.3 | 90.9 | **84.8** |
| disk | MB | 38.2 | **32.0** | 38.2 | 38.2 | **32.0** |
| json_load | ms | 210.5 | **175.7** | - | 313.3 | 327.3 |
| json_arrow | ms | 9.2 | 14.2 | - | 9.7 | 14.4 |
| json_value | ms | 11.3 | 13.2 | - | 11.8 | 13.0 |
| json_value_int | ms | 10.1 | 18.7 | - | 8.1 | 19.8 |
| json_table | ms | 201.4 | **172.5** | - | 239.0 | **179.8** |
| json_index | ms | 31.2 | 50.4 | - | 59.1 | 78.0 |
| json_by_index | ms | 0.80 | **0.10** | - | 0.80 | **0.10** |
| table_insert_select | ms | 58.6 | **49.1** | - | 98.4 | **79.6** |
| view_insert_select | ms | 59.5 | 100.3 | - | 100.6 | 183.6 |
| view_update_half | ms | 25.0 | 91.4 | - | 55.0 | 139.8 |
| view_delete_half | ms | 15.6 | 71.1 | - | 20.7 | 79.1 |
| index_two_columns | ms | 29.1 | 37.8 | - | 48.4 | 87.5 |
| count_by_index | ms | 7.3 | **3.9** | - | 6.2 | **4.2** |
| newest_of_one | ms | 0.0 | 0.0 | - | 0.0 | 0.0 |
| reindex | ms | 28.1 | 36.9 | - | 46.7 | 68.0 |
| long_text_index | ms | 49.1 | 204.3 | - | 54.4 | 461.7 |
| long_text_lookup | /s | 245,041 | **336,226** | - | 251,489 | **269,533** |
| foreign_key_insert | ms | 137.9 | **79.3** | - | 184.8 | **117.4** |
| foreign_key_cascade | ms | 329.6 | **147.5** | - | 405.1 | **251.3** |
| ram_peak_with_more | MB | 150.1 | **96.1** | - | 138.2 | **98.3** |
| disk_with_more | MB | 119.3 | **94.9** | - | 119.3 | **94.9** |

### 32 scenarios

| Scenario, ms | Linux: beta 4 | SQLite | beta 3 | Windows: beta 4 | SQLite | RAM peak MiB, Linux (ours / SQLite) | Disk MiB, Linux (ours / SQLite) |
|---|---:|---:|---:|---:|---:|---:|---:|
| 10K Prepared SQL PK Reads | 5.6 | 14.6 | 5.5 | 8.2 | 21.4 | 9.7 / 5.3 | 1.0 / 0.2 |
| 10K PK Reads (C-ABI vs C-ABI) | 7.8 | 14.6 | **7.4** | 11.4 | 21.5 | 11.2 / 5.3 | 1.0 / 0.2 |
| 10K SQL INSERT (1 Txn, FULL) | 6.8 | **6.5** | 6.7 | 10.3 | 12.9 | 10.7 / 6.1 | 1.0 / 0.4 |
| Durable Commit 1W x 400 (FULL) | 114.8 | 371.3 | **99.1** | 619.3 | 1,227 | 8.6 / 5.4 | 0.1 / 0.0 |
| Durable Commit 8W x 50 (FULL) | 21.5 | 576.8 | **20.5** | 97.4 | 1,683 | 8.9 / 6.8 | 0.1 / 0.0 |
| Durable Commit 8W (SQ AppMutex) | 21.7 | 366.8 | **19.5** | 102.7 | 1,243 | 8.9 / 6.5 | 0.1 / 0.0 |
| 3-Table Star JOIN + GROUP BY | 8.2 | 25.2 | 8.5 | 10.5 | 24.0 | 13.0 / 7.1 | 2.0 / 0.9 |
| 50K JSONB Load + @> Filter | 38.3 | 42.2 | 38.7 | 46.6 | 47.3 | 20.1 / 14.6 | 4.0 / 3.0 |
| 50K FTS Index Build + Top-20 | 76.8 | 154.9 | 76.4 | 128.3 | 185.8 | 43.0 / 29.8 | 13.6 / 10.4 |
| 1M SQL INSERT (4096/txn)+ckpt | 912.0 | 1,269 | 904.4 | 1,323 | 1,724 | 82.5 / 71.5 | 77.8 / 72.2 |
| 1M SQL SELECT * (5 col, 64M) | 215.4 | 229.5 | 212.6 | 263.1 | 277.2 | 73.0 / 71.2 | 77.6 / 72.1 |
| 1M SQL SELECT * (5 col, 16M) | 196.7 | 213.5 | **192.2** | 237.7 | 255.4 | 24.2 / 21.4 | 77.6 / 72.1 |
| 1M SQL COUNT+SUM & GROUP BY | 108.1 | 439.0 | 108.0 | 133.0 | 609.3 | 74.1 / 116.9 | 77.6 / 72.1 |
| 1M SQL ORDER BY DESC LIMIT 20 | 62.9 | 100.8 | 62.5 | 69.5 | 147.5 | 73.3 / 71.3 | 77.6 / 72.1 |
| 1M SQL SELECT * LIMIT 10 | 77.7 | **64.2** | 84.3 | 96.4 | **90.0** | 8.4 / 4.9 | 77.6 / 72.1 |
| 250K Shuffled PK (16M) + Zipf | 437.5 | 2,335 | **428.3** | 585.8 | 3,576 | 31.8 / 23.9 | 22.2 / 15.6 |
| Churn 100K->Upd/Del->VACUUM | 164.8 | 192.8 | 163.7 | 340.1 | **312.5** | 25.7 / 15.8 | 5.3 / 5.1 |
| YCSB Mixed 8R+4W (WAL+FULL) | 18.3 | 223.5 | 18.6 | 99.2 | 706.3 | 10.9 / 8.1 | 0.7 / 1.1 |
| Long Snapshot + 20K Hot Upd | 17.0 | **14.6** | 17.1 | 32.1 | **30.6** | 10.2 / 5.2 | 0.5 / 0.1 |
| 2x Secondary Idx 100K + Range | 136.3 | 181.9 | 134.6 | 160.3 | 215.9 | 19.3 / 10.1 | 6.4 / 4.2 |
| 100K Uncheckpointed WAL Replay | 8.3 | **4.7** | **7.4** | 22.4 | **14.1** | 15.9 / 10.0 | 6.0 / 5.2 |
| 500x64KiB Overflow + VACUUM | 250.7 | 528.4 | **245.5** | 464.0 | 758.1 | 43.2 / 55.7 | 0.3 / 15.9 |
| OS Kill + Torn WAL/DWB Recovery | 1.6 | **1.0** | **1.4** | 8.7 | 16.5 | 9.3 / 5.2 | 0.1 / 0.5 |
| 8W Hotspot Transfer (Conflicts) | 112.3 | 495.8 | **95.7** | 591.6 | 1,544 | 9.8 / 6.9 | 0.3 / 0.0 |
| 50MiB Single Txn RB+CMT (16M) | 255.7 | 712.7 | 251.0 | 348.5 | 1,178 | 20.1 / 21.8 | 8.3 / 59.1 |
| FK CASCADE + UNIQUE+CHECK+TRIG | 85.9 | **74.3** | 191.9 | 115.5 | **94.1** | 14.2 / 5.9 | 1.5 / 0.8 |
| 300Kx50K JOIN+GB+Sort (16M) | 148.8 | 583.3 | **145.7** | 182.3 | 540.4 | 54.0 / 44.7 | 17.9 / 15.8 |
| S3-FIFO 128M Scan vs 8M Hot | 54.2 | 157.3 | **52.2** | 142.2 | 299.3 | 84.2 / 71.6 | 140.4 / 172.3 |
| Multi-Proc Lock + Kill Release | 0.80 | 1.2 | 0.80 | 9.1 | **7.4** | 8.8 / 5.3 | 0.3 / 0.1 |
| ChaCha20-Poly1305 AEAD vs Plain | 91.9 | **78.3** | **88.3** | 319.4 | **311.0** | 15.6 / 15.7 | 3.0 / 3.0 |
| GIN+FTS 15K->5K Upd->5K Del+VAC | 164.5 | 436.0 | 165.6 | 321.6 | 536.4 | 21.4 / 10.2 | 2.1 / 2.0 |
| Steady-State AutoCkpt Open-Loop | 699.7 | 699.7 | 699.7 | 952.8 | 2,244 | 24.7 / 15.5 | 10.9 / 10.8 |
