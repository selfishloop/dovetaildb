# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `windows-x86_64` (4 logical CPUs)
- **Profile:** `quick`
- **Server Binary:** `C:\DovetailBench\src\target\release\dovetail-pgwire.exe` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #48 | Soak medium (growing) | **PASS** | 1800031.7 ms | 16081 ops/s (1800s, 32c) | 212.8 us | 12745.1 us | 59.2 / 69.9 MiB | 1869062 ms | 1 / 83 | wk=growing rows=2446687/2446687 ops=28946857 err=0 drainSnaps=0 drainConns=1 ckpt=933.6ms walAfterCkpt=0B vsAfterCkpt=0B reopen=5.5ms ic=OK / rss 3.8->59.4->postCkpt 59.2M thr 4->1 hnd 82->83 / csv=C:\DovetailBench\telemetry\soak_48_growing_medium_32c.csv |
