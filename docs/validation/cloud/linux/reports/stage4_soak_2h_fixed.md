# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `linux-x86_64` (4 logical CPUs)
- **Profile:** `quick`
- **Server Binary:** `/opt/dovetail-bench/src/target/release/dovetail-pgwire` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #48 | Soak extended (fixed) | **PASS** | 7200013.1 ms | 38230 ops/s (7200s, 32c) | 79.1 us | 3891.2 us | 168.4 / 183.7 MiB | 10168530 ms | 1 / 8 | wk=fixed rows=100000/100000 ops=275255923 err=0 drainSnaps=0 drainConns=1 ckpt=21.4ms walAfterCkpt=0B vsAfterCkpt=0B reopen=0.2ms ic=OK / rss 4.2->170.7->postCkpt 174.7M thr 1->1 hnd 7->8 / csv=/opt/dovetail-bench/telemetry/soak_48_fixed_extended_32c.csv |
