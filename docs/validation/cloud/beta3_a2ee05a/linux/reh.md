# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `linux-x86_64` (4 logical CPUs)
- **Profile:** `soak`
- **Server Binary:** `/opt/dovetail-bench/final61.boQ1/src/target/release/dovetail-pgwire` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #60 | Endurance, three phases, 600 s | **PASS** | 601872.2 ms | 37559 ops/s | - | - | 168.9 / 211.6 MiB | 1801850 ms | 35 / 75 | 22605907 ops, 0 problems, 1120 conflicts repeated, 94093 transfers, 82800 rollbacks, 70 cancelled, 22 long snapshots, 325 reconnects / reopen 41 ms, 100000 accounts, 2422027 items, 43636 documents, 1920 large texts compared, integrity_check 0.8 s / RSS start 6, end 193, after checkpoint 169 MiB, versions left 0, FDs 7 -> 75 / first problems: [] |
