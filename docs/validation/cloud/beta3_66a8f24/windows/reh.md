# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `windows-x86_64` (4 logical CPUs)
- **Profile:** `soak`
- **Server Binary:** `C:\DovetailBench\w55\tb\release\dovetail-pgwire.exe` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #60 | Endurance, three phases, 600 s | **PASS** | 608418.4 ms | 15276 ops/s | - | - | 91.5 / 110.6 MiB | 797766 ms | 35 / 212 | 9294265 ops, 0 problems, 802 conflicts repeated, 51105 transfers, 22601 rollbacks, 64 cancelled, 20 long snapshots, 327 reconnects / reopen 82 ms, 100000 accounts, 1363227 items, 44561 documents, 1919 large texts compared, integrity_check 0.8 s / RSS start 4, end 89, after checkpoint 92 MiB, versions left 0, FDs 77 -> 212 / first problems: [] |
