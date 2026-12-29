# Beta 4 compared with SQLite, PostgreSQL 18 and beta 3

Measured on 2026-12-29 with commit `94f9529`. All figures are medians of 3 rounds; in the 32 scenarios the 3 rounds are inside one run. A **bold** figure of another database or of beta 3 is more than 2 % better than ours. Raw data and the script that makes the tables: [cloud/beta4_94f9529](cloud/beta4_94f9529/).

- **Linux:** Google `n2-standard-4`. **Windows:** Azure `Standard_D4s_v5`, another machine and disk, so do not compare the two systems with each other. Both have 4 vCPUs.
- **Embedded** means calls inside the process; **PG Wire** means a server and a client over 127.0.0.1.
- The server ran with its defaults, a cache of 128 MB and checkpoints at 64 MB. PostgreSQL 18.7 ran with the settings in [pg_settings.txt](cloud/beta4_94f9529/linux/pg_settings.txt).
- Beta 3 was measured on the same Linux machine in the same session, not on Windows.
- PostgreSQL on Windows uses `wal_sync_method = fdatasync`, which makes a commit as durable as ours. The last column of the first PG Wire table is its default, `open_datasync`.
- `_c1` and `_c32` are 1 and 32 connections.

## Where we are behind

- **`EXISTS`** takes 8 % longer than on PostgreSQL on Linux; beta 3 took 2.5 times as long.
- **`JSON_TABLE`** and loading long texts take longer than on PostgreSQL on Windows, by 33 and 19 %, and adding a `CHECK` 15 %; an index-only count of one month 27 % longer on Linux. Single inserts and notifications with one listener are up to 8 % behind on Windows.
- **Foreign keys:** inserting 100K rows takes 1.6 to 1.7 times as long as SQLite, and deleting with `CASCADE` 1.7 to 2 times. The scenario with triggers and foreign keys takes 1.2 times as long, after 2.6 times in beta 3.
- **JSON, embedded:** loading takes 19 % longer than SQLite on Linux, `json_table` 17 % on Linux and 50 % on Windows, and one lookup through a JSON index 0.8 ms against 0.1.
- **Counting through an index**, embedded, takes 1.8 times as long as SQLite on both systems, and looking up long texts gives 27 % fewer per second on Linux.
- **Loading** 1M rows takes 2 % longer than SQLite on Linux and 18 % longer on Windows.
- **Size:** the file is 19 % larger than that of SQLite, and RAM is higher in most small scenarios.
- **Slower than beta 3, on Linux:** loading through the server by 11 % (2 % in another run on the same day), batches and pipelines of 100K inserts by 10 %, commits of 8 connections in the 32 scenarios by 7 to 11 %.
- In the 32 embedded scenarios, DovetailDB is at least as fast as SQLite (within 2 %) in 25 on Linux and 26 on Windows.

## PG Wire

The rows are equal to those of PostgreSQL in every query.

