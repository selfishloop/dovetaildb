# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `linux-x86_64` (4 logical CPUs)
- **Profile:** `quick`
- **Server Binary:** `/opt/dovetail-bench/src/target/release/dovetail-pgwire` (separate OS process)
- **Summary:** `1/1 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #48 | Soak medium (fixed) | **PASS** | 1800012.5 ms | 34960 ops/s (1800s, 32c) | 96.1 us | 6261.4 us | 158.6 / 164.6 MiB | 2414960 ms | 1 / 8 | wk=fixed rows=100000/100000 ops=62929313 err=0 drainSnaps=0 drainConns=1 ckpt=20.4ms walAfterCkpt=0B vsAfterCkpt=0B reopen=0.2ms ic=OK / rss 4.3->160.8->postCkpt 158.7M thr 1->1 hnd 7->8 / csv=/opt/dovetail-bench/telemetry/soak_48_fixed_medium_32c.csv |
