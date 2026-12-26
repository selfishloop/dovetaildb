# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `linux-x86_64` (4 logical CPUs)
- **Profile:** `soak`
- **Server Binary:** `/opt/dovetail-bench/final.wZND/src/target/release/dovetail-pgwire` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #60 | Endurance, three phases, 600 s | **PASS** | 601632.1 ms | 35277 ops/s | - | - | 100.0 / 135.7 MiB | 1762730 ms | 35 / 74 | 21223867 ops, 0 problems, 2211 conflicts repeated, 188799 transfers, 71290 rollbacks, 71 cancelled, 22 long snapshots, 325 reconnects / reopen 45 ms, 100000 accounts, 2225395 items, 43666 documents, 1920 large texts compared, integrity_check 0.7 s / RSS start 6, end 125, after checkpoint 100 MiB, versions left 0, FDs 7 -> 74 / first problems: [] |