| Work | Unit | Linux: beta 4 | PostgreSQL | beta 3 | Windows: beta 4 | PostgreSQL | with its default sync |
|---|---|---:|---:|---:|---:|---:|---:|
| load | ms | 1,238 | 2,655 | **1,115** | 1,620 | 3,320 | - |
| count_sum | ms | 16.4 | 39.8 | 16.9 | 17.4 | 92.6 | - |
| filter | ms | 20.5 | 37.6 | 40.9 | 22.1 | 70.7 | - |
| group | ms | 62.7 | 88.3 | 62.2 | 56.2 | 149.8 | - |
| group_many | ms | 129.7 | 148.2 | 133.8 | 167.7 | 168.1 | - |
| topk | ms | 37.6 | 70.5 | 37.6 | 32.8 | 94.5 | - |
| order_pk_limit | ms | 0.10 | 0.66 | 0.10 | 0.19 | 2.1 | - |
| order_pk_desc | ms | 0.10 | 0.66 | 0.10 | 0.17 | 2.2 | - |
| join2 | ms | 45.1 | 57.3 | 61.6 | 42.3 | 97.2 | - |
| join3 | ms | 168.2 | 211.1 | **162.6** | 205.5 | 288.6 | - |
| distinct | ms | 87.4 | 202.7 | 86.0 | 110.2 | 251.2 | - |
| window | ms | 38.7 | 53.5 | 60.2 | 48.5 | 59.2 | - |
| like | ms | 32.8 | 46.5 | 65.0 | 30.7 | 84.5 | - |
| exists | ms | 7.2 | **6.6** | 16.5 | 10.6 | 11.3 | - |
| read_all | ms | 31.1 | 60.4 | 31.1 | 29.3 | 67.3 | - |
| one_c1 | /s | 52,337 | 28,270 | **55,050** | 27,728 | 25,605 | - |
| one_c32 | /s | 186,833 | 76,375 | 189,027 | 125,798 | 99,746 | - |
| pk_c1 | /s | 52,189 | 24,011 | 46,665 | 26,604 | 21,978 | - |
| pk_c32 | /s | 164,039 | 58,345 | 167,315 | 113,874 | 75,075 | - |
| range_c1 | /s | 25,023 | 9,095 | 25,403 | 17,858 | 10,138 | - |
| range_c32 | /s | 64,493 | 22,320 | 62,575 | 60,785 | 26,654 | - |
| upd_c1 | /s | 2,774 | 2,397 | 2,714 | 614.7 | 550.3 | 598.4 |
| upd_c32 | /s | 40,882 | 27,554 | 41,011 | 12,546 | 8,473 | 9,233 |
| tx_c1 | /s | 2,321 | 1,781 | 2,315 | 556.9 | 531.3 | **576.2** |
| tx_c32 | /s | 26,649 | 13,018 | 26,704 | 9,142 | 8,625 | 9,167 |
| RAM peak, this table | MiB | 90.0 | 144.0 | **87.0** | 78.0 | 258.0 | - |
| RAM peak, with the next table | MiB | 194.0 | 263.0 | - | 177.0 | 271.0 | - |
| Disk | MiB | 36.0 | 105.7 | 36.0 | 36.1 | 105.5 | - |

### Views, JSON, notifications, long texts, constraints and indexes

Beta 3 does not have most of these. PostgreSQL cannot build `longer_text_index`: its index rows end at 2,704 bytes.

