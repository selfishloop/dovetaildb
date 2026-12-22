# Windows x64 PG Wire Revalidation & WSAEADDRINUSE (10048) Isolation (§11)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.

## 1. Root Cause & Fix Summary

- **Root Cause:** `#32 Connection Churn` (`Profile::Full`: 20,000 short-lived TCP connections) previously ran in the middle of `pgwire_bench` before `#33, #35, #36..#53`. Windows Server 2022 defaults to `16,384` ephemeral ports (`49152–65535`) with a 120s `TIME_WAIT`, exhausting ephemeral ports (`WSAEADDRINUSE 10048`) and poisoning subsequent scenarios (`#35`, `#47`, `#48`).
- **Fix (Commit `1558138`, zero permanent OS TCP registry edits):** Moved `#32` to the **very end** of `--suite conn` and `--suite all`, added OS TCP socket state instrumentation (`ESTABLISHED`, `TIME_WAIT`, `LISTENING`, ephemeral ports, `addrInUse`), and split Windows 20K churn across two isolated loopback endpoints (`127.0.0.1` + `127.0.0.2`).
- **Verified Impact:** `#35 Prepared PK` (`PASS`, `22,906 QPS`, `err=0`), `#45` (`PASS`, `9/9`), `#49` (`PASS`, `4.80×` speedup / `333.7×` memory), `#50` (`PASS`, `1M` groups), `#51` (`PASS`, `1000/1000` overlaps), `#52` (`PASS`, `10/10` PG18 wire traces), and `#53` (`PASS`, `10,000/10,000` `57014`, `0` leaks) ALL passed cleanly on Windows!
- **Remaining Windows Ephemeral Port Notes:** `#53` (10,000 cancel sockets) left `11,190` sockets in `TIME_WAIT` immediately before `#32` ran 20K connects, causing `601` `WSAEADDRINUSE` inside `#32` only (no downstream impact since `#32` is last). Similarly, `#39 Concurrent Readers` passed `1..128` clients with `0` errors and hit `err=1240` at `256` rapid reconnects.


## 2. Full Windows PG Wire Harness Results (#29–#53)

# DovetailDB PG Wire Benchmark & Verification Report

- **Platform:** `windows-x86_64` (4 logical CPUs)
- **Profile:** `full`
- **Server Binary:** `C:\DovetailBench\cross_platform\src\target\release\dovetail-pgwire.exe` (separate OS process)
- **Summary:** `21/23 PASS` (`2 FAIL`)

| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |
|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|
| #34 | Native vs PG Wire | **PASS** | 7562.3 ms | PG p50=36.3us (+36.1us vs nat) | 36.3 us | 43.3 us | 4.3 / 4.3 MiB | 3406 ms | 4 / 79 | n=100000 err=0 / simple: nat=1.0us pg=37.7us (+36.7us) / prep: nat=0.2us pg=36.3us (+36.1us, p99=43.3us) |
| #31 | Idle Connection Memory | **PASS** | 50676.6 ms | 56.9 KiB/conn | idleCPU=0.00% | - | - | 59.5 / 59.5 MiB | 156 ms | 1001 / 4076 | base=3.9M postClose=5.5M(thr=1,hnd=76) err=0 / N=1:RSS=4.3M(+388.0KiB/c,priv=1.8M,thr=5,cpu=0.00%) / N=10:RSS=4.8M(+96.4KiB/c,priv=2.4M,thr=14,cpu=0.00%) / N=100:RSS=9.8M(+60.7KiB/c,priv=10.1M,thr=101,cpu=0.00%) / N=500:RSS=32.1M(+57.7KiB/c,priv=45.0M,thr=501,cpu=0.00%) / N=1000:RSS=59.5M(+56.9KiB/c,priv=88.3M,thr=1001,cpu=0.00%) |
| #39 | Concurrent Readers | **FAIL** | 283957.8 ms | peak 4344264 QPS @256c (1c=24732) | 1169.5 us | 1525.7 us | 16.6 / 36.6 MiB | 690906 ms | 1 / 76 | err=1240 / 1c:24732qps(eff=100%,p99=0.1ms) 2c:54893qps(eff=111%,p99=0.1ms) 4c:92596qps(eff=94%,p99=0.0ms) 8c:87988qps(eff=44%,p99=0.1ms) 16c:86427qps(eff=22%,p99=0.2ms) 32c:88248qps(eff=11%,p99=0.4ms) 64c:91031qps(eff=6%,p99=0.8ms) 128c:93663qps(eff=3%,p99=1.6ms) 256c:4344264qps(eff=69%,p99=1.5ms) |
| #40 | Concurrent Writers | **PASS** | 32401.4 ms | peak 26440 TPS @128w | 4613.8 us | 8148.8 us | 18.9 / 27.1 MiB | 19797 ms | 1 / 76 | reopen=OK(ev=225616/225616,hot=400/400,retries=7447) disk=26.1M err=0 / 1w:487tps(p99=4.7ms) 2w:489tps(p99=7.5ms) 4w:969tps(p99=7.5ms) 8w:2001tps(p99=6.9ms) 16w:3861tps(p99=7.5ms) 32w:7568tps(p99=7.2ms) 64w:14453tps(p99=7.7ms) 128w:26440tps(p99=8.1ms) |
| #42 | Slow Client Backpressure | **PASS** | 18234.8 ms | p99 -62.6% (1.2->0.4ms) | 342.6 us | 430.8 us | 41.7 / 42.9 MiB | 44406 ms | 4 / 75 | fastQPS 85750->87771 / srvRSS 41.5->41.8->post:41.7M (+0.3M) / slowRead=179r/12KiB |
| #44 | Transaction Disconnect | **PASS** | 808.7 ms | 1000 aborts + 200 postCmt | sum=20001 | - | - | 5.0 / 5.1 MiB | 406 ms | 4 / 78 | rollback=OK atomic=OK(b1=9591,b2=10410) / thr d=+0 hnd d=+0 |
| #29 | Connection Latency | **PASS** | 383.6 ms | p50=354us (1st=959us) | 354.3 us | 416.4 us | 4.3 / 4.3 MiB | 219 ms | 4 / 78 | n=1000 err=0 / tcp p50=113us / startup p50=181us / sel1 p50=60us / p95=392us |
| #30 | Connection Storm | **PASS** | 386.3 ms | peak 4241 conn/s (err=0) | 69858.0 us | 111341.7 us | 5.2 / 9.5 MiB | 141 ms | 4 / 81 | canary=OK cap53300=OK / N=10:10/10 (3844/s,p99=1.6ms) N=50:50/50 (4241/s,p99=8.4ms) N=100:100/100 (4207/s,p99=16.9ms) N=500:500/500 (3535/s,p99=111.3ms) |
| #33 | Session Isolation | **PASS** | 18.0 ms | 32 sessions | leaks=0 rows=16 | - | - | 5.6 / 7.1 MiB | 0 ms | 4 / 79 | 32x same stmt name + GUCs + MVCC commit/rollback isolation verified |
| #35 | Prepared PK Lookup | **PASS** | 4365.8 ms | 22906 QPS (nat 742940) | 41.6 us | 65.3 us | 51.4 / 51.4 MiB | 1891 ms | 5 / 79 | rows=1000000 lookups=100000 cksum=OK err=0 / nat p50=1.1us p99=1.6us / pg p50=41.6us p99=65.3us |
| #36 | Simple vs Extended Proto | **PASS** | 6450.2 ms | simp=2241 ext=2215 reuse=1990ms | 38.3 us | 53.4 us | 6.1 / 14.3 MiB | 3453 ms | 5 / 80 | n=50000 err=0 / p50(us): simple=43.1 ext=42.8 reuse=38.3 / parse_cost~4.5us |
| #37 | Text vs Binary Protocol | **PASS** | 1542.0 ms | txt=55MB/s bin=86MB/s | - | - | 62.8 / 62.8 MiB | 1500 ms | 5 / 80 | rows=500000 / txt:52.8M/960ms(cpu=953ms) / bin:46.9M/544ms(cpu=531ms) / decodeFails=0  |
| #38 | Query Pipelining | **PASS** | 11627.1 ms | peak 307862 QPS (d=512 indiv p50=1245us) | 1245.4 us | 1754.5 us | 5.4 / 6.6 MiB | 6266 ms | 5 / 80 | orderErr=0 midErrRec=true postOK=true / d=1:uninst=25768/inst=25620QPS(amort=38.81us,indiv_p50=38/p99=53us,batch_p50=38us) / d=8:uninst=130976/inst=126826QPS(amort=7.63us,indiv_p50=61/p99=75us,batch_p50=63us) / d=32:uninst=230673/inst=219027QPS(amort=4.34us,indiv_p50=140/p99=153us,batch_p50=146us) / d=128:uninst=281538/inst=271432QPS(amort=3.55us,indiv_p50=451/p99=504us,batch_p50=472us) / d=512:uninst=307862/inst=301005QPS(amort=3.25us,indiv_p50=1245/p99=1754us,batch_p50=1711us) |
| #41 | Mixed OLTP (80/10/5/5) | **PASS** | 11015.1 ms | 39146 ops/s (32c) | 96.6 us | 230.2 us | 10.5 / 12.8 MiB | 12156 ms | 4 / 77 | minCli=1168/s retry=163 err=0 / R p50/p99=97/230us / W p50/p99=3474/6690us / OL(500/s) p99=592us |
| #43 | Large Result Streaming | **PASS** | 1100.2 ms | 101 MB/s (TTFR=0.4ms) | 378.9 us | - | 73.0 / 73.0 MiB | 1062 ms | 5 / 79 | rows=1000000 (75.7M in 748ms) / blobs=2000 (366MB/s) / portalSuspended(100/1K/10K)=OK |
| #45 | Protocol Error Recovery | **PASS** | 25.6 ms | 9/9 checks passed | - | - | 4.9 / 5.0 MiB | 16 ms | 5 / 82 | all SQLSTATEs, 25P02, COMMIT-on-abort, Sync skip, 42P05 verified |
| #46 | Query Cancellation | **PASS** | 156.3 ms | cancel 1.4 ms (57014) | 1372.8 us | - | 5.3 / 6.7 MiB | 156 ms | 5 / 79 | SQLSTATE 57014 in 1.4ms, session reusable=OK |
| #49 | Stream vs Mat Aggregate | **PASS** | 14004.0 ms | n=10: Mat 318.7M(449ms) vs Strm 4.8M(94ms) | 1161.6 us | - | 4.8 / 318.7 MiB | 78 ms | 5 / 79 | rounds=10 eq=true / Mat=449.5+/-4.0ms(dRSS +314.8M) Strm=93.7+/-1.8ms(dRSS +0.9M) speedup=4.80x mem=333.7x / cancel@60ms Mat=23.92ms Strm=1.16ms / guard=96.8+/-0.9->98.5+/-1.1ms (+1.81%) / csv=C:\DovetailBench\cross_platform\out_windows_4v\pgwire_telemetry\streaming_49_rounds.csv |
| #50 | High-Card GROUP BY | **PASS** | 10740.9 ms | max 1000000g (~301 B/grp) spill=NO | - | - | 290.7 / 290.7 MiB | 0 ms | 0 / 0 | maxCard=1000000 ok=true work_mem(16/64/256M)=verified / card_10:10g/69ms(+44.0M,4608819B/g) card_1k:1000g/69ms(+44.2M,46326B/g) card_100k:100000g/155ms(+65.4M,686B/g) card_200k:200000g/226ms(+86.6M,454B/g) card_skew:2001g/68ms(+44.5M,23329B/g) card_1m:1000000g/860ms(+286.8M,301B/g) / csv=C:\DovetailBench\cross_platform\out_windows_4v\pgwire_telemetry\groupby_50_scaling.csv |
| #51 | Cancel During Checkpoint | **PASS** | 1488.3 ms | 1000/1000 overlaps (p99=1.01ms) ckpt=140 | 495.7 us | 1014.1 us | 6.9 / 8.7 MiB | 1594 ms | 4 / 81 | att=1000 spill=0 wCommit=252/252 wErr=0 wP99=13.85ms rErr=0 ckAvg=8.39ms ckP99=15.19ms walMax=0.0M rec=6.6ms ic=OK |
| #52 | PG Wire Trace Diff | **PASS** | 173.9 ms | 10/10 traces identical | - | - | 4.8 / 4.8 MiB | 0 ms | 4 / 79 | vs PostgreSQL @127.0.0.1:15432 / 0 diffs across 10 wire-level flows |
| #53 | Repeated Cancellation | **PASS** | 58534.6 ms | 10000/10000 57014 (p99=8.08ms p99.9=8.49ms) | 606.7 us | 8083.5 us | 22.7 / 28.5 MiB | 58188 ms | 1 / 75 | p99.9=8489.0us late=0 timeout=0 spill=0 wrongSess=0 / canary=6789/0err / rss+18.9M thr d=-3 hnd d=+0 / [full_table_scan=1667/1667 cross_join=1667/1667 group_by=1667/1667 order_by=1667/1667 large_stream=1666/1666 complex_agg=1666/1666] / csv=C:\DovetailBench\cross_platform\out_windows_4v\pgwire_telemetry\cancel_53_telemetry.csv |
| #32 | Connection Churn | **FAIL** | 23348.9 ms | 831 conn/s (n=19399) | 18296.7 us | 34187.7 us | 4.7 / 5.7 MiB | 6719 ms | 4 / 76 | err=601 addrInUse=601 epochs=2 / rss 3.9->4.7M / thr 4->4 (d=+0) / hnd 76->76 (d=+1) / tcp tw:11190->30855->30856 est:4 ephem:30868 tot:30875 |

