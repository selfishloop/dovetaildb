# DovetailDB v0.2.0-beta.1 vs SQLite 3.49.1 — Benchmark Report (windows-x86_64)

- **Platform:** `windows-x86_64` (4 threads)
- **Suite:** `scale` | **Rounds:** 3 | **p99-scale:** 1x | **Mode:** alternating A/B
- **SQLite Config:** `page_size=4096B`, `cache=equal-total`, `writer=busy-timeout`
- **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)
- **SQLite `compile_options`:** `ATOMIC_INTRINSICS=0, COMPILER=msvc-1943, DEFAULT_AUTOVACUUM, DEFAULT_CACHE_SIZE=-2000, DEFAULT_FILE_FORMAT=4, DEFAULT_JOURNAL_SIZE_LIMIT=-1, DEFAULT_MMAP_SIZE=0, DEFAULT_PAGE_SIZE=4096, DEFAULT_PCACHE_INITSZ=20, DEFAULT_RECURSIVE_TRIGGERS, DEFAULT_SECTOR_SIZE=4096, DEFAULT_SYNCHRONOUS=2, DEFAULT_WAL_AUTOCHECKPOINT=1000, DEFAULT_WAL_SYNCHRONOUS=2, DEFAULT_WORKER_THREADS=0, DIRECT_OVERFLOW_READ, ENABLE_FTS3, ENABLE_FTS4, ENABLE_FTS5, ENABLE_MATH_FUNCTIONS, ENABLE_RTREE, MALLOC_SOFT_LIMIT=1024, MAX_ATTACHED=10, MAX_COLUMN=2000, MAX_COMPOUND_SELECT=500, MAX_DEFAULT_PAGE_SIZE=8192, MAX_EXPR_DEPTH=1000, MAX_FUNCTION_ARG=1000, MAX_LENGTH=1000000000, MAX_LIKE_PATTERN_LENGTH=50000, MAX_MMAP_SIZE=0x7fff0000, MAX_PAGE_COUNT=0xfffffffe, MAX_PAGE_SIZE=65536, MAX_SQL_LENGTH=1000000000, MAX_TRIGGER_DEPTH=1000, MAX_VARIABLE_NUMBER=32766, MAX_VDBE_OP=250000000, MAX_WORKER_THREADS=8, MUTEX_W32, OMIT_AUTOINIT, SYSTEM_MALLOC, TEMP_STORE=1, THREADSAFE=1`

| Suite | Benchmark | DovetailDB (med, IQR) | SQLite (med, IQR) | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| scale | 1M SQL INSERT (4096/txn)+ckpt | 1842.7 ms (1842.7–1864.5) | 2071.0 ms (2071.0–2229.9) | **1.12x** | 85.1 MiB | 75.1 MiB | 87.8 MiB | 72.2 MiB | DT: WA=2.77x SA=1.12x syncs=6 / SQ: WAL+NORMAL 64MiB |
| scale | 1M SQL SELECT * (5 col, 64M) | 145.2 ms (145.2–151.8) | 281.0 ms (281.0–281.8) | **1.94x** | 68.4 MiB | 74.8 MiB | 87.8 MiB | 72.1 MiB | DT: RA=1.12x hit=0.0% OS:warm-unflushed / SQ: 5-col step OS:warm-unflushed |
| scale | 1M SQL SELECT * (5 col, 16M) | 122.9 ms (122.9–123.4) | 264.7 ms (264.7–268.0) | **2.15x** | 19.7 MiB | 21.7 MiB | 87.8 MiB | 72.1 MiB | DT: RA=1.12x hit=0.0% OS:warm-unflushed / SQ: 5-col step OS:warm-unflushed |
| scale | 1M SQL COUNT+SUM & GROUP BY | 191.5 ms (191.5–196.1) | 621.0 ms (621.0–626.1) | **3.24x** | 68.6 MiB | 120.7 MiB | 87.8 MiB | 72.1 MiB | DT: agg=103.4ms gb=88.1ms / SQ: agg=138.1ms gb=480.8ms |
| scale | 1M SQL ORDER BY DESC LIMIT 20 | 101.5 ms (101.5–101.9) | 149.3 ms (149.3–150.9) | **1.47x** | 68.4 MiB | 74.8 MiB | 87.8 MiB | 72.1 MiB | DT: ORDER BY score DESC LIMIT 20 / SQ: ORDER BY score DESC LIMIT 20 |
| scale | 1M SQL SELECT * LIMIT 10 | 0.6 ms (0.6–0.6) | 0.5 ms (0.5–0.7) | **0.84x** | 3.8 MiB | 3.9 MiB | 87.8 MiB | 72.1 MiB | DT: 100x prepared LIMIT 10 (all 5 cols) / SQ: 100x prepared LIMIT 10 (all 5 cols) |