| Work | Unit | Linux: beta 4 | PostgreSQL | Windows: beta 4 | PostgreSQL |
|---|---|---:|---:|---:|---:|
| table_update_c1 | /s | 2,769 | 2,324 | 564.0 | 546.0 |
| view_update_c1 | /s | 2,774 | 2,365 | 595.0 | 560.0 |
| table_update_c32 | /s | 40,969 | 27,624 | 13,079 | 8,578 |
| view_update_c32 | /s | 40,879 | 26,434 | 13,062 | 8,805 |
| table_insert_100k | ms | 47.0 | 161.5 | 67.0 | 209.7 |
| view_insert_100k | ms | 50.0 | 163.3 | 87.4 | 214.0 |
| table_update_100k | ms | 20.0 | 378.1 | 30.7 | 432.6 |
| view_update_100k | ms | 24.9 | 379.2 | 41.8 | 437.6 |
| table_delete_100k | ms | 15.1 | 103.2 | 24.4 | 139.6 |
| view_delete_100k | ms | 17.2 | 103.8 | 29.9 | 153.5 |
| matview_create | ms | 20.1 | 36.3 | 30.9 | 114.3 |
| matview_create_200k | ms | 113.6 | 129.7 | 173.5 | 211.4 |
| matview_refresh | ms | 18.5 | 25.5 | 23.6 | 76.9 |
| matview_refresh_200k | ms | 145.4 | 182.7 | 221.2 | 304.8 |
| matview_refresh_conc_200k | ms | 142.1 | 2,196 | 233.8 | 2,084 |
| matview_read | ms | 12.2 | 12.1 | 14.7 | 35.8 |
| json_arrow | ms | 10.1 | 12.8 | 17.1 | 27.3 |
| json_value | ms | 11.9 | 18.9 | 18.3 | 29.1 |
| json_value_int | ms | 10.9 | 36.3 | 14.0 | 57.3 |
| json_query | ms | 32.2 | 36.0 | 58.5 | 68.5 |
| json_exists | ms | 25.7 | 64.2 | 47.5 | 73.3 |
| json_table | ms | 202.3 | 208.9 | 264.3 | **198.1** |
| jsonb_array_elements | ms | 69.9 | 117.6 | 103.0 | 123.7 |
| is_json | ms | 13.1 | 34.2 | 16.5 | 52.0 |
| notify_c1 | /s | 57,544 | 30,193 | 28,094 | 24,200 |
| notify_c32 | /s | 207,967 | 35,848 | 133,508 | 72,284 |
| notify_listener_c1 | /s | 39,116 | 20,925 | 29,528 | 12,281 |
| update_notify_listener_c1 | /s | 2,222 | 1,787 | 537.0 | 468.0 |
| notify_listener_c32 | /s | 154,654 | 28,471 | 104,501 | 4,587 |
| update_notify_listener_c32 | /s | 2,913 | 2,619 | 511.0 | **551.0** |
| notify_received | /s | 993,869 | 265,552 | 696,969 | 86,080 |
| long_text_load | ms | 225.6 | 257.2 | 537.8 | **453.7** |
| long_text_index | ms | 71.3 | 508.3 | 94.5 | 1,234 |
| long_text_insert_10k | ms | 76.3 | 249.8 | 199.3 | 590.7 |
| long_text_lookup_c1 | /s | 37,133 | 16,834 | 22,475 | 9,399 |
| long_text_lookup_c32 | /s | 115,707 | 43,703 | 91,192 | 35,795 |
| longer_text_index | ms | 716.2 | - | 641.3 | - |
| create_index_200k | ms | 59.0 | 139.4 | 101.2 | 690.3 |
| reindex_index_200k | ms | 54.1 | 131.3 | 102.6 | 720.2 |
| reindex_table_200k | ms | 142.9 | 411.9 | 262.8 | 1,681 |
| kn_insert_100k | ms | 124.7 | 315.1 | 177.8 | 331.4 |
| kn_update_100k | ms | 281.4 | 519.6 | 384.4 | 541.5 |
| ki_insert_100k | ms | 196.3 | 315.1 | 269.4 | 359.2 |
| ki_update_100k | ms | 306.2 | 533.8 | 446.3 | 686.0 |
| kd_insert_100k | ms | 194.8 | 324.2 | 269.7 | 467.8 |
| kd_update_100k | ms | 305.9 | 530.3 | 446.1 | 744.8 |
| ki_shift_100k | ms | 377.0 | 1,103 | 504.8 | 1,194 |
| kd_shift_100k | ms | 391.3 | 1,090 | 531.0 | 1,139 |
| kn_insert_c1 | /s | 2,793 | 2,454 | 569.0 | 488.0 |
| kn_insert_c32 | /s | 40,989 | 30,406 | 10,109 | 7,143 |
| ki_insert_c1 | /s | 2,681 | 2,443 | 503.0 | **538.0** |
| ki_insert_c32 | /s | 41,201 | 30,178 | 10,944 | 8,099 |
| kd_insert_c1 | /s | 2,771 | 2,427 | 510.0 | **549.0** |
| kd_insert_c32 | /s | 31,129 | 27,171 | 9,112 | 7,911 |
| index_newest_20 | ms | 0.64 | 2.3 | 1.1 | 6.2 |
| index_state_newest_20 | ms | 0.16 | 0.82 | 0.29 | 3.4 |
| index_offset_2000 | ms | 0.70 | 0.99 | 0.93 | 3.6 |
| index_only_count | ms | 23.8 | 34.3 | 30.0 | 68.6 |
| index_only_month | ms | 2.2 | **1.7** | 2.1 | 4.7 |
| foreign_key_insert_100k | ms | 120.3 | 736.7 | 160.2 | 813.0 |
| foreign_key_cascade_50k | ms | 273.8 | 292.5 | 369.4 | **356.9** |
| check | ms | 19.2 | 52.0 | 93.1 | **80.8** |

### 15 scenarios, Linux

| Scenario, per second | beta 4 | PostgreSQL | beta 3 |
|---|---:|---:|---:|
| select_1 | 62,019 | 51,114 | 57,761 |
| prepared_pk | 59,998 | 34,851 | 49,323 |
| concurrent_select_32c | 178,981 | 90,769 | **183,049** |
| concurrent_durable_write_32c | 40,513 | 35,884 | 40,720 |
| mixed_oltp_70_30_32c | 106,507 | 63,263 | 106,246 |
| batch_insert_100k | 330,432 | 208,765 | **368,355** |
| pipeline_d128_100k | 501,822 | 204,370 | **559,378** |
| range_scan_10k_x50 | 380.2 | 308.6 | 378.2 |
| count_sum_1m | 60.7 | 30.4 | 59.1 |
| group_by_1m_1k | 17.8 | 13.9 | 17.9 |
| join_3table_50k | 84.8 | 58.0 | 84.7 |
| order_by_topk_1m | 27.5 | 16.1 | 26.7 |
| jsonb_gin_indexed_x100 | 1,592 | 703.9 | 1,565 |
| large_stream_100k | 2,523,402 | 2,530,769 | 2,498,055 |
| conn_memory_100_idle | 4,404 | 149.7 | **4,496** |

