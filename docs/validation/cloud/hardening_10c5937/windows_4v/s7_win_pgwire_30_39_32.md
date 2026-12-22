# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `windows-x86_64` (4 logical CPUs)
- **Profile:** `full`
- **Server Binary:** `C:\DovetailBench\cross_platform\src\target\release\dovetail-pgwire.exe` (separate OS process)
- **Summary:** `3/3 PASS` (`0 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #30 | Connection Storm | **PASS** | 364.1 ms | peak 4856 conn/s (err=0) | 69527.9 us | 97187.3 us | 5.1 / 14.8 MiB | 188 ms | 4 / 79 | canary=OK cap53300=OK / N=10:10/10 (3817/s,p99=2.0ms) N=50:50/50 (4519/s,p99=7.1ms) N=100:100/100 (4856/s,p99=14.7ms) N=500:500/500 (4077/s,p99=97.2ms) |
| #39 | Concurrent Readers | **PASS** | 57431.8 ms | peak 102989 QPS @256c (1c=26411) | 37.7 us | 78.5 us | 19.9 / 35.4 MiB | 122250 ms | 1 / 75 | err=0 / 1c:26411qps(eff=100%,p99=0.1ms,conn=1ms,sec=5.0s) 2c:58453qps(eff=111%,p99=0.1ms,conn=1ms,sec=5.0s) 4c:96848qps(eff=92%,p99=0.1ms,conn=2ms,sec=5.0s) 8c:95088qps(eff=45%,p99=0.1ms,conn=3ms,sec=5.3s) 16c:96465qps(eff=23%,p99=0.1ms,conn=5ms,sec=5.8s) 32c:97986qps(eff=12%,p99=0.1ms,conn=10ms,sec=7.0s) 64c:99240qps(eff=6%,p99=0.1ms,conn=20ms,sec=8.3s) 128c:100212qps(eff=3%,p99=0.2ms,conn=37ms,sec=10.8s) 256c:102989qps(eff=2%,p99=0.1ms,conn=78ms,sec=5.0s) |
| #32 | Connection Churn | **PASS** | 12167.1 ms | 1644 conn/s (n=20000) | 6790.7 us | 15776.7 us | 4.6 / 5.7 MiB | 8125 ms | 4 / 76 | err=0 addrInUse=0 epochs=4 / rss 3.9->4.6M / thr 4->4 (d=+0) / hnd 76->76 (d=+1) / tcp tw:1327->21331->21331 est:6 ephem:21314 tot:21352 |
