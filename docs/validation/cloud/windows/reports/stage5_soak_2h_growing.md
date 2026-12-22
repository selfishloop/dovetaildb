# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `windows-x86_64` (4 logical CPUs)
- **Profile:** `quick`
- **Server Binary:** `C:\DovetailBench\src\target\release\dovetail-pgwire.exe` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #48 | Soak extended (growing) | **PASS** | 7200028.6 ms | 15339 ops/s (7200s, 32c) | 211.3 us | 12965.5 us | 55.9 / 69.5 MiB | 7216094 ms | 1 / 83 | wk=growing rows=6522741/6522741 ops=110438597 err=0 drainSnaps=0 drainConns=1 ckpt=525.3ms walAfterCkpt=0B vsAfterCkpt=0B reopen=6.4ms ic=OK / rss 3.8->60.7->postCkpt 61.6M thr 4->1 hnd 82->83 / csv=C:\DovetailBench\telemetry\soak_48_growing_extended_32c.csv |
