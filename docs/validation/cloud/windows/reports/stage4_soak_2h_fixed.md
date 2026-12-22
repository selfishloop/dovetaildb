# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `windows-x86_64` (4 logical CPUs)
- **Profile:** `quick`
- **Server Binary:** `C:\DovetailBench\src\target\release\dovetail-pgwire.exe` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #48 | Soak extended (fixed) | **PASS** | 7200029.2 ms | 12569 ops/s (7200s, 32c) | 101.8 us | 13668.3 us | 9.8 / 20.8 MiB | 3922750 ms | 1 / 83 | wk=fixed rows=100000/100000 ops=90500256 err=0 drainSnaps=0 drainConns=1 ckpt=60.0ms walAfterCkpt=0B vsAfterCkpt=0B reopen=6.1ms ic=OK / rss 3.8->13.3->postCkpt 9.8M thr 4->1 hnd 82->83 / csv=C:\DovetailBench\telemetry\soak_48_fixed_extended_32c.csv |
