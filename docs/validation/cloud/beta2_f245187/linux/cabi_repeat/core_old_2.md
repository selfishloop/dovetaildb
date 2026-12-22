# DovetailDB v0.2.0-beta.1 vs SQLite 3.45.1 — Benchmark Report (linux-x86_64)

- **Platform:** `linux-x86_64` (4 threads)
- **Suite:** `core` | **Rounds:** 3 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=1, COMPILER=gcc-13.3.0, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_COLUMN_METADATA, ENABLE_DBSTAT_VTAB, ENABLE_FTS3, ENABLE_FTS3_PARENTHESIS, ENABLE_FTS3_TOKENIZER, ENABLE_FTS4, ENABLE_FTS5, ENABLE_LOAD_EXTENSION, ENABLE_MATH_FUNCTIONS, ENABLE_PREUPDATE_HOOK, ENABLE_RTREE, ENABLE_SESSION, ENABLE_STMTVTAB, ENABLE_UNLOCK_NOTIFY, ENABLE_UPDATE_DELETE_LIMIT, HAVE_ISNAN, LIKE_DOESNT_MATCH_BLOBS, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=32768, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=127, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SCHEMA_RETRY=25, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=250000, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_PTHREADS, SECURE_DELETE, SOUNDEX, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1, USE_URI`

| Suite | Benchmark | DovetailDB (med, IQR) | SQLite (med, IQR) | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| core | 10K Prepared SQL PK Reads | 3.9 ms (3.9–3.9) | 14.7 ms (14.7–14.8) | **3.80x** | 7.1 MiB | 5.1 MiB | 1.1 MiB | 0.2 MiB | DT: sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K PK Reads (C-ABI vs C-ABI) | 5.4 ms (5.4–5.4) | 14.7 ms (14.7–14.8) | **2.73x** | 8.3 MiB | 5.1 MiB | 1.1 MiB | 0.2 MiB | DT: C-ABI sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K SQL INSERT (1 Txn, FULL) | 5.8 ms (5.8–5.8) | 6.5 ms (6.5–6.6) | **1.12x** | 8.5 MiB | 6.1 MiB | 1.1 MiB | 0.4 MiB | DT: reopen=10000 / SQ: reopen=10000 |
| core | Durable Commit 1W x 400 (FULL) | 121.3 ms (121.3–123.9) | 355.7 ms (355.7–376.5) | **2.93x** | 5.2 MiB | 5.2 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=400 (1.0tx/s) p99=1.05ms ckpt=1.3ms ok=400 / SQ: busy-to cache=65536KiB/c p99=1.07ms ckpt=1.7ms ok=400 |
| core | Durable Commit 8W x 50 (FULL) | 36.3 ms (36.3–36.8) | 572.5 ms (572.5–575.6) | **15.76x** | 5.4 MiB | 6.4 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=99 (4.0tx/s) p99=1.43ms ckpt=1.4ms ok=400 / SQ: busy-to cache=8192KiB/c p99=180.00ms ckpt=3.3ms ok=400 |
| core | Durable Commit 8W (SQ AppMutex) | 36.2 ms (36.2–46.8) | 376.3 ms (376.3–376.9) | **10.40x** | 5.4 MiB | 6.4 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=99 (4.0tx/s) p99=1.39ms ckpt=1.4ms ok=400 / SQ: app-mutex cache=8192KiB/c p99=138.38ms ckpt=1.9ms ok=400 |
| core | 3-Table Star JOIN + GROUP BY | 5.1 ms (5.1–5.2) | 25.0 ms (25.0–25.5) | **4.87x** | 15.4 MiB | 7.1 MiB | 2.1 MiB | 0.9 MiB | DT: groups=50 qty=120000 / SQ: groups=50 qty=120000 |
| core | 50K JSONB Load + @> Filter | 38.5 ms (38.5–38.7) | 42.3 ms (42.3–42.3) | **1.10x** | 20.9 MiB | 14.4 MiB | 4.1 MiB | 3.0 MiB | DT: query=4.2ms hits=10000 / SQ: query=7.6ms hits=10000 |
| core | 50K FTS Index Build + Top-20 | 107.2 ms (107.2–109.1) | 152.4 ms (152.4–152.8) | **1.42x** | 41.5 MiB | 29.7 MiB | 13.6 MiB | 10.4 MiB | DT: top20=0.40ms / SQ: top20=8.19ms |
