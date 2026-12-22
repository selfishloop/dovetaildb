# DovetailDB v0.2.0-beta.1 vs SQLite 3.49.1 — Benchmark Report (windows-x86_64)

- **Platform:** `windows-x86_64` (4 threads)
- **Suite:** `core` | **Rounds:** 3 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=0, COMPILER=msvc-1943, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_FTS3, ENABLE_FTS4, ENABLE_FTS5, ENABLE_MATH_FUNCTIONS, ENABLE_RTREE, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=8192, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=1000, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=32766, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_W32, OMIT_AUTOINIT, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1`

| Suite | Benchmark | DovetailDB (med, IQR) | SQLite (med, IQR) | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| core | 10K Prepared SQL PK Reads | 6.6 ms (6.6–7.0) | 22.1 ms (22.1–22.2) | **3.32x** | 6.8 MiB | 4.2 MiB | 1.1 MiB | 0.2 MiB | DT: sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K PK Reads (C-ABI vs C-ABI) | 9.7 ms (9.7–9.7) | 22.1 ms (22.1–22.1) | **2.28x** | 7.0 MiB | 4.3 MiB | 1.1 MiB | 0.2 MiB | DT: C-ABI sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K SQL INSERT (1 Txn, FULL) | 10.5 ms (10.5–12.5) | 15.6 ms (15.6–31.9) | **1.48x** | 8.1 MiB | 5.2 MiB | 1.1 MiB | 0.4 MiB | DT: reopen=10000 / SQ: reopen=10000 |
| core | Durable Commit 1W x 400 (FULL) | 1237.2 ms (1237.2–1296.8) | 1253.1 ms (1253.1–1256.1) | **1.01x** | 4.0 MiB | 4.1 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=400 (1.0tx/s) p99=5.84ms ckpt=12.4ms ok=400 / SQ: busy-to cache=65536KiB/c p99=6.06ms ckpt=13.4ms ok=400 |
| core | Durable Commit 8W x 50 (FULL) | 307.1 ms (307.1–311.1) | 1690.0 ms (1690.0–1718.2) | **5.50x** | 4.3 MiB | 5.4 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=99 (4.0tx/s) p99=10.04ms ckpt=14.0ms ok=400 / SQ: busy-to cache=8192KiB/c p99=659.63ms ckpt=43.5ms ok=400 |
| core | Durable Commit 8W (SQ AppMutex) | 309.1 ms (309.1–310.4) | 1374.9 ms (1374.9–1449.5) | **4.45x** | 4.3 MiB | 5.4 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=98 (4.1tx/s) p99=9.30ms ckpt=15.6ms ok=400 / SQ: app-mutex cache=8192KiB/c p99=531.19ms ckpt=33.4ms ok=400 |
| core | 3-Table Star JOIN + GROUP BY | 5.5 ms (5.5–5.5) | 24.6 ms (24.6–24.7) | **4.48x** | 15.3 MiB | 6.0 MiB | 2.1 MiB | 0.9 MiB | DT: groups=50 qty=120000 / SQ: groups=50 qty=120000 |
| core | 50K JSONB Load + @> Filter | 65.6 ms (65.6–70.1) | 49.3 ms (49.3–50.3) | **0.75x** | 20.7 MiB | 14.0 MiB | 4.1 MiB | 3.0 MiB | DT: query=4.3ms hits=10000 / SQ: query=8.2ms hits=10000 |
| core | 50K FTS Index Build + Top-20 | 171.6 ms (171.6–173.5) | 186.7 ms (186.7–192.0) | **1.09x** | 41.2 MiB | 30.6 MiB | 13.6 MiB | 10.4 MiB | DT: top20=0.58ms / SQ: top20=7.19ms |
