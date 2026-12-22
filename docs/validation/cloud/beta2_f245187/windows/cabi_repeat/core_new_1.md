# DovetailDB v0.2.0-beta.1 vs SQLite 3.49.1 — Benchmark Report (windows-x86_64)

- **Platform:** `windows-x86_64` (4 threads)
- **Suite:** `core` | **Rounds:** 3 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=0, COMPILER=msvc-1943, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_FTS3, ENABLE_FTS4, ENABLE_FTS5, ENABLE_MATH_FUNCTIONS, ENABLE_RTREE, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=8192, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=1000, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=32766, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_W32, OMIT_AUTOINIT, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1`

| Suite | Benchmark | DovetailDB (med, IQR) | SQLite (med, IQR) | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| core | 10K Prepared SQL PK Reads | 6.9 ms (6.9–6.9) | 22.2 ms (22.2–22.4) | **3.23x** | 6.8 MiB | 4.2 MiB | 1.1 MiB | 0.2 MiB | DT: sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K PK Reads (C-ABI vs C-ABI) | 9.7 ms (9.7–9.9) | 22.5 ms (22.5–25.1) | **2.32x** | 7.0 MiB | 4.3 MiB | 1.1 MiB | 0.2 MiB | DT: C-ABI sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K SQL INSERT (1 Txn, FULL) | 9.7 ms (9.7–12.9) | 16.4 ms (16.4–17.2) | **1.69x** | 8.1 MiB | 5.2 MiB | 1.1 MiB | 0.4 MiB | DT: reopen=10000 / SQ: reopen=10000 |
| core | Durable Commit 1W x 400 (FULL) | 1226.1 ms (1226.1–1248.9) | 1340.4 ms (1340.4–1368.3) | **1.09x** | 4.0 MiB | 4.1 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=400 (1.0tx/s) p99=5.15ms ckpt=14.1ms ok=400 / SQ: busy-to cache=65536KiB/c p99=6.99ms ckpt=11.3ms ok=400 |
| core | Durable Commit 8W x 50 (FULL) | 312.6 ms (312.6–344.3) | 1608.3 ms (1608.3–1694.1) | **5.15x** | 4.3 MiB | 5.4 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=97 (4.1tx/s) p99=22.96ms ckpt=20.1ms ok=400 / SQ: busy-to cache=8192KiB/c p99=654.11ms ckpt=42.2ms ok=400 |
| core | Durable Commit 8W (SQ AppMutex) | 309.0 ms (309.0–402.7) | 1307.2 ms (1307.2–1388.8) | **4.23x** | 4.3 MiB | 5.4 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=99 (4.0tx/s) p99=8.47ms ckpt=14.5ms ok=400 / SQ: app-mutex cache=8192KiB/c p99=513.30ms ckpt=40.7ms ok=400 |
| core | 3-Table Star JOIN + GROUP BY | 5.2 ms (5.2–5.3) | 24.7 ms (24.7–24.8) | **4.72x** | 15.4 MiB | 6.0 MiB | 2.1 MiB | 0.9 MiB | DT: groups=50 qty=120000 / SQ: groups=50 qty=120000 |
| core | 50K JSONB Load + @> Filter | 65.3 ms (65.3–65.6) | 49.8 ms (49.8–50.5) | **0.76x** | 20.7 MiB | 14.0 MiB | 4.1 MiB | 3.0 MiB | DT: query=4.3ms hits=10000 / SQ: query=8.1ms hits=10000 |
| core | 50K FTS Index Build + Top-20 | 169.3 ms (169.3–174.6) | 184.8 ms (184.8–224.7) | **1.09x** | 41.2 MiB | 30.6 MiB | 13.6 MiB | 10.4 MiB | DT: top20=0.58ms / SQ: top20=7.40ms |
