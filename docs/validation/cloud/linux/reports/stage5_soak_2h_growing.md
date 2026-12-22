# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `linux-x86_64` (4 logical CPUs)
- **Profile:** `quick`
- **Server Binary:** `/opt/dovetail-bench/src/target/release/dovetail-pgwire` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #48 | Soak extended (growing) | **PASS** | 7200011.1 ms | 33499 ops/s (7200s, 32c) | 630.7 us | 3356.3 us | 273.4 / 287.1 MiB | 14856970 ms | 1 / 8 | wk=growing rows=13052172/13052172 ops=241189753 err=0 drainSnaps=0 drainConns=1 ckpt=236.4ms walAfterCkpt=0B vsAfterCkpt=0B reopen=0.2ms ic=OK / rss 4.2->285.9->postCkpt 273.5M thr 1->1 hnd 7->8 / csv=/opt/dovetail-bench/telemetry/soak_48_growing_extended_32c.csv |
