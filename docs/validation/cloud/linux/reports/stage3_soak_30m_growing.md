# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `linux-x86_64` (4 logical CPUs)
- **Profile:** `quick`
- **Server Binary:** `/opt/dovetail-bench/src/target/release/dovetail-pgwire` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #48 | Soak medium (growing) | **PASS** | 1800015.1 ms | 33875 ops/s (1800s, 32c) | 665.9 us | 3323.6 us | 250.0 / 250.5 MiB | 3719840 ms | 1 / 8 | wk=growing rows=4049726/4049726 ops=60974792 err=0 drainSnaps=0 drainConns=1 ckpt=211.8ms walAfterCkpt=0B vsAfterCkpt=96B reopen=0.2ms ic=OK / rss 4.2->249.9->postCkpt 250.1M thr 1->1 hnd 7->8 / csv=/opt/dovetail-bench/telemetry/soak_48_growing_medium_32c.csv |
