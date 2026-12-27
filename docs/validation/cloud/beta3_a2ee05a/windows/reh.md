# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `windows-x86_64` (4 logical CPUs)
- **Profile:** `soak`
- **Server Binary:** `C:\DovetailBench\w61\tb\release\dovetail-pgwire.exe` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #60 | Endurance, three phases, 600 s | **PASS** | 608608.2 ms | 18141 ops/s | - | - | 182.6 / 190.5 MiB | 932828 ms | 35 / 214 | 11041065 ops, 0 problems, 428 conflicts repeated, 29082 transfers, 40574 rollbacks, 63 cancelled, 22 long snapshots, 328 reconnects / reopen 82 ms, 100000 accounts, 1669416 items, 43869 documents, 1920 large texts compared, integrity_check 1.1 s / RSS start 5, end 183, after checkpoint 183 MiB, versions left 0, FDs 78 -> 214 / first problems: [] |
