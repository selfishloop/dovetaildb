# DovetailDB v0.2.0-beta.1 vs SQLite 3.49.1 — Benchmark Report (windows-x86_64)

- **Platform:** `windows-x86_64` (4 threads)
- **Suite:** `core` | **Rounds:** 3 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=0, COMPILER=msvc-1943, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_FTS3, ENABLE_FTS4, ENABLE_FTS5, ENABLE_MATH_FUNCTIONS, ENABLE_RTREE, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=8192, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=1000, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=32766, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_W32, OMIT_AUTOINIT, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1`

| Suite | Benchmark | DovetailDB (med, IQR) | SQLite (med, IQR) | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| core | 10K Prepared SQL PK Reads | 6.6 ms (6.6–6.8) | 21.7 ms (21.7–22.0) | **3.27x** | 6.8 MiB | 4.2 MiB | 1.1 MiB | 0.2 MiB | DT: sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K PK Reads (C-ABI vs C-ABI) | 9.1 ms (9.1–9.2) | 21.7 ms (21.7–22.1) | **2.38x** | 7.1 MiB | 4.3 MiB | 1.1 MiB | 0.2 MiB | DT: C-ABI sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K SQL INSERT (1 Txn, FULL) | 11.4 ms (11.4–11.8) | 20.5 ms (20.5–21.2) | **1.81x** | 8.1 MiB | 5.2 MiB | 1.1 MiB | 0.4 MiB | DT: reopen=10000 / SQ: reopen=10000 |
| core | Durable Commit 1W x 400 (FULL) | 1398.1 ms (1398.1–1482.6) | 1450.6 ms (1450.6–1510.9) | **1.04x** | 4.0 MiB | 4.1 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=400 (1.0tx/s) p99=7.32ms ckpt=14.3ms ok=400 / SQ: busy-to cache=65536KiB/c p99=7.13ms ckpt=13.2ms ok=400 |
| core | Durable Commit 8W x 50 (FULL) | 335.6 ms (335.6–346.7) | 1733.2 ms (1733.2–1962.6) | **5.16x** | 4.3 MiB | 5.4 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=98 (4.1tx/s) p99=9.90ms ckpt=13.8ms ok=400 / SQ: busy-to cache=8192KiB/c p99=638.48ms ckpt=36.9ms ok=400 |
| core | Durable Commit 8W (SQ AppMutex) | 351.4 ms (351.4–401.8) | 1535.2 ms (1535.2–1614.4) | **4.37x** | 4.3 MiB | 5.4 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=98 (4.1tx/s) p99=9.87ms ckpt=13.3ms ok=400 / SQ: app-mutex cache=8192KiB/c p99=559.69ms ckpt=42.9ms ok=400 |
| core | 3-Table Star JOIN + GROUP BY | 5.6 ms (5.6–5.6) | 24.7 ms (24.7–24.7) | **4.43x** | 15.4 MiB | 6.0 MiB | 2.1 MiB | 0.9 MiB | DT: groups=50 qty=120000 / SQ: groups=50 qty=120000 |
| core | 50K JSONB Load + @> Filter | 60.1 ms (60.1–60.3) | 49.2 ms (49.2–57.8) | **0.82x** | 20.7 MiB | 14.0 MiB | 4.1 MiB | 3.0 MiB | DT: query=4.1ms hits=10000 / SQ: query=8.1ms hits=10000 |
| core | 50K FTS Index Build + Top-20 | 168.0 ms (168.0–189.4) | 192.5 ms (192.5–198.9) | **1.15x** | 41.0 MiB | 30.5 MiB | 13.6 MiB | 10.4 MiB | DT: top20=0.55ms / SQ: top20=7.34ms |
