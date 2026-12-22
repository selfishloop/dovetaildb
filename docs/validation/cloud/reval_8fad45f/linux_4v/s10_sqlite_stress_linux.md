# DovetailDB v0.2.0-beta.1 vs SQLite 3.45.1 — Benchmark Report (linux-x86_64)

- **Platform:** `linux-x86_64` (4 threads)
- **Suite:** `stress` | **Rounds:** 1 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=1, COMPILER=gcc-13.3.0, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_COLUMN_METADATA, ENABLE_DBSTAT_VTAB, ENABLE_FTS3, ENABLE_FTS3_PARENTHESIS, ENABLE_FTS3_TOKENIZER, ENABLE_FTS4, ENABLE_FTS5, ENABLE_LOAD_EXTENSION, ENABLE_MATH_FUNCTIONS, ENABLE_PREUPDATE_HOOK, ENABLE_RTREE, ENABLE_SESSION, ENABLE_STMTVTAB, ENABLE_UNLOCK_NOTIFY, ENABLE_UPDATE_DELETE_LIMIT, HAVE_ISNAN, LIKE_DOESNT_MATCH_BLOBS, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=32768, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=127, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SCHEMA_RETRY=25, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=250000, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_PTHREADS, SECURE_DELETE, SOUNDEX, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1, USE_URI`

| Suite | Benchmark | DovetailDB | SQLite | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| stress | 250K Shuffled PK (16M) + Zipf | 723.5 ms | 2571.5 ms | **3.55x** | 29.6 MiB | 23.8 MiB | 22.9 MiB | 15.6 MiB | DT: zipf20k=20.3ms sum=99346558 / SQ: zipf20k=35.2ms sum=99346558 |
| stress | Churn 100K->Upd/Del->VACUUM | 305.1 ms | 218.6 ms | **0.72x** | 37.5 MiB | 15.8 MiB | 5.6 MiB | 5.1 MiB | DT: vac=47.3ms disk:11.0M->5.6M / SQ: vac=48.5ms disk:5.2M->5.1M |
| stress | YCSB Mixed 8R+4W (WAL+FULL) | 64.9 ms | 422.1 ms | **6.50x** | 9.1 MiB | 8.3 MiB | 1.3 MiB | 1.1 MiB | DT: r_p99=0.00ms w_p99=3.12ms syncs=89 / SQ: r_p99=0.18ms w_p99=103.97ms cache=5461KiB/c |
| stress | Long Snapshot + 20K Hot Upd | 23.6 ms | 18.3 ms | **0.78x** | 9.5 MiB | 5.0 MiB | 0.5 MiB | 0.1 MiB | DT: held=9.4M after=9.5M / SQ: held=5.0M after=5.0M |
| stress | 2x Secondary Idx 100K + Range | 197.8 ms | 198.9 ms | **1.01x** | 17.7 MiB | 10.0 MiB | 6.8 MiB | 4.2 MiB | DT: range500=1.6ms hits=50500 / SQ: range500=3.7ms hits=50500 |
| stress | 100K Uncheckpointed WAL Replay | 21.3 ms | 3.7 ms | **0.18x** | 12.4 MiB | 10.0 MiB | 6.0 MiB | 5.2 MiB | DT: wal=6.0M recovered=100000 / SQ: wal=5.2M recovered=100000 |
| stress | 500x64KiB Overflow + VACUUM | 258.7 ms | 536.8 ms | **2.08x** | 53.9 MiB | 55.7 MiB | 0.4 MiB | 15.9 MiB | DT: vac=50.6ms disk:0.8M->0.4M / SQ: vac=126.1ms disk:31.6M->15.9M |
