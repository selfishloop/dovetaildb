# DovetailDB v0.2.0-beta.1 vs SQLite 3.49.1 — Benchmark Report (windows-x86_64)

- **Platform:** `windows-x86_64` (4 threads)
- **Suite:** `core` | **Rounds:** 3 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=0, COMPILER=msvc-1943, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_FTS3, ENABLE_FTS4, ENABLE_FTS5, ENABLE_MATH_FUNCTIONS, ENABLE_RTREE, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=8192, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=1000, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=32766, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_W32, OMIT_AUTOINIT, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1`

| Suite | Benchmark | DovetailDB (med, IQR) | SQLite (med, IQR) | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| core | 10K Prepared SQL PK Reads | 6.5 ms (6.5–6.5) | 22.2 ms (22.2–22.2) | **3.40x** | 6.7 MiB | 4.2 MiB | 1.1 MiB | 0.2 MiB | DT: sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K PK Reads (C-ABI vs C-ABI) | 8.9 ms (8.9–8.9) | 22.2 ms (22.2–22.3) | **2.49x** | 7.0 MiB | 4.2 MiB | 1.1 MiB | 0.2 MiB | DT: C-ABI sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K SQL INSERT (1 Txn, FULL) | 9.8 ms (9.8–10.5) | 14.6 ms (14.6–21.1) | **1.50x** | 8.0 MiB | 5.2 MiB | 1.1 MiB | 0.4 MiB | DT: reopen=10000 / SQ: reopen=10000 |
| core | Durable Commit 1W x 400 (FULL) | 1222.5 ms (1222.5–1230.7) | 1232.5 ms (1232.5–1238.8) | **1.01x** | 3.9 MiB | 4.1 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=400 (1.0tx/s) p99=6.10ms ckpt=13.6ms ok=400 / SQ: busy-to cache=65536KiB/c p99=6.48ms ckpt=11.4ms ok=400 |
| core | Durable Commit 8W x 50 (FULL) | 297.6 ms (297.6–350.1) | 1616.0 ms (1616.0–1701.5) | **5.43x** | 4.2 MiB | 5.4 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=99 (4.0tx/s) p99=7.99ms ckpt=12.4ms ok=400 / SQ: busy-to cache=8192KiB/c p99=583.39ms ckpt=34.4ms ok=400 |
| core | Durable Commit 8W (SQ AppMutex) | 321.7 ms (321.7–333.1) | 1340.9 ms (1340.9–1514.4) | **4.17x** | 4.2 MiB | 5.4 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=99 (4.0tx/s) p99=9.01ms ckpt=13.2ms ok=400 / SQ: app-mutex cache=8192KiB/c p99=635.10ms ckpt=35.9ms ok=400 |
| core | 3-Table Star JOIN + GROUP BY | 5.0 ms (5.0–5.3) | 24.7 ms (24.7–24.7) | **4.96x** | 15.2 MiB | 6.0 MiB | 2.1 MiB | 0.9 MiB | DT: groups=50 qty=120000 / SQ: groups=50 qty=120000 |
| core | 50K JSONB Load + @> Filter | 57.4 ms (57.4–59.6) | 49.3 ms (49.3–50.2) | **0.86x** | 20.6 MiB | 14.0 MiB | 4.1 MiB | 3.0 MiB | DT: query=3.9ms hits=10000 / SQ: query=8.1ms hits=10000 |
| core | 50K FTS Index Build + Top-20 | 165.3 ms (165.3–175.3) | 220.0 ms (220.0–244.9) | **1.33x** | 41.1 MiB | 30.6 MiB | 13.6 MiB | 10.4 MiB | DT: top20=0.54ms / SQ: top20=7.51ms |
