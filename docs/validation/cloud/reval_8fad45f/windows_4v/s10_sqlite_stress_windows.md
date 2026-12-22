# DovetailDB v0.2.0-beta.1 vs SQLite 3.49.1 — Benchmark Report (windows-x86_64)

- **Platform:** `windows-x86_64` (4 threads)
- **Suite:** `stress` | **Rounds:** 1 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=0, COMPILER=msvc-1943, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_FTS3, ENABLE_FTS4, ENABLE_FTS5, ENABLE_MATH_FUNCTIONS, ENABLE_RTREE, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=8192, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=1000, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=32766, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_W32, OMIT_AUTOINIT, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1`

| Suite | Benchmark | DovetailDB | SQLite | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| stress | 250K Shuffled PK (16M) + Zipf | 978.4 ms | 3585.2 ms | **3.66x** | 28.2 MiB | 24.2 MiB | 22.9 MiB | 15.6 MiB | DT: zipf20k=30.0ms sum=99346558 / SQ: zipf20k=46.5ms sum=99346558 |
| stress | Churn 100K->Upd/Del->VACUUM | 496.9 ms | 327.4 ms | **0.66x** | 37.2 MiB | 16.0 MiB | 5.6 MiB | 5.1 MiB | DT: vac=131.9ms disk:11.0M->5.6M / SQ: vac=91.3ms disk:5.2M->5.1M |
| stress | YCSB Mixed 8R+4W (WAL+FULL) | 358.9 ms | 975.5 ms | **2.72x** | 8.4 MiB | 7.8 MiB | 1.3 MiB | 1.1 MiB | DT: r_p99=0.00ms w_p99=23.93ms syncs=94 / SQ: r_p99=0.02ms w_p99=328.35ms cache=5461KiB/c |
| stress | Long Snapshot + 20K Hot Upd | 35.3 ms | 76.1 ms | **2.16x** | 8.8 MiB | 4.3 MiB | 0.5 MiB | 0.1 MiB | DT: held=8.8M after=5.9M / SQ: held=4.3M after=4.3M |
| stress | 2x Secondary Idx 100K + Range | 212.5 ms | 233.0 ms | **1.10x** | 17.4 MiB | 9.0 MiB | 6.8 MiB | 4.2 MiB | DT: range500=1.6ms hits=50500 / SQ: range500=4.0ms hits=50500 |
| stress | 100K Uncheckpointed WAL Replay | 29.6 ms | 15.3 ms | **0.52x** | 13.1 MiB | 10.6 MiB | 6.0 MiB | 5.2 MiB | DT: wal=6.0M recovered=100000 / SQ: wal=5.2M recovered=100000 |
| stress | 500x64KiB Overflow + VACUUM | 532.2 ms | 780.5 ms | **1.47x** | 52.7 MiB | 58.7 MiB | 0.4 MiB | 15.9 MiB | DT: vac=116.6ms disk:0.8M->0.4M / SQ: vac=215.2ms disk:31.6M->15.9M |
