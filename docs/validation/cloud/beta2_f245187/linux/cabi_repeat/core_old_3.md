# DovetailDB v0.2.0-beta.1 vs SQLite 3.45.1 — Benchmark Report (linux-x86_64)

- **Platform:** `linux-x86_64` (4 threads)
- **Suite:** `core` | **Rounds:** 3 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=1, COMPILER=gcc-13.3.0, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_COLUMN_METADATA, ENABLE_DBSTAT_VTAB, ENABLE_FTS3, ENABLE_FTS3_PARENTHESIS, ENABLE_FTS3_TOKENIZER, ENABLE_FTS4, ENABLE_FTS5, ENABLE_LOAD_EXTENSION, ENABLE_MATH_FUNCTIONS, ENABLE_PREUPDATE_HOOK, ENABLE_RTREE, ENABLE_SESSION, ENABLE_STMTVTAB, ENABLE_UNLOCK_NOTIFY, ENABLE_UPDATE_DELETE_LIMIT, HAVE_ISNAN, LIKE_DOESNT_MATCH_BLOBS, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=32768, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=127, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SCHEMA_RETRY=25, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=250000, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_PTHREADS, SECURE_DELETE, SOUNDEX, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1, USE_URI`

| Suite | Benchmark | DovetailDB (med, IQR) | SQLite (med, IQR) | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| core | 10K Prepared SQL PK Reads | 3.9 ms (3.9–4.0) | 14.6 ms (14.6–14.7) | **3.75x** | 7.0 MiB | 5.1 MiB | 1.1 MiB | 0.2 MiB | DT: sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K PK Reads (C-ABI vs C-ABI) | 5.3 ms (5.3–5.3) | 14.7 ms (14.7–14.7) | **2.74x** | 8.3 MiB | 5.2 MiB | 1.1 MiB | 0.2 MiB | DT: C-ABI sum=50231778 tb=60000 / SQ: sum=50231778 tb=60000 |
| core | 10K SQL INSERT (1 Txn, FULL) | 5.7 ms (5.7–5.8) | 6.4 ms (6.4–6.4) | **1.11x** | 8.6 MiB | 6.0 MiB | 1.1 MiB | 0.4 MiB | DT: reopen=10000 / SQ: reopen=10000 |
| core | Durable Commit 1W x 400 (FULL) | 117.2 ms (117.2–117.9) | 347.9 ms (347.9–359.2) | **2.97x** | 5.1 MiB | 5.2 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=400 (1.0tx/s) p99=0.92ms ckpt=1.2ms ok=400 / SQ: busy-to cache=65536KiB/c p99=1.03ms ckpt=1.9ms ok=400 |
| core | Durable Commit 8W x 50 (FULL) | 34.1 ms (34.1–34.1) | 576.9 ms (576.9–577.7) | **16.94x** | 5.4 MiB | 6.5 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=98 (4.1tx/s) p99=1.29ms ckpt=1.2ms ok=400 / SQ: busy-to cache=8192KiB/c p99=180.07ms ckpt=1.9ms ok=400 |
| core | Durable Commit 8W (SQ AppMutex) | 34.6 ms (34.6–35.3) | 366.4 ms (366.4–370.4) | **10.59x** | 5.3 MiB | 6.5 MiB | 0.3 MiB | 0.0 MiB | DT: syncs=97 (4.1tx/s) p99=1.24ms ckpt=1.2ms ok=400 / SQ: app-mutex cache=8192KiB/c p99=147.05ms ckpt=1.8ms ok=400 |
| core | 3-Table Star JOIN + GROUP BY | 5.1 ms (5.1–5.1) | 24.7 ms (24.7–24.8) | **4.89x** | 15.3 MiB | 7.0 MiB | 2.1 MiB | 0.9 MiB | DT: groups=50 qty=120000 / SQ: groups=50 qty=120000 |
| core | 50K JSONB Load + @> Filter | 37.2 ms (37.2–37.2) | 41.6 ms (41.6–41.8) | **1.12x** | 20.7 MiB | 14.4 MiB | 4.1 MiB | 3.0 MiB | DT: query=4.2ms hits=10000 / SQ: query=8.2ms hits=10000 |
| core | 50K FTS Index Build + Top-20 | 101.8 ms (101.8–102.6) | 149.5 ms (149.5–151.2) | **1.47x** | 41.7 MiB | 29.7 MiB | 13.6 MiB | 10.4 MiB | DT: top20=0.42ms / SQ: top20=7.98ms |
