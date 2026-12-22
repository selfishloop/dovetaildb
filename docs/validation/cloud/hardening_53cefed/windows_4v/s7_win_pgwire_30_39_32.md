# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `windows-x86_64` (4 logical CPUs)
- **Profile:** `full`
- **Server Binary:** `C:\DovetailBench\cross_platform\src\target\release\dovetail-pgwire.exe` (separate OS process)
- **Summary:** `2/3 PASS` (`1 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #30 | Connection Storm | **PASS** | 371.5 ms | peak 4708 conn/s (err=0) | 73933.2 us | 101994.6 us | 4.9 / 15.8 MiB | 141 ms | 4 / 80 | canary=OK cap53300=OK / N=10:10/10 (3722/s,p99=1.7ms) N=50:50/50 (4708/s,p99=7.8ms) N=100:100/100 (4615/s,p99=15.5ms) N=500:500/500 (3891/s,p99=102.0ms) |
| #39 | Concurrent Readers | **FAIL** | 166305.9 ms | peak 1123781 QPS @256c (1c=25672) | 44.3 us | 288.4 us | 18.2 / 36.2 MiB | 389703 ms | 1 / 75 | err=151 / 1c:25672qps(eff=100%,p99=0.1ms,conn=1ms,sec=5.0s) 2c:56193qps(eff=109%,p99=0.1ms,conn=1ms,sec=5.0s) 4c:92792qps(eff=90%,p99=0.1ms,conn=2ms,sec=5.0s) 8c:91999qps(eff=45%,p99=0.1ms,conn=3ms,sec=5.3s) 16c:107411qps(eff=26%,p99=0.1ms,conn=5ms,sec=10.5s) 32c:184643qps(eff=22%,p99=0.1ms,conn=9ms,sec=5.0s) 64c:302542qps(eff=18%,p99=0.1ms,conn=20ms,sec=5.0s) 128c:877191qps(eff=27%,p99=0.3ms,conn=39ms,sec=5.0s,err=56(read:A connection attempt failed because the connected party did not properly respond after a period of time, or established connection failed because connected host has failed to respond. (os error 10060))) 256c:1123781qps(eff=17%,p99=0.3ms,conn=82ms,sec=5.0s,err=95(read:A connection attempt failed because the connected party did not properly respond after a period of time, or established connection failed because connected host has failed to respond. (os error 10060))) |
| #32 | Connection Churn | **PASS** | 12471.2 ms | 1604 conn/s (n=20000) | 7123.7 us | 15326.1 us | 4.8 / 5.7 MiB | 8203 ms | 4 / 76 | err=0 addrInUse=0 epochs=4 / rss 3.9->4.8M / thr 4->4 (d=+0) / hnd 76->76 (d=+1) / tcp tw:394->20395->20331 est:3 ephem:20406 tot:20413 |
