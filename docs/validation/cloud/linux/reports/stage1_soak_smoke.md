# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `linux-x86_64` (4 logical CPUs)
- **Profile:** `quick`
- **Server Binary:** `/opt/dovetail-bench/src/target/release/dovetail-pgwire` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #48 | Soak smoke (fixed) | **PASS** | 15007.2 ms | 23869 ops/s (15s, 16c) | 70.4 us | 3784.9 us | 13.9 / 16.7 MiB | 15660 ms | 1 / 8 | wk=fixed rows=100000/100000 ops=358204 err=0 drainSnaps=0 drainConns=1 ckpt=23.3ms walAfterCkpt=0B vsAfterCkpt=0B reopen=0.2ms ic=OK / rss 4.2->12.8->postCkpt 14.0M thr 1->1 hnd 7->8 / csv=/opt/dovetail-bench/telemetry/soak_48_fixed_smoke_16c.csv |
