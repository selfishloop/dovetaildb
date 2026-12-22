# DovetailDB Embedded vs SQLite — Linux x64 (4 vCPU) (§10)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.

- **SQLite Version:** `3.45.1` | **Page Size:** `4096` | **Rounds:** `3` (alternating A/B & B/A)
- **Note:** System SQLite on this host (`3.45.1`) was benchmarked under identical WAL + `SYNCHRONOUS=FULL` durability.


# DovetailDB v0.2.0-beta.1 vs SQLite 3.45.1 — Benchmark Report (linux-x86_64)

- **Platform:** `linux-x86_64` (4 threads)
- **Suite:** `all` | **Rounds:** 3 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=1, COMPILER=gcc-13.3.0, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_COLUMN_METADATA, ENABLE_DBSTAT_VTAB, ENABLE_FTS3, ENABLE_FTS3_PARENTHESIS, ENABLE_FTS3_TOKENIZER, ENABLE_FTS4, ENABLE_FTS5, ENABLE_LOAD_EXTENSION, ENABLE_MATH_FUNCTIONS, ENABLE_PREUPDATE_HOOK, ENABLE_RTREE, ENABLE_SESSION, ENABLE_STMTVTAB, ENABLE_UNLOCK_NOTIFY, ENABLE_UPDATE_DELETE_LIMIT, HAVE_ISNAN, LIKE_DOESNT_MATCH_BLOBS, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=32768, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=127, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SCHEMA_RETRY=25, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=250000, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_PTHREADS, SECURE_DELETE, SOUNDEX, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1, USE_URI`

| Suite | Benchmark | DovetailDB (med, IQR) | SQLite (med, IQR) | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| core | 10K Prepared SQL PK Reads | 3.9 ms (3.9–5.2) | 15.3 ms (15.3–15.4) | **3.87x** | 6.9 MiB | 4.9 MiB | 1.1 MiB | 0.2 MiB | DT: sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K PK Reads (C-ABI vs C-ABI) | 5.4 ms (5.4–5.5) | 14.7 ms (14.7–14.7) | **2.71x** | 7.7 MiB | 4.8 MiB | 1.1 MiB | 0.2 MiB | DT: C-ABI sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K SQL INSERT (1 Txn, FULL) | 6.5 ms (6.5–6.7) | 6.7 ms (6.7–6.7) | **1.03x** | 8.4 MiB | 5.8 MiB | 1.1 MiB | 0.4 MiB | DT: reopen=10000 / SQ: reopen=10000 |
| core | Durable Commit 1W x 400 (FULL) | 153.1 ms (153.1–157.8) | 430.4 ms (430.4–443.7) | **2.81x** | 5.0 MiB | 4.9 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=400 (1.0tx/s) p99=1.04ms ckpt=1.5ms ok=400 / SQ: busy-to cache=65536KiB/c p99=1.39ms ckpt=1.8ms ok=400 |
| core | Durable Commit 8W x 50 (FULL) | 41.9 ms (41.9–46.6) | 787.5 ms (787.5–792.2) | **18.80x** | 5.3 MiB | 6.1 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=96 (4.2tx/s) p99=1.76ms ckpt=1.5ms ok=400 / SQ: busy-to cache=8192KiB/c p99=331.02ms ckpt=3.7ms ok=400 |
| core | Durable Commit 8W (SQ AppMutex) | 41.7 ms (41.7–43.7) | 427.2 ms (427.2–436.3) | **10.25x** | 5.2 MiB | 6.1 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=98 (4.1tx/s) p99=1.50ms ckpt=1.5ms ok=400 / SQ: app-mutex cache=8192KiB/c p99=161.13ms ckpt=2.5ms ok=400 |
| core | 3-Table Star JOIN + GROUP BY | 5.1 ms (5.1–6.8) | 25.6 ms (25.6–25.7) | **4.97x** | 15.2 MiB | 6.8 MiB | 2.1 MiB | 0.9 MiB | DT: groups=50 qty=120000 / SQ: groups=50 qty=120000 |
| core | 50K JSONB Load + @> Filter | 40.5 ms (40.5–43.2) | 42.5 ms (42.5–42.7) | **1.05x** | 20.5 MiB | 14.2 MiB | 4.1 MiB | 3.0 MiB | DT: query=4.8ms hits=10000 / SQ: query=7.8ms hits=10000 |
| core | 50K FTS Index Build + Top-20 | 109.4 ms (109.4–109.8) | 153.1 ms (153.1–156.0) | **1.40x** | 41.4 MiB | 29.5 MiB | 13.6 MiB | 10.4 MiB | DT: top20=0.45ms / SQ: top20=8.22ms |
| scale | 1M SQL INSERT (4096/txn)+ckpt | 913.6 ms (913.6–915.8) | 1277.1 ms (1277.1–1285.3) | **1.40x** | 85.5 MiB | 71.3 MiB | 87.8 MiB | 72.2 MiB | DT: WA=2.77x SA=1.12x syncs=6 / SQ: WAL+NORMAL 64MiB |
| scale | 1M SQL SELECT * (5 col, 64M) | 117.7 ms (117.7–120.4) | 229.9 ms (229.9–232.6) | **1.95x** | 69.4 MiB | 71.0 MiB | 87.8 MiB | 72.1 MiB | DT: RA=1.12x hit=0.0% OS:warm-unflushed / SQ: 5-col step OS:warm-unflushed |
| scale | 1M SQL SELECT * (5 col, 16M) | 101.1 ms (101.1–104.1) | 213.2 ms (213.2–214.9) | **2.11x** | 20.7 MiB | 21.3 MiB | 87.8 MiB | 72.1 MiB | DT: RA=1.12x hit=0.0% OS:warm-unflushed / SQ: 5-col step OS:warm-unflushed |
| scale | 1M SQL COUNT+SUM & GROUP BY | 149.2 ms (149.2–151.1) | 435.5 ms (435.5–437.3) | **2.92x** | 69.6 MiB | 116.9 MiB | 87.8 MiB | 72.1 MiB | DT: agg=76.6ms gb=72.2ms / SQ: agg=91.0ms gb=341.6ms |
| scale | 1M SQL ORDER BY DESC LIMIT 20 | 77.0 ms (77.0–77.8) | 101.5 ms (101.5–102.3) | **1.32x** | 69.5 MiB | 71.1 MiB | 87.8 MiB | 72.1 MiB | DT: ORDER BY score DESC LIMIT 20 / SQ: ORDER BY score DESC LIMIT 20 |
| scale | 1M SQL SELECT * LIMIT 10 | 0.4 ms (0.4–0.4) | 0.3 ms (0.3–0.4) | **0.81x** | 5.1 MiB | 4.7 MiB | 87.8 MiB | 72.1 MiB | DT: 100x prepared LIMIT 10 (all 5 cols) / SQ: 100x prepared LIMIT 10 (all 5 cols) |
| stress | 250K Shuffled PK (16M) + Zipf | 683.9 ms (683.9–718.0) | 2353.3 ms (2353.3–2358.6) | **3.44x** | 29.1 MiB | 23.5 MiB | 22.9 MiB | 15.6 MiB | DT: zipf20k=18.3ms sum=99346558 / SQ: zipf20k=34.2ms sum=99346558 |
| stress | Churn 100K->Upd/Del->VACUUM | 335.4 ms (335.4–347.7) | 196.2 ms (196.2–199.2) | **0.58x** | 52.3 MiB | 15.7 MiB | 5.6 MiB | 5.1 MiB | DT: vac=42.2ms disk:11.0M->5.6M / SQ: vac=42.1ms disk:5.2M->5.1M |
| stress | YCSB Mixed 8R+4W (WAL+FULL) | 37.9 ms (37.9–38.7) | 284.0 ms (284.0–292.5) | **7.49x** | 9.0 MiB | 7.9 MiB | 1.3 MiB | 1.1 MiB | DT: r_p99=0.00ms w_p99=1.72ms syncs=94 / SQ: r_p99=0.15ms w_p99=53.71ms cache=5461KiB/c |
| stress | Long Snapshot + 20K Hot Upd | 19.3 ms (19.3–20.5) | 15.7 ms (15.7–15.9) | **0.81x** | 9.1 MiB | 5.0 MiB | 0.5 MiB | 0.1 MiB | DT: held=9.1M after=9.1M / SQ: held=4.9M after=5.0M |
| stress | 2x Secondary Idx 100K + Range | 158.5 ms (158.5–160.2) | 181.3 ms (181.3–181.5) | **1.14x** | 18.4 MiB | 9.7 MiB | 6.7 MiB | 4.2 MiB | DT: range500=32.3ms hits=50500 / SQ: range500=3.5ms hits=50500 |
| stress | 100K Uncheckpointed WAL Replay | 19.2 ms (19.2–19.2) | 3.6 ms (3.6–3.6) | **0.18x** | 12.3 MiB | 9.8 MiB | 6.0 MiB | 5.2 MiB | DT: wal=6.0M recovered=100000 / SQ: wal=5.2M recovered=100000 |
| stress | 500x64KiB Overflow + VACUUM | 252.9 ms (252.9–313.5) | 531.5 ms (531.5–532.7) | **2.10x** | 53.8 MiB | 55.4 MiB | 0.4 MiB | 15.9 MiB | DT: vac=48.1ms disk:0.8M->0.4M / SQ: vac=127.1ms disk:31.6M->15.9M |
| p0 | OS Kill + Torn WAL/DWB Recovery | 1.1 ms (1.1–1.9) | 1.0 ms (1.0–1.1) | **0.89x** | 5.7 MiB | 5.0 MiB | 0.3 MiB | 0.5 MiB | DT: kill_ack=120 rec=0.7ms lost=0 torn=0 wal_tail=OK dwb=OK integrity=OK / SQ: kill_ack=120 rec=0.6ms lost=0 torn=0 wal_tail=OK integrity=OK |
| p0 | 8W Hotspot Transfer (Conflicts) | 117.4 ms (117.4–129.1) | 522.1 ms (522.1–535.5) | **4.45x** | 5.8 MiB | 6.4 MiB | 0.3 MiB | 0.0 MiB | DT: ok=480 retries=1636 p99=11.96ms syncs=307 sum=320000 / SQ: busy-retry ok=480 retries=523 p99=158.61ms sum=320000 |
| p0 | 50MiB Single Txn RB+CMT (16M) | 282.5 ms (282.5–286.0) | 717.3 ms (717.3–717.6) | **2.54x** | 22.0 MiB | 21.3 MiB | 8.4 MiB | 59.1 MiB | DT: rb=107.8ms cmt=174.8ms 50MiB/16MiB ok / SQ: rb=96.4ms cmt=618.1ms 50MiB/16MiB ok |
| p0 | FK CASCADE + UNIQUE+CHECK+TRIG | 66.3 ms (66.3–66.4) | 73.5 ms (73.5–74.9) | **1.11x** | 11.5 MiB | 5.7 MiB | 2.0 MiB | 0.8 MiB | DT: ins=35.9ms cascade=30.5ms rej=4/4 p=1k c=10k aud=20k / SQ: ins=56.2ms cascade=18.6ms rej=4/4 p=1k c=10k aud=20k |
| p1 | 300Kx50K JOIN+GB+Sort (16M) | 137.5 ms (137.5–138.5) | 584.3 ms (584.3–590.3) | **4.25x** | 30.5 MiB | 44.4 MiB | 19.3 MiB | 15.8 MiB | DT: join+gb=62.7ms sort300k=75.7ms tot=152850000 sid=1251350 / SQ: join+gb=313.4ms sort300k=270.9ms tot=152850000 sid=1251350 |
| p1 | S3-FIFO 128M Scan vs 8M Hot | 65.7 ms (65.7–66.8) | 161.6 ms (161.6–164.9) | **2.46x** | 76.2 MiB | 71.4 MiB | 140.6 MiB | 172.3 MiB | DT: hotA=7.7ms(100%) scan=43.4ms postScanA=8.2ms(100%) hotB=7.5ms(100%) / SQ: hotA=35.0ms scan=48.1ms postScanA=38.7ms hotB=35.6ms |
| p1 | Multi-Proc Lock + Kill Release | 1.7 ms (1.7–1.8) | 1.3 ms (1.3–1.3) | **0.75x** | 5.2 MiB | 5.0 MiB | 0.3 MiB | 0.1 MiB | DT: excl_lock_block=0.01ms kill_reopen+100ins=1.5ms rows=200 integrity=OK / SQ: writer_busy_block=0.00ms kill_reopen+100ins=1.3ms rows=200 integrity=OK |
| p1 | ChaCha20-Poly1305 AEAD vs Plain | 121.5 ms (121.5–122.7) | 86.8 ms (86.8–87.7) | **0.71x** | 12.9 MiB | 12.7 MiB | 3.3 MiB | 3.3 MiB | DT: load=54.2ms rd10k=15.9ms p99=0.91ms disk=3.3M / AEAD:leak=0 wrong_key=REJ tamper=REJ swap=REJ / SQ: load=29.4ms rd10k=6.4ms p99=0.76ms disk=3.3M / DT-Plaintext baseline (SQLite has no built-in AEAD) |
| p1 | GIN+FTS 15K->5K Upd->5K Del+VAC | 214.0 ms (214.0–218.0) | 435.9 ms (435.9–441.2) | **2.04x** | 20.1 MiB | 10.0 MiB | 2.2 MiB | 2.0 MiB | DT: q=3.48ms gin=666 fts=20 vac=44.8ms disk:5.8M->2.2M / SQ: q=3.13ms json=666 fts=20 vac=14.8ms disk:2.5M->2.0M |
| p1 | Steady-State AutoCkpt Open-Loop | 699.7 ms (699.7–699.7) | 699.7 ms (699.7–699.7) | **1.00x** | 21.1 MiB | 15.3 MiB | 10.8 MiB | 10.8 MiB | DT: ol_p50=0.07ms ol_p99=1.38ms max=1.8ms w=604 syncs=604 w1/w4=175/174ms / SQ: ol_p50=0.47ms ol_p99=9.49ms max=11.1ms w=604 w1/w4=175/174ms |