### jemalloc instead of the allocator of glibc, Linux

The server ran with `LD_PRELOAD=libjemalloc.so.2`. These are the figures that differ by more than 5 %; the others do not. jemalloc takes more memory and is not faster on the whole, so the default stays.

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
| load | ms | 930.5 | **908.5** | 1,004 | 1,358 | **1,147** |
| create_index | ms | 17.9 | 29.1 | 32.0 | 37.3 | 48.9 |
| count_sum | ms | 17.4 | 44.7 | 17.7 | 12.1 | 38.6 |
| filter | ms | 22.1 | 34.3 | 40.7 | 15.3 | 31.8 |
| group | ms | 62.6 | 500.1 | 61.5 | 55.4 | 620.3 |
| group_many | ms | 129.4 | 355.9 | 129.5 | 172.9 | 287.6 |
| topk | ms | 37.5 | 76.6 | 37.1 | 26.1 | 65.0 |
| order_pk_limit | ms | 0.0 | 0.0 | 0.0 | 0.0 | 0.0 |
| order_pk_desc | ms | 0.0 | 0.0 | 0.0 | 0.0 | 0.0 |
| join2 | ms | 45.1 | 47.7 | 60.6 | 37.7 | 47.8 |
| join3 | ms | 173.2 | 582.7 | **163.3** | 191.5 | 672.5 |
| distinct | ms | 88.7 | 149.0 | 88.4 | 103.4 | 145.3 |
| window | ms | 36.5 | 93.7 | 48.2 | 45.0 | 98.7 |
| like | ms | 32.8 | 68.3 | 66.2 | 24.3 | 61.6 |
| exists | ms | 6.9 | 26.5 | 15.9 | 8.9 | 24.1 |
| read_all | ms | 55.6 | 81.4 | 54.6 | 49.0 | 97.8 |
| read_by_id | /s | 1,695,314 | 483,312 | 1,663,419 | 1,427,935 | 339,291 |
| read_by_index | /s | 167,980 | 162,929 | 170,771 | 152,652 | 140,441 |
| read_range | /s | 59,743 | 53,934 | 60,791 | 66,132 | 53,961 |
| insert | /s | 2,959 | 2,882 | **3,101** | 622.3 | 310.4 |
| update | /s | 3,050 | 2,887 | 3,070 | 643.4 | 289.6 |
| delete | /s | 3,096 | 2,907 | 3,142 | 654.3 | 298.1 |
| insert_in_txn | /s | 2,348,939 | 1,878,641 | 2,289,011 | 1,832,381 | 1,572,456 |
| update_in_txn | /s | 1,371,316 | 1,306,891 | 1,203,682 | 1,034,326 | **1,083,892** |
| delete_in_txn | /s | 2,019,218 | 1,916,835 | 1,934,272 | 1,630,680 | **1,728,608** |
| update_all | ms | 26.2 | **24.1** | 27.2 | 45.1 | 82.4 |
| delete_half | ms | 12.6 | **11.7** | 13.4 | 19.7 | 31.5 |
| 4_read_by_id | /s | 2,856,902 | 1,361,659 | **3,011,613** | 2,791,006 | 1,476,529 |
| 4_scan | /s | 630.0 | 412.0 | 617.0 | 953.3 | 604.3 |
| 8_write | /s | 21,265 | 2,889 | 21,059 | 4,709 | 314.7 |
| 2_read_by_id_next_to_2_write | /s | 2,003,655 | 677,643 | **2,078,699** | 1,927,830 | 477,711 |
| 2_write_next_to_2_read_by_id | /s | 5,882 | 2,680 | 5,829 | 1,223 | 240.7 |
| 2_scan_next_to_2_write | /s | 568.3 | 358.0 | 563.7 | 806.0 | 288.0 |
| 2_write_next_to_2_scan | /s | 2,220 | **2,453** | 2,163 | 984.0 | 295.7 |
| ram_end | MB | 65.1 | 75.6 | 68.0 | 10.5 | **5.5** |
| ram_peak | MB | 96.7 | **84.2** | 96.8 | 89.6 | **84.8** |
| disk | MB | 38.2 | **32.0** | 38.2 | 38.2 | **32.0** |
| json_load | ms | 207.0 | **174.2** | - | 301.7 | 332.4 |
| json_arrow | ms | 9.1 | 13.5 | - | 9.9 | 14.3 |
| json_value | ms | 11.0 | 12.6 | - | 12.0 | 12.8 |
| json_value_int | ms | 9.9 | 18.0 | - | 9.5 | 19.8 |
| json_table | ms | 200.6 | **171.4** | - | 268.9 | **179.5** |
| json_index | ms | 30.6 | 48.7 | - | 57.6 | 76.3 |
| json_by_index | ms | 0.80 | **0.10** | - | 0.80 | **0.10** |
| table_insert_select | ms | 58.0 | **48.8** | - | 100.7 | **80.6** |
| view_insert_select | ms | 57.9 | 99.8 | - | 106.4 | 182.3 |
| view_update_half | ms | 23.9 | 89.5 | - | 53.0 | 129.8 |
| view_delete_half | ms | 14.8 | 69.2 | - | 21.3 | 79.0 |
| index_two_columns | ms | 27.0 | 35.3 | - | 48.4 | 86.6 |
| count_by_index | ms | 7.1 | **4.0** | - | 7.8 | **4.3** |
| newest_of_one | ms | 0.0 | 0.0 | - | 0.0 | 0.0 |
| reindex | ms | 26.4 | 35.2 | - | 46.5 | 62.3 |
| long_text_index | ms | 45.0 | 205.2 | - | 55.9 | 437.2 |
| long_text_lookup | /s | 274,756 | **375,045** | - | 266,717 | **278,407** |
| foreign_key_insert | ms | 128.3 | **79.0** | - | 188.5 | **109.3** |
| foreign_key_cascade | ms | 302.0 | **149.0** | - | 416.6 | **241.4** |
| ram_peak_with_more | MB | 151.5 | **96.1** | - | 137.9 | **98.8** |
| disk_with_more | MB | 119.3 | **94.9** | - | 119.3 | **94.9** |

