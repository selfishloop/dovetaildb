# DovetailDB v0.2.0-beta.1 vs SQLite 3.49.1 — Benchmark Report (windows-x86_64)

- **Platform:** `windows-x86_64` (4 threads)
- **Suite:** `p1` | **Rounds:** 1 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=0, COMPILER=msvc-1943, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_FTS3, ENABLE_FTS4, ENABLE_FTS5, ENABLE_MATH_FUNCTIONS, ENABLE_RTREE, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=8192, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=1000, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=32766, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_W32, OMIT_AUTOINIT, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1`

| Suite | Benchmark | DovetailDB | SQLite | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| p1 | 300Kx50K JOIN+GB+Sort (16M) | 158.0 ms | 539.1 ms | **3.41x** | 28.3 MiB | 35.5 MiB | 19.3 MiB | 15.8 MiB | DT: join+gb=70.6ms sort300k=87.4ms tot=152850000 sid=1251350 / SQ: join+gb=262.6ms sort300k=276.6ms tot=152850000 sid=1251350 |
| p1 | S3-FIFO 128M Scan vs 8M Hot | 98.8 ms | 311.6 ms | **3.15x** | 77.6 MiB | 75.4 MiB | 140.6 MiB | 172.3 MiB | DT: hotA=9.8ms(100%) scan=66.6ms postScanA=11.4ms(100%) hotB=11.0ms(100%) / SQ: hotA=61.9ms scan=114.4ms postScanA=72.2ms hotB=63.1ms |
| p1 | Multi-Proc Lock + Kill Release | 12.9 ms | 7.2 ms | **0.56x** | 4.1 MiB | 4.3 MiB | 0.3 MiB | 0.1 MiB | DT: excl_lock_block=0.17ms kill_reopen+100ins=12.7ms rows=200 integrity=OK / SQ: writer_busy_block=0.01ms kill_reopen+100ins=7.2ms rows=200 integrity=OK |
| p1 | ChaCha20-Poly1305 AEAD vs Plain | 587.7 ms | 501.7 ms | **0.85x** | 12.4 MiB | 12.5 MiB | 3.3 MiB | 3.3 MiB | DT: load=120.5ms rd10k=18.5ms p99=8.81ms disk=3.3M / AEAD:leak=0 wrong_key=REJ tamper=REJ swap=REJ / SQ: load=82.0ms rd10k=9.7ms p99=6.38ms disk=3.3M / DT-Plaintext baseline (SQLite has no built-in AEAD) |
| p1 | GIN+FTS 15K->5K Upd->5K Del+VAC | 462.3 ms | 561.3 ms | **1.21x** | 18.1 MiB | 10.2 MiB | 2.2 MiB | 2.0 MiB | DT: q=5.93ms gin=666 fts=20 vac=173.0ms disk:5.9M->2.2M / SQ: q=3.22ms json=666 fts=20 vac=49.6ms disk:2.5M->2.0M |
| p1 | Steady-State AutoCkpt Open-Loop | 2129.7 ms | 2870.6 ms | **1.35x** | 21.3 MiB | 15.4 MiB | 12.8 MiB | 10.8 MiB | DT: ol_p50=709.11ms ol_p99=1421.22ms max=1431.8ms w=604 syncs=604 w1/w4=537/527ms / SQ: ol_p50=992.21ms ol_p99=2154.90ms max=2172.7ms w=604 w1/w4=583/759ms |
