# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `linux-x86_64` (4 logical CPUs)
- **Profile:** `full`
- **Server Binary:** `/opt/dovetail-bench/cross_platform/src/target/release/dovetail-pgwire` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #52 | PG Wire Trace Diff | **PASS** | 21.0 ms | 10/10 traces identical | - | - | 5.5 / 5.5 MiB | 0 ms | 2 / 8 | vs PostgreSQL @127.0.0.1:15432 / 0 diffs across 10 wire-level flows |
