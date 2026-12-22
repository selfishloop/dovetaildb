# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `windows-x86_64` (4 logical CPUs)
- **Profile:** `quick`
- **Server Binary:** `C:\DovetailBench\src\target\release\dovetail-pgwire.exe` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #48 | Soak smoke (fixed) | **PASS** | 15024.5 ms | 6382 ops/s (15s, 16c) | 78.8 us | 12271.1 us | 10.6 / 14.2 MiB | 5328 ms | 4 / 81 | wk=fixed rows=100000/100000 ops=95892 err=0 drainSnaps=0 drainConns=1 ckpt=75.2ms walAfterCkpt=0B vsAfterCkpt=0B reopen=5.8ms ic=OK / rss 3.8->10.4->postCkpt 10.7M thr 4->4 hnd 80->81 / csv=C:\DovetailBench\telemetry\soak_48_fixed_smoke_16c.csv |
