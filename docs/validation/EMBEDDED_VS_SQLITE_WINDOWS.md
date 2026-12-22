# DovetailDB Embedded vs SQLite — Windows x64 (4 vCPU) (§10)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.

- **SQLite Version:** `3.49.1` | **Page Size:** `4096` | **Rounds:** `3` (alternating A/B & B/A)
- **Note:** System SQLite on this host (`3.49.1`) was benchmarked under identical WAL + `SYNCHRONOUS=FULL` durability.


# DovetailDB v0.2.0-beta.1 vs SQLite 3.49.1 — Benchmark Report (windows-x86_64)

- **Platform:** `windows-x86_64` (4 threads)
- **Suite:** `all` | **Rounds:** 3 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=0, COMPILER=msvc-1943, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_FTS3, ENABLE_FTS4, ENABLE_FTS5, ENABLE_MATH_FUNCTIONS, ENABLE_RTREE, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=8192, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=1000, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=32766, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_W32, OMIT_AUTOINIT, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1`

| Suite | Benchmark | DovetailDB (med, IQR) | SQLite (med, IQR) | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| core | 10K Prepared SQL PK Reads | 6.6 ms (6.6–6.8) | 23.0 ms (23.0–23.1) | **3.47x** | 6.8 MiB | 4.3 MiB | 1.1 MiB | 0.2 MiB | DT: sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K PK Reads (C-ABI vs C-ABI) | 8.7 ms (8.7–8.9) | 22.8 ms (22.8–22.8) | **2.60x** | 7.1 MiB | 4.3 MiB | 1.1 MiB | 0.2 MiB | DT: C-ABI sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K SQL INSERT (1 Txn, FULL) | 8.5 ms (8.5–8.6) | 8.0 ms (8.0–9.1) | **0.95x** | 8.1 MiB | 5.3 MiB | 1.1 MiB | 0.4 MiB | DT: reopen=10000 / SQ: reopen=10000 |
| core | Durable Commit 1W x 400 (FULL) | 746.5 ms (746.5–766.6) | 758.1 ms (758.1–759.7) | **1.02x** | 4.0 MiB | 4.2 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=400 (1.0tx/s) p99=3.47ms ckpt=8.1ms ok=400 / SQ: busy-to cache=65536KiB/c p99=3.89ms ckpt=6.8ms ok=400 |
| core | Durable Commit 8W x 50 (FULL) | 204.4 ms (204.4–218.2) | 990.5 ms (990.5–1003.2) | **4.85x** | 4.3 MiB | 5.5 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=100 (4.0tx/s) p99=7.37ms ckpt=9.1ms ok=400 / SQ: busy-to cache=8192KiB/c p99=448.50ms ckpt=39.2ms ok=400 |
| core | Durable Commit 8W (SQ AppMutex) | 187.9 ms (187.9–195.2) | 835.9 ms (835.9–944.9) | **4.45x** | 4.3 MiB | 5.5 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=99 (4.0tx/s) p99=6.31ms ckpt=6.8ms ok=400 / SQ: app-mutex cache=8192KiB/c p99=354.76ms ckpt=35.9ms ok=400 |
| core | 3-Table Star JOIN + GROUP BY | 5.0 ms (5.0–5.3) | 24.4 ms (24.4–24.7) | **4.84x** | 15.4 MiB | 6.1 MiB | 2.1 MiB | 0.9 MiB | DT: groups=50 qty=120000 / SQ: groups=50 qty=120000 |
| core | 50K JSONB Load + @> Filter | 55.7 ms (55.7–57.0) | 49.7 ms (49.7–63.7) | **0.89x** | 20.8 MiB | 14.1 MiB | 4.1 MiB | 3.0 MiB | DT: query=4.0ms hits=10000 / SQ: query=7.7ms hits=10000 |
| core | 50K FTS Index Build + Top-20 | 138.0 ms (138.0–144.5) | 167.4 ms (167.4–172.5) | **1.21x** | 41.0 MiB | 30.6 MiB | 13.6 MiB | 10.4 MiB | DT: top20=0.65ms / SQ: top20=6.53ms |
| scale | 1M SQL INSERT (4096/txn)+ckpt | 1726.1 ms (1726.1–1826.4) | 1971.5 ms (1971.5–2065.1) | **1.14x** | 85.2 MiB | 75.2 MiB | 87.8 MiB | 72.2 MiB | DT: WA=2.77x SA=1.12x syncs=6 / SQ: WAL+NORMAL 64MiB |
| scale | 1M SQL SELECT * (5 col, 64M) | 145.6 ms (145.6–147.0) | 277.2 ms (277.2–282.3) | **1.90x** | 68.5 MiB | 74.9 MiB | 87.8 MiB | 72.1 MiB | DT: RA=1.12x hit=0.0% OS:warm-unflushed / SQ: 5-col step OS:warm-unflushed |
| scale | 1M SQL SELECT * (5 col, 16M) | 125.6 ms (125.6–128.1) | 259.0 ms (259.0–264.0) | **2.06x** | 19.8 MiB | 21.8 MiB | 87.8 MiB | 72.1 MiB | DT: RA=1.12x hit=0.0% OS:warm-unflushed / SQ: 5-col step OS:warm-unflushed |
| scale | 1M SQL COUNT+SUM & GROUP BY | 196.2 ms (196.2–196.8) | 611.8 ms (611.8–623.5) | **3.12x** | 68.7 MiB | 120.8 MiB | 87.8 MiB | 72.1 MiB | DT: agg=106.6ms gb=89.7ms / SQ: agg=143.4ms gb=468.3ms |
| scale | 1M SQL ORDER BY DESC LIMIT 20 | 106.5 ms (106.5–106.5) | 152.4 ms (152.4–152.7) | **1.43x** | 68.6 MiB | 74.9 MiB | 87.8 MiB | 72.1 MiB | DT: ORDER BY score DESC LIMIT 20 / SQ: ORDER BY score DESC LIMIT 20 |
| scale | 1M SQL SELECT * LIMIT 10 | 0.6 ms (0.6–0.7) | 0.5 ms (0.5–0.7) | **0.91x** | 3.9 MiB | 4.0 MiB | 87.8 MiB | 72.1 MiB | DT: 100x prepared LIMIT 10 (all 5 cols) / SQ: 100x prepared LIMIT 10 (all 5 cols) |
| stress | 250K Shuffled PK (16M) + Zipf | 921.9 ms (921.9–955.6) | 3779.4 ms (3779.4–3918.8) | **4.10x** | 28.5 MiB | 24.3 MiB | 22.9 MiB | 15.6 MiB | DT: zipf20k=28.8ms sum=99346558 / SQ: zipf20k=49.8ms sum=99346558 |
| stress | Churn 100K->Upd/Del->VACUUM | 434.3 ms (434.3–451.4) | 259.9 ms (259.9–270.3) | **0.60x** | 50.8 MiB | 16.1 MiB | 5.6 MiB | 5.1 MiB | DT: vac=83.9ms disk:11.0M->5.6M / SQ: vac=55.5ms disk:5.2M->5.1M |
| stress | YCSB Mixed 8R+4W (WAL+FULL) | 189.9 ms (189.9–191.4) | 431.0 ms (431.0–520.9) | **2.27x** | 8.4 MiB | 7.8 MiB | 1.3 MiB | 1.1 MiB | DT: r_p99=0.00ms w_p99=6.00ms syncs=101 / SQ: r_p99=0.02ms w_p99=113.22ms cache=5461KiB/c |
| stress | Long Snapshot + 20K Hot Upd | 25.5 ms (25.5–26.5) | 22.6 ms (22.6–26.7) | **0.89x** | 8.9 MiB | 4.3 MiB | 0.5 MiB | 0.1 MiB | DT: held=8.8M after=6.1M / SQ: held=4.3M after=4.3M |
| stress | 2x Secondary Idx 100K + Range | 215.4 ms (215.4–216.4) | 223.5 ms (223.5–224.6) | **1.04x** | 18.7 MiB | 9.1 MiB | 6.7 MiB | 4.2 MiB | DT: range500=35.4ms hits=50500 / SQ: range500=3.8ms hits=50500 |
| stress | 100K Uncheckpointed WAL Replay | 30.4 ms (30.4–31.8) | 15.4 ms (15.4–15.5) | **0.51x** | 11.9 MiB | 10.6 MiB | 6.0 MiB | 5.2 MiB | DT: wal=6.0M recovered=100000 / SQ: wal=5.2M recovered=100000 |
| stress | 500x64KiB Overflow + VACUUM | 397.7 ms (397.7–419.9) | 763.5 ms (763.5–767.2) | **1.92x** | 52.7 MiB | 58.8 MiB | 0.4 MiB | 15.9 MiB | DT: vac=70.9ms disk:0.8M->0.4M / SQ: vac=198.5ms disk:31.6M->15.9M |
| p0 | OS Kill + Torn WAL/DWB Recovery | 10.1 ms (10.1–13.3) | 13.1 ms (13.1–14.0) | **1.29x** | 5.4 MiB | 5.1 MiB | 0.3 MiB | 0.5 MiB | DT: kill_ack=120 rec=2.0ms lost=0 torn=0 wal_tail=OK dwb=OK integrity=OK / SQ: kill_ack=120 rec=6.5ms lost=0 torn=0 wal_tail=OK integrity=OK |
| p0 | 8W Hotspot Transfer (Conflicts) | 670.6 ms (670.6–850.0) | 1022.1 ms (1022.1–1075.2) | **1.52x** | 4.6 MiB | 5.4 MiB | 0.3 MiB | 0.0 MiB | DT: ok=480 retries=3857 p99=68.01ms syncs=305 sum=320000 / SQ: busy-retry ok=480 retries=72 p99=253.31ms sum=320000 |
| p0 | 50MiB Single Txn RB+CMT (16M) | 346.3 ms (346.3–346.8) | 1342.4 ms (1342.4–1350.6) | **3.88x** | 21.6 MiB | 22.3 MiB | 8.4 MiB | 59.1 MiB | DT: rb=116.9ms cmt=229.9ms 50MiB/16MiB ok / SQ: rb=142.0ms cmt=1208.6ms 50MiB/16MiB ok |
| p0 | FK CASCADE + UNIQUE+CHECK+TRIG | 100.4 ms (100.4–101.1) | 88.8 ms (88.8–90.8) | **0.88x** | 10.6 MiB | 5.2 MiB | 2.0 MiB | 0.8 MiB | DT: ins=58.4ms cascade=42.6ms rej=4/4 p=1k c=10k aud=20k / SQ: ins=64.5ms cascade=26.2ms rej=4/4 p=1k c=10k aud=20k |
| p1 | 300Kx50K JOIN+GB+Sort (16M) | 160.0 ms (160.0–162.6) | 557.2 ms (557.2–562.0) | **3.48x** | 27.5 MiB | 35.6 MiB | 19.3 MiB | 15.8 MiB | DT: join+gb=71.2ms sort300k=88.8ms tot=152850000 sid=1251350 / SQ: join+gb=269.1ms sort300k=283.9ms tot=152850000 sid=1251350 |
| p1 | S3-FIFO 128M Scan vs 8M Hot | 100.1 ms (100.1–101.0) | 327.0 ms (327.0–328.9) | **3.27x** | 77.4 MiB | 75.5 MiB | 140.6 MiB | 172.3 MiB | DT: hotA=10.1ms(100%) scan=69.4ms postScanA=11.0ms(100%) hotB=9.6ms(100%) / SQ: hotA=64.2ms scan=122.2ms postScanA=78.3ms hotB=64.2ms |
| p1 | Multi-Proc Lock + Kill Release | 10.6 ms (10.6–11.2) | 4.4 ms (4.4–4.6) | **0.41x** | 4.2 MiB | 4.4 MiB | 0.3 MiB | 0.1 MiB | DT: excl_lock_block=0.14ms kill_reopen+100ins=10.5ms rows=200 integrity=OK / SQ: writer_busy_block=0.01ms kill_reopen+100ins=4.6ms rows=200 integrity=OK |
| p1 | ChaCha20-Poly1305 AEAD vs Plain | 356.7 ms (356.7–416.8) | 289.2 ms (289.2–302.8) | **0.81x** | 12.2 MiB | 12.3 MiB | 3.3 MiB | 3.3 MiB | DT: load=76.3ms rd10k=19.7ms p99=4.69ms disk=3.3M / AEAD:leak=0 wrong_key=REJ tamper=REJ swap=REJ / SQ: load=49.6ms rd10k=9.4ms p99=4.80ms disk=3.3M / DT-Plaintext baseline (SQLite has no built-in AEAD) |
| p1 | GIN+FTS 15K->5K Upd->5K Del+VAC | 322.9 ms (322.9–328.7) | 419.8 ms (419.8–427.3) | **1.30x** | 19.4 MiB | 10.3 MiB | 2.2 MiB | 2.0 MiB | DT: q=5.96ms gin=666 fts=20 vac=89.8ms disk:5.8M->2.2M / SQ: q=3.36ms json=666 fts=20 vac=24.4ms disk:2.5M->2.0M |
| p1 | Steady-State AutoCkpt Open-Loop | 1359.1 ms (1359.1–10000.0) | 1340.9 ms (1340.9–1528.3) | **0.99x** | 20.3 MiB | 15.4 MiB | 10.8 MiB | 10.8 MiB | DT: ol_p50=9038.42ms ol_p99=9298.90ms max=9302.1ms w=604 syncs=604 w1/w4=5312/307ms / SQ: ol_p50=318.06ms ol_p99=640.29ms max=643.0ms w=604 w1/w4=335/340ms |

