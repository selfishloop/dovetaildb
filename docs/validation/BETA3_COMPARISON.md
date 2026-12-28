# Beta 3 compared with SQLite, PostgreSQL 18 and beta 2

Measured on 2026-12-27 with commit `a2ee05a`. `v0.2.0-beta.3` has two later changes for writes on Windows (`5b54860`, `b09d560`); what was measured with or after them says so. All figures are medians. A **bold** figure of another database is more than 2 % better than ours. Raw data and scripts: [cloud/beta3_a2ee05a/](cloud/beta3_a2ee05a/). The purchasing application, the drivers and the bindings were tested a day earlier with `66a8f24`: [cloud/beta3_66a8f24/](cloud/beta3_66a8f24/).

The server ran with its defaults, a cache of 128 MB and checkpoints at 64 MB; embedded, these are 64 MB and 32 MB.

- **Linux:** Google `n2-standard-4`. **Windows:** Azure `Standard_D4s_v5`, another machine and disk, so do not compare the two systems with each other.
- **Embedded** means calls inside the process; **PG Wire** means a server and a client over 127.0.0.1.
- 3 rounds each. In the 32 scenarios 3 rounds inside one run.
- Beta 2 was measured on the same Linux machine in the same session, not on Windows.
- PostgreSQL on Windows uses `wal_sync_method = fdatasync` here, which makes a commit as durable as ours. The last column of the PG Wire table is its default, `open_datasync`.

## Correctness

| Check | Linux | Windows |
|---|---|---|
| Workspace tests (`b09d560`) | 342 passed, 0 failed | 342 passed, 0 failed |
| Tests with injected failures (`b09d560`) | 238 passed, 0 failed | 238 passed, 0 failed |
| SQLancer, 6 checks of 10 minutes | 2.3 million statements, no wrong answer, no crash | NOT RUN |
| Rehearsal, 10 minutes of mixed work | PASS, 37,559 ops/s, 0 problems, RAM peak 211.6 MiB | 3 runs, all PASS, 18,141 / 24,034 / 25,043 ops/s, 0 problems, RAM peak 190.5-206.2 MiB |
| Longest insert in the rehearsal | 124 ms | 1.03 s |
| Longest large text write in the rehearsal | 113 ms | 1.00 s |
| Longest commit, 1 writer / 8 writers (60 s, 2 rounds) | not measured in this round | 510 / 101 ms |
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