### 32 scenarios

| Scenario, ms | Linux: beta 4 | SQLite | beta 3 | Windows: beta 4 | SQLite | RAM peak MiB, Linux (ours / SQLite) | Disk MiB, Linux (ours / SQLite) |
|---|---:|---:|---:|---:|---:|---:|---:|
| 10K Prepared SQL PK Reads | 5.7 | 14.6 | **5.4** | 8.1 | 21.2 | 9.6 / 5.4 | 1.0 / 0.2 |
| 10K PK Reads (C-ABI vs C-ABI) | 7.6 | 14.6 | **7.4** | 11.5 | 21.4 | 11.3 / 5.3 | 1.0 / 0.2 |
| 10K SQL INSERT (1 Txn, FULL) | 6.7 | **6.4** | **6.5** | 9.7 | **8.8** | 10.5 / 6.2 | 1.0 / 0.4 |
| Durable Commit 1W x 400 (FULL) | 130.9 | 397.3 | 130.3 | 629.1 | 1,240 | 8.6 / 5.5 | 0.1 / 0.0 |
| Durable Commit 8W x 50 (FULL) | 24.5 | 688.3 | **23.0** | 97.8 | 1,718 | 8.9 / 6.7 | 0.1 / 0.0 |
| Durable Commit 8W (SQ AppMutex) | 25.9 | 442.9 | **23.4** | 109.2 | 1,342 | 8.8 / 6.8 | 0.1 / 0.0 |
| 3-Table Star JOIN + GROUP BY | 7.9 | 24.8 | 8.1 | 9.8 | 24.1 | 12.8 / 7.3 | 2.0 / 0.9 |
| 50K JSONB Load + @> Filter | 37.7 | 41.9 | 37.2 | 46.6 | 47.1 | 19.7 / 14.8 | 4.0 / 3.0 |
| 50K FTS Index Build + Top-20 | 72.3 | 150.4 | 72.1 | 127.6 | 176.1 | 42.9 / 30.1 | 13.6 / 10.4 |
| 1M SQL INSERT (4096/txn)+ckpt | 904.5 | 1,267 | 888.8 | 1,312 | 1,774 | 82.3 / 71.8 | 77.8 / 72.2 |
| 1M SQL SELECT * (5 col, 64M) | 210.8 | 231.2 | 210.5 | 258.4 | 274.6 | 72.8 / 71.3 | 77.6 / 72.1 |
| 1M SQL SELECT * (5 col, 16M) | 191.1 | 209.3 | 188.3 | 234.9 | 255.5 | 24.1 / 21.4 | 77.6 / 72.1 |
| 1M SQL COUNT+SUM & GROUP BY | 106.1 | 420.7 | 106.4 | 144.8 | 597.7 | 73.9 / 117.0 | 77.6 / 72.1 |
| 1M SQL ORDER BY DESC LIMIT 20 | 61.4 | 97.9 | 61.0 | 67.8 | 150.3 | 73.2 / 71.3 | 77.6 / 72.1 |
| 1M SQL SELECT * LIMIT 10 | 77.9 | **63.9** | 82.8 | 97.0 | **90.5** | 8.4 / 4.8 | 77.6 / 72.1 |
| 250K Shuffled PK (16M) + Zipf | 409.4 | 2,285 | 406.0 | 580.7 | 3,510 | 31.3 / 24.0 | 22.2 / 15.6 |
| Churn 100K->Upd/Del->VACUUM | 162.9 | 191.1 | 162.3 | 319.2 | **307.6** | 25.6 / 16.1 | 5.3 / 5.1 |
| YCSB Mixed 8R+4W (WAL+FULL) | 23.8 | 230.8 | **23.1** | 92.1 | 704.0 | 10.7 / 8.7 | 0.7 / 1.1 |
| Long Snapshot + 20K Hot Upd | 18.0 | **14.6** | **17.0** | 34.3 | 41.1 | 10.1 / 5.4 | 0.5 / 0.1 |
| 2x Secondary Idx 100K + Range | 136.7 | 178.4 | **133.4** | 159.4 | 213.6 | 19.1 / 10.2 | 6.4 / 4.2 |
| 100K Uncheckpointed WAL Replay | 6.8 | **3.9** | 6.9 | 21.4 | **14.6** | 16.1 / 10.3 | 6.0 / 5.2 |
| 500x64KiB Overflow + VACUUM | 242.1 | 522.9 | 243.5 | 463.7 | 751.5 | 43.1 / 56.0 | 0.3 / 15.9 |
| OS Kill + Torn WAL/DWB Recovery | 1.4 | **0.80** | **1.3** | 10.6 | 12.2 | 9.2 / 5.4 | 0.1 / 0.5 |
| 8W Hotspot Transfer (Conflicts) | 118.2 | 493.6 | 121.6 | 516.8 | 1,537 | 9.7 / 6.8 | 0.3 / 0.0 |
| 50MiB Single Txn RB+CMT (16M) | 248.8 | 706.0 | 249.6 | 343.0 | 1,170 | 20.1 / 21.9 | 8.3 / 59.1 |
| FK CASCADE + UNIQUE+CHECK+TRIG | 85.0 | **72.4** | 191.2 | 114.1 | **93.8** | 14.1 / 6.1 | 1.5 / 0.8 |
| 300Kx50K JOIN+GB+Sort (16M) | 134.1 | 498.4 | 143.7 | 180.6 | 524.1 | 52.5 / 44.8 | 17.9 / 15.8 |
| S3-FIFO 128M Scan vs 8M Hot | 53.7 | 148.6 | 52.8 | 151.4 | 295.1 | 84.2 / 71.5 | 140.4 / 172.3 |
| Multi-Proc Lock + Kill Release | 0.80 | 1.3 | 0.80 | 9.4 | 10.0 | 8.6 / 5.2 | 0.3 / 0.1 |
| ChaCha20-Poly1305 AEAD vs Plain | 99.4 | **88.0** | 99.3 | 329.8 | **311.4** | 15.5 / 15.4 | 3.0 / 3.0 |
| GIN+FTS 15K->5K Upd->5K Del+VAC | 165.8 | 433.7 | 163.9 | 321.2 | 550.8 | 21.2 / 10.4 | 2.1 / 2.0 |
| Steady-State AutoCkpt Open-Loop | 699.7 | 699.7 | 699.7 | 1,062 | 2,280 | 24.5 / 15.8 | 10.9 / 10.8 |
