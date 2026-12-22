# DovetailDB v0.2.0-beta.1 vs SQLite 3.45.1 — Benchmark Report (linux-x86_64)

- **Platform:** `linux-x86_64` (4 threads)
- **Suite:** `core` | **Rounds:** 3 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=1, COMPILER=gcc-13.3.0, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_COLUMN_METADATA, ENABLE_DBSTAT_VTAB, ENABLE_FTS3, ENABLE_FTS3_PARENTHESIS, ENABLE_FTS3_TOKENIZER, ENABLE_FTS4, ENABLE_FTS5, ENABLE_LOAD_EXTENSION, ENABLE_MATH_FUNCTIONS, ENABLE_PREUPDATE_HOOK, ENABLE_RTREE, ENABLE_SESSION, ENABLE_STMTVTAB, ENABLE_UNLOCK_NOTIFY, ENABLE_UPDATE_DELETE_LIMIT, HAVE_ISNAN, LIKE_DOESNT_MATCH_BLOBS, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=32768, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=127, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SCHEMA_RETRY=25, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=250000, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_PTHREADS, SECURE_DELETE, SOUNDEX, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1, USE_URI`

| Suite | Benchmark | DovetailDB (med, IQR) | SQLite (med, IQR) | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| core | 10K Prepared SQL PK Reads | 3.9 ms (3.9–4.1) | 15.4 ms (15.4–15.4) | **3.97x** | 7.2 MiB | 5.0 MiB | 1.1 MiB | 0.2 MiB | DT: sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K PK Reads (C-ABI vs C-ABI) | 5.4 ms (5.4–5.4) | 14.7 ms (14.7–14.7) | **2.74x** | 8.3 MiB | 5.2 MiB | 1.1 MiB | 0.2 MiB | DT: C-ABI sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K SQL INSERT (1 Txn, FULL) | 7.3 ms (7.3–7.3) | 7.2 ms (7.2–7.3) | **1.00x** | 8.6 MiB | 6.0 MiB | 1.1 MiB | 0.4 MiB | DT: reopen=10000 / SQ: reopen=10000 |
| core | Durable Commit 1W x 400 (FULL) | 179.7 ms (179.7–192.0) | 540.1 ms (540.1–564.0) | **3.01x** | 5.3 MiB | 5.1 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=400 (1.0tx/s) p99=1.41ms ckpt=1.8ms ok=400 / SQ: busy-to cache=65536KiB/c p99=1.95ms ckpt=2.3ms ok=400 |
| core | Durable Commit 8W x 50 (FULL) | 53.8 ms (53.8–53.9) | 799.8 ms (799.8–810.0) | **14.87x** | 5.5 MiB | 6.3 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=95 (4.2tx/s) p99=2.13ms ckpt=2.0ms ok=400 / SQ: busy-to cache=8192KiB/c p99=331.77ms ckpt=4.4ms ok=400 |
| core | Durable Commit 8W (SQ AppMutex) | 48.3 ms (48.3–51.9) | 574.8 ms (574.8–596.3) | **11.90x** | 5.5 MiB | 6.4 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=98 (4.1tx/s) p99=2.44ms ckpt=1.6ms ok=400 / SQ: app-mutex cache=8192KiB/c p99=209.36ms ckpt=4.1ms ok=400 |
| core | 3-Table Star JOIN + GROUP BY | 5.7 ms (5.7–7.1) | 25.5 ms (25.5–26.1) | **4.46x** | 15.4 MiB | 7.1 MiB | 2.1 MiB | 0.9 MiB | DT: groups=50 qty=120000 / SQ: groups=50 qty=120000 |
| core | 50K JSONB Load + @> Filter | 40.3 ms (40.3–41.7) | 42.7 ms (42.7–42.9) | **1.06x** | 20.9 MiB | 14.5 MiB | 4.1 MiB | 3.0 MiB | DT: query=4.2ms hits=10000 / SQ: query=8.0ms hits=10000 |
| core | 50K FTS Index Build + Top-20 | 110.8 ms (110.8–119.6) | 157.4 ms (157.4–164.0) | **1.42x** | 41.6 MiB | 29.6 MiB | 13.6 MiB | 10.4 MiB | DT: top20=0.42ms / SQ: top20=8.16ms |