8 hours of mixed load: PASS on Linux, **FAIL on Windows** with 2 lock timeouts and no wrong or lost data, see [Mixed load](#mixed-load).

## Known gaps

- Triggers with foreign keys take 2.6 times as long as SQLite and 2.5 times as long as beta 2 on Linux.
- Reading 1M whole rows takes 1.9-2.1 times as long as beta 2; SQLite is a little slower than ours.
- `EXISTS` takes 2.3 times as long as PostgreSQL on Linux; `LIKE`, window functions, a simple filter and a join of two tables are also behind there.
- The file is 19 % larger than that of SQLite in the 1M row test, and RAM is higher in most small scenarios.
- Reopening with 100K rows in the log, `LIMIT 10` repeated 20,000 times, and the encrypted database are slower than SQLite (its database is not encrypted here).
- Some writes on Windows wait for up to a second under the mixed load of the rehearsal. The slowest of its three runs came right after other measurements; the causes were found later, see [Mixed load](#mixed-load). The sizes of cache and checkpoints are not it: in alternating runs, 128 and 64 MB reached 24,034 and 25,043 ops/s, and 64 and 32 MB 23,425 and 23,230.

## Mixed load

32 connections do short reads and updates for 15 minutes, then all kinds of work for 30, then the same next to long transactions for 15. All rows are checked at the end.

**Against PostgreSQL 18.7, Linux, PG Wire, 1 hour each.** DovetailDB ran with `5b54860`, PostgreSQL with its defaults except for 250 connections. Both had 0 problems. For PostgreSQL only the number and sum of the rows were compared at the end.

| | DovetailDB | PostgreSQL |
|---|---:|---:|
| Operations in the hour | **122.4 million** | 78.2 million |
| Part 1, short work, per second | **59,256** | 39,700 |
| Part 2, all kinds of work, per second | **26,826** | 16,392 |
| Part 3, with long transactions, per second | **22,367** | 13,791 |
| Read of an account, average / longest | **0.34** / 159 ms | 0.84 / **153 ms** |
| Insert, average / longest | **2.98** / 699 ms | 4.54 / **473 ms** |
| Update, average / longest | **2.88** / 619 ms | 4.48 / **473 ms** |
| Document search, average / longest | **2.65** / 293 ms | 12.17 / **182 ms** |
| Document write, average / longest | 5.55 / **421 ms** | **4.60** / 715 ms |
| Read through an index, average / longest | 9.43 / 192 ms | **4.39** / **157 ms** |
| Peak RAM | **321 MB** | 474 MB |
| Peak disk | 2,645 MB | **1,822 MB** |

DovetailDB had 8.1 million rows at the end and PostgreSQL 5.4 million, because it did more work in the same time.

**Windows, PG Wire, 1 hour each, before and after the two changes.** Pages of a checkpoint were written one after the other, and pages that did not fit in memory were written to a temporary file again each time they were only read.

| | Before | `b09d560` |
|---|---:|---:|
| Part 2, per second | 6,800 | 10,067 |
| Part 3, per second | 3,343 | 6,473 |
| Slowest 1 % of writes, part 2 / part 3 | 277 / 805 ms | 70 / 306 ms |
| Longest single write | not evaluated | 1.16 s |
| Longest checkpoint | 635 s | 65 s |
| Peak RAM | 198 MB | 239 MB |
| Peak disk | 3,269 MB | 1,220 MB |

**8 hours, PG Wire, `b09d560`, Linux (Google) and Windows (Azure), 2026-12-27.** The same work: 2 hours of part 1, 4 of part 2, 2 of part 3. Speeds and the slowest 1 % are medians of short samples taken every 5 minutes.

| | Linux | Windows |
|---|---:|---:|
| Result | PASS | **FAIL** |
| Problems | 0 | 2 lock timeouts |
| Operations | 879.7 million | 328.5 million |
| Part 1, short work, per second | 58,925 | 29,158 |
| Part 2, first two hours, per second | 22,664 | 5,331 |
| Part 2, last two hours, per second | 20,892 | 3,163 |
| Part 3, with long transactions, per second | 17,306 | 2,579 |
| Part 1, short work, slowest 1 % of writes | 3 ms | 7 ms |
| Part 2, first two hours, slowest 1 % of writes | 12 ms | 283 ms |
| Part 2, last two hours, slowest 1 % of writes | 12 ms | 893 ms |
| Part 3, with long transactions, slowest 1 % of writes | 16 ms | 963 ms |
| Longest single write | 2.4 s | 4.3 s |
| Peak RAM | 956 MB | 330 MB |
| Rows compared after the server was killed | all the same | all the same |

On Windows two transfers ended with SQLSTATE 55P03 after 27,838 and 28,458 seconds, because they had waited 5 seconds for a row lock. The slowdown on Windows is not solved: checkpoints came every 30 to 60 seconds in the first 40 minutes of part 2 and every 270 to 470 seconds in the last half hour.

The disk of the Windows machine slows down under this load. It is an Azure disk with 1,100 guaranteed operations per second. The same test program, 8 threads writing 16 KB each, reached about 580 writes per second right after a load of 36 minutes was stopped, and 3,500 after 5 minutes of rest. Commits wait behind the writes of the checkpoint then. Why the disk falls below 1,100 is not known.

**1 hour on Linux with the disk limited to 1,100 operations and 125 MB per second, PG Wire, 2026-12-28.** The same work and machine as in the first table, one run each.

| | DovetailDB `b09d560` | PostgreSQL 18.7 |
|---|---:|---:|
| Result | PASS | PASS |
| Operations | **54.3 million** | 26.5 million |
| Update of an account, average / longest | **6.5** / **2,209 ms** | 12.2 / 7,647 ms |
| Insert, average / longest | **10.0** / **2,204 ms** | 25.4 / 7,648 ms |
| Read of an account, average / longest | **0.30** / **183 ms** | 0.65 / 3,497 ms |
| Read through an index, average / longest | 3.29 / **75 ms** | **2.64** / 1,001 ms |

Two earlier runs of 8 hours: `66a8f24` passed on Linux and failed on Windows with 1 lock timeout. `de9f7bb` passed on Linux with 828 million operations and a peak RAM of 780 MB; on Windows it was stopped after 6 hours and 11 minutes with 12 lock timeouts, and its rows were not compared.

## Embedded, against SQLite and beta 2 (1M rows)

| Work | Unit | Linux: beta 3 | SQLite | beta 2 | Windows: beta 3 | SQLite |
|---|---:|---:|---:|---:|---:|---:|
| load | ms | 940.6 | **912.2** | 1,765 | 1,330 | 1,460 |
| create_index | ms | 25.3 | 29.7 | **23.2** | 50.1 | 65.3 |
| count_sum | ms | 18.6 | 48.6 | 36.7 | 12.1 | 38.1 |
| filter | ms | 41.3 | 40.5 | 138.9 | 29.1 | 31.2 |
| group | ms | 63.7 | 652.0 | **58.9** | 47.4 | 577.8 |
| group_many | ms | 135.5 | 440.7 | **105.7** | 173.2 | 285.9 |
| topk | ms | 37.8 | 79.1 | 43.6 | 25.3 | 63.9 |
| order_pk_limit | ms | 0.00 | 0.00 | 0.00 | 0.00 | 0.00 |
| order_pk_desc | ms | 0.00 | 0.00 | 148.8 | 0.00 | 0.00 |
| join2 | ms | 62.1 | **57.7** | **56.0** | 49.7 | **47.3** |
| join3 | ms | 186.9 | 810.4 | 1,361 | 181.6 | 657.6 |
| distinct | ms | 96.4 | 152.3 | 236.9 | 101.3 | 145.3 |
| window | ms | 49.5 | 94.7 | **47.2** | 62.5 | 98.8 |
| like | ms | 67.0 | 72.5 | 245.1 | 52.9 | 61.1 |
| exists | ms | 16.7 | 27.2 | 73.1 | 18.1 | 23.8 |
| read_all | ms | 57.3 | 82.3 | 145.2 | 46.6 | 98.0 |
| read_by_id | /s | 1,534,076 | 479,803 | 1,423,018 | 1,475,140 | 334,716 |
| read_by_index | /s | 159,440 | 159,422 | 101,159 | 147,594 | 139,981 |
| read_range | /s | 59,140 | 53,346 | 37,369 | 63,945 | 52,150 |
| insert | /s | 3,179 | 2,788 | **3,314** | 599.1 | 287.4 |
| update | /s | 3,164 | 2,805 | 3,041 | 614.4 | 281.7 |
| delete | /s | 3,238 | 2,975 | 3,111 | 611.7 | 285.4 |
| insert_in_txn | /s | 2,316,808 | 1,860,702 | 1,662,196 | 1,848,812 | 1,556,302 |
| update_in_txn | /s | 1,336,195 | 1,295,937 | 441,656 | 1,039,084 | **1,083,008** |
| delete_in_txn | /s | 1,986,173 | 1,913,328 | 425,170 | 1,578,574 | **1,726,806** |
| update_all | ms | 29.2 | **25.4** | 206.4 | 52.2 | 110.4 |
| delete_half | ms | 13.9 | **11.5** | 120.3 | 19.8 | 62.9 |
| 4_read_by_id | /s | 2,912,074 | 1,242,640 | 2,327,843 | 2,814,080 | 1,729,452 |
| 4_scan | /s | 614.3 | 409.3 | 457.0 | 953.3 | 601.0 |
| 8_write | /s | 21,057 | 2,872 | 10,973 | 4,029 | 302.7 |
| 2_read_by_id_next_to_2_write | /s | 1,855,352 | 664,264 | 1,644,085 | 1,853,667 | 466,154 |
| 2_write_next_to_2_read_by_id | /s | 5,948 | 2,711 | 3,432 | 1,163 | 228.7 |
| 2_scan_next_to_2_write | /s | 550.7 | 346.3 | 492.7 | 807.7 | 283.3 |
| 2_write_next_to_2_scan | /s | 2,249 | **2,435** | 257.0 | 968.3 | 297.7 |
| ram_end | MB | 68.0 | 74.8 | 434.9 | 9.8 | **5.5** |
| ram_peak | MB | 97.7 | **84.0** | 1,324 | 89.2 | **84.8** |
| disk | MB | 38.2 | **32.0** | 60.6 | 38.2 | **32.0** |

## Embedded, 32 scenarios (ms)

| Scenario | Linux: beta 3 | SQLite | beta 2 | Windows: beta 3 | SQLite | RAM peak MiB, Linux (ours / SQLite) | Disk MiB, Linux (ours / SQLite) |
|---|---:|---:|---:|---:|---:|---:|---:|
| 10K Prepared SQL PK Reads | 5.5 | 14.5 | **4.2** | 8.4 | 21.6 | 9.3 / 5.3 | 1.0 / 0.2 |
| 10K PK Reads (C-ABI vs C-ABI) | 7.6 | 14.8 | **5.8** | 11.4 | 21.9 | 10.6 / 5.4 | 1.0 / 0.2 |
| 10K SQL INSERT (1 Txn, FULL) | 7.0 | **6.6** | **6.6** | 10.9 | 11.4 | 10.4 / 6.0 | 1.0 / 0.4 |
| Durable Commit 1W x 400 (FULL) | 119.8 | 396.5 | 129.6 | 679.5 | 1,296 | 8.4 / 5.5 | 0.1 / 0.0 |
| Durable Commit 8W x 50 (FULL) | 21.7 | 583.0 | 36.1 | 101.8 | 1,626 | 8.7 / 6.5 | 0.1 / 0.0 |
| Durable Commit 8W (SQ AppMutex) | 23.2 | 407.4 | 37.6 | 108.1 | 1,325 | 8.7 / 6.6 | 0.1 / 0.0 |
| 3-Table Star JOIN + GROUP BY | 8.2 | 25.3 | **5.4** | 9.5 | 24.0 | 12.6 / 7.4 | 2.0 / 0.9 |
| 50K JSONB Load + @> Filter | 38.7 | 42.6 | 39.9 | 45.3 | 47.9 | 19.6 / 14.6 | 4.0 / 3.0 |
| 50K FTS Index Build + Top-20 | 78.1 | 153.3 | 106.6 | 125.9 | 183.1 | 42.6 / 29.8 | 13.6 / 10.4 |
| 1M SQL INSERT (4096/txn)+ckpt | 911.0 | 1,284 | 1,131 | 1,350 | 1,779 | 82.1 / 71.8 | 77.8 / 72.2 |
| 1M SQL SELECT * (5 col, 64M) | 221.0 | 228.2 | **117.3** | 256.0 | 270.9 | 72.8 / 71.2 | 77.6 / 72.1 |
| 1M SQL SELECT * (5 col, 16M) | 204.8 | 212.1 | **99.7** | 233.3 | 252.7 | 23.9 / 21.4 | 77.6 / 72.1 |
| 1M SQL COUNT+SUM & GROUP BY | 108.7 | 434.9 | 149.5 | 146.8 | 587.2 | 73.8 / 116.9 | 77.6 / 72.1 |
| 1M SQL ORDER BY DESC LIMIT 20 | 62.8 | 100.1 | 78.2 | 70.6 | 145.5 | 73.0 / 71.3 | 77.6 / 72.1 |
| 1M SQL SELECT * LIMIT 10 | 90.4 | **68.4** | - (100 repeats only) | 112.2 | **90.4** | 8.2 / 4.9 | 77.6 / 72.1 |
| 250K Shuffled PK (16M) + Zipf | 430.0 | 2,343 | 521.6 | 580.7 | 3,612 | 31.2 / 23.9 | 22.2 / 15.6 |
| Churn 100K->Upd/Del->VACUUM | 166.7 | 192.5 | 316.6 | 332.1 | 355.1 | 25.4 / 15.9 | 5.3 / 5.1 |
| YCSB Mixed 8R+4W (WAL+FULL) | 22.3 | 230.6 | 29.9 | 100.7 | 807.8 | 10.2 / 8.4 | 0.7 / 1.1 |
| Long Snapshot + 20K Hot Upd | 18.0 | **15.7** | 19.8 | 31.1 | **30.2** | 10.0 / 5.4 | 0.5 / 0.1 |
| 2x Secondary Idx 100K + Range | 136.9 | 181.7 | 157.3 | 162.6 | 215.0 | 18.9 / 10.0 | 6.4 / 4.2 |
| 100K Uncheckpointed WAL Replay | 8.2 | **4.7** | 17.9 | 22.3 | **14.2** | 15.6 / 10.2 | 6.0 / 5.2 |
| 500x64KiB Overflow + VACUUM | 249.1 | 529.6 | **241.5** | 454.0 | 775.3 | 42.9 / 55.9 | 0.3 / 15.9 |
| OS Kill + Torn WAL/DWB Recovery | 1.5 | **1.0** | **1.2** | 10.4 | 11.8 | 9.0 / 5.3 | 0.1 / 0.5 |
| 8W Hotspot Transfer (Conflicts) | 117.6 | 490.7 | **101.9** | 575.6 | 1,647 | 9.3 / 6.8 | 0.3 / 0.0 |
| 50MiB Single Txn RB+CMT (16M) | 251.7 | 713.6 | 278.1 | 331.2 | 1,259 | 19.9 / 21.6 | 8.3 / 59.1 |
| FK CASCADE + UNIQUE+CHECK+TRIG | 190.8 | **74.6** | **76.2** | 258.1 | **103.0** | 13.7 / 6.1 | 1.5 / 0.8 |
| 300Kx50K JOIN+GB+Sort (16M) | 157.7 | 577.4 | **132.2** | 189.8 | 528.3 | 51.6 / 44.6 | 17.9 / 15.8 |
| S3-FIFO 128M Scan vs 8M Hot | 53.7 | 157.9 | 62.1 | 154.7 | 300.1 | 83.7 / 71.5 | 140.4 / 172.3 |
| Multi-Proc Lock + Kill Release | 0.90 | 1.3 | 1.6 | 9.6 | **6.6** | 8.4 / 5.2 | 0.3 / 0.1 |
| ChaCha20-Poly1305 AEAD vs Plain | 102.3 | **89.1** | 113.3 | 310.7 | **290.5** | 14.9 / 14.9 | 3.0 / 3.0 |
| GIN+FTS 15K->5K Upd->5K Del+VAC | 171.8 | 436.7 | 197.0 | 333.2 | 530.7 | 20.9 / 10.2 | 2.1 / 2.0 |
| Steady-State AutoCkpt Open-Loop | 699.7 | 699.7 | 699.7 | 999.2 | 2,351 | 23.7 / 15.5 | 10.9 / 10.8 |

## PG Wire, against PostgreSQL 18 and beta 2

| Work | Unit | Linux: beta 3 | PostgreSQL | beta 2 | Windows: beta 3 | PostgreSQL | PostgreSQL, its default sync |
|---|---:|---:|---:|---:|---:|---:|---:|
| load_ms | ms | 1,142 | 2,710 | - (loaded another way) | 1,755 | 3,325 | - |
| count_sum | ms | 17.3 | 41.0 | 37.7 | 17.5 | 95.1 | - |
| filter | ms | 41.4 | **38.8** | 139.5 | 34.1 | 72.6 | - |
| group | ms | 62.7 | 90.3 | **59.7** | 56.3 | 154.3 | - |
| group_many | ms | 134.0 | 177.7 | 139.5 | 177.5 | **172.1** | - |
| topk | ms | 38.0 | 71.5 | 43.1 | 32.0 | 98.5 | - |
| order_pk_limit | ms | 0.14 | 0.84 | 0.17 | 0.20 | 2.2 | - |
| order_pk_desc | ms | 0.13 | 0.88 | 145.4 | 0.22 | 2.2 | - |
| join2 | ms | 62.9 | **59.6** | **57.3** | 52.6 | 100.2 | - |
| join3 | ms | 179.9 | 230.3 | 1,785 | 198.2 | 299.6 | - |
| distinct | ms | 100.5 | 203.9 | 240.7 | 111.7 | 256.5 | - |
| window | ms | 65.8 | **54.6** | **61.5** | 68.2 | **60.9** | - |
| like | ms | 67.1 | **47.9** | 251.7 | 65.4 | 87.4 | - |
| exists | ms | 16.9 | **7.3** | 78.4 | 19.4 | **11.6** | - |
| read_all | ms | 31.8 | 61.8 | 60.5 | 29.8 | 69.2 | - |
| one_c1 | /s | 50,925 | 26,309 | 46,992 | 27,803 | 25,496 | - |
| one_c32 | /s | 182,952 | 74,399 | 179,394 | 124,620 | 97,494 | - |
| pk_c1 | /s | 49,873 | 22,787 | 42,253 | 25,421 | 21,237 | - |
| pk_c32 | /s | 159,847 | 56,858 | 140,927 | 113,109 | 72,259 | - |
| upd_c1 | /s | 2,802 | 2,259 | 2,523 | 596.4 | 564.4 | **619.3** |
| upd_c32 | /s | 42,987 | 27,548 | 23,099 | 12,176 | 8,433 | 9,608 |
| tx_c1 | /s | 2,282 | 1,753 | 2,188 | 560.5 | 533.6 | **572.4** |
| tx_c32 | /s | 26,299 | 12,616 | 19,766 | 9,040 | 8,537 | **9,306** |
| range_c1 | /s | 23,044 | 8,547 | error | 17,534 | 9,878 | - |
| range_c32 | /s | 60,864 | 21,862 | error | 58,183 | 26,060 | - |
| RAM peak | MiB | 91.0 | 197.0 | 1,268 | 78.0 | 249.0 | - |
| Disk | MiB | 36.0 | 105.8 | 44.0 | 36.1 | 105.5 | - |

## PG Wire, 15 scenarios, Linux (per second)

| Scenario | beta 3 | PostgreSQL | beta 3 / PostgreSQL | Range over 3 rounds | beta 2 |
|---|---:|---:|---:|---:|---:|
| select_1 | 55,770 | 44,453 | 1.25x | 1.21-1.39 | 47,816 |
| prepared_pk | 55,591 | 33,705 | 1.50x | 1.36-1.67 | 52,610 |
| concurrent_select_32c | 179,274 | 88,287 | 2.02x | 2.02-2.03 | 152,801 |
| concurrent_durable_write_32c | 42,065 | 34,560 | 1.21x | 1.20-1.31 | 24,197 |
| mixed_oltp_70_30_32c | 105,610 | 59,085 | 1.78x | 1.78-1.84 | 72,692 |
| batch_insert_100k | 353,259 | 198,587 | 1.79x | 1.78-1.92 | 283,116 |
| pipeline_d128_100k | 493,932 | 188,397 | 2.64x | 2.33-2.88 | 317,868 |
| range_scan_10k_x50 | 357.4 | 298.9 | 1.18x | 1.13-1.20 | 301.2 |
| count_sum_1m | 58.4 | 29.2 | 1.96x | 1.96-2.03 | 28.1 |
| group_by_1m_1k | 17.7 | 13.6 | 1.30x | 1.29-1.32 | **21.9** |
| join_3table_50k | 85.8 | 56.3 | 1.52x | 1.50-1.57 | **144.1** |
| order_by_topk_1m | 26.6 | 15.7 | 1.69x | 1.68-1.70 | 26.1 |
| jsonb_gin_indexed_x100 | 1,438 | 666.2 | 2.20x | 2.09-2.20 | 792.6 |
| large_stream_100k | 2,237,977 | 2,308,387 | 0.97x | 0.97-1.04 | 2,193,915 |
| conn_memory_100_idle | 4,240 | 139.7 | 30.16x | 29.98-33.78 | **4,551** |
