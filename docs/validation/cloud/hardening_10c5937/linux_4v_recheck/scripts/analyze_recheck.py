#!/usr/bin/env python3
"""Summarise the 10c5937 recheck: medians, ranges and paired per-round deltas."""
import json
import statistics as st
import sys
from pathlib import Path

root = Path(sys.argv[1])
VERS = ["v155", "v53c", "v10c"]


def load(p):
    return json.loads(p.read_text(encoding="utf-8"))


def fmt(xs):
    return f"{st.median(xs):>11.2f} [{min(xs):.2f}..{max(xs):.2f}]"


def paired(new, old):
    """Median paired change in % and how many rounds went up."""
    d = [(n / o - 1) * 100 for n, o in zip(new, old)]
    return f"{st.median(d):+7.1f}% (up {sum(x > 0 for x in d)}/{len(d)})"


rounds = range(1, 7)
pgw = {v: [load(root / "ab" / f"pgw_{v}_r{r}.json") for r in rounds] for v in VERS}
print("== PG Wire A/B: median [min..max]; paired delta of HEAD")
for sec, keys in [
    ("prepared_pk", ["qps", "p99_us", "cpu_us_op"]),
    ("concurrent_select_32c", ["qps", "p99_us", "cpu_us_op"]),
    ("durable_write_32c", ["tps", "p99_us", "p999_us", "cpu_us_op"]),
    ("batch_insert_100k", ["rows_per_sec"]),
]:
    for k in keys:
        x = {v: [d[sec][k] for d in pgw[v]] for v in VERS}
        print(f"{sec}.{k}")
        for v in VERS:
            print(f"    {v} {fmt(x[v])}")
        print(f"    HEAD vs 53cefed {paired(x['v10c'], x['v53c'])} | vs 1558138 {paired(x['v10c'], x['v155'])}")

print("== Open loop p99 ms")
ol = {v: [load(root / "ab" / f"ol_{v}_r{r}.json")["results"][0] for r in rounds] for v in VERS}
for v in VERS:
    print(f"    {v} {fmt([d['dt_p99_ms'] for d in ol[v]])} errs={[d['dt_err'] for d in ol[v] if d['dt_err']]}")

print("== Dirty checkpoint (4 rounds): 53cefed -> HEAD medians")
dk = {v: [load(root / "dckpt" / f"dckpt_{v}_r{r}.json")["results"] for r in range(1, 5)] for v in ("53cefed", "10c5937")}
for i, c in enumerate(dk["10c5937"][0]):
    line = f"{c['rows']:>9} {c['dirty_pct']:>3}% {c['pool_mib']}M"
    for k in ("ckpt_ms", "max_writer_stall_ms", "reader_p99_us"):
        o = [r[i][k] for r in dk["53cefed"]]
        n = [r[i][k] for r in dk["10c5937"]]
        line += f" | {k} {st.median(o):.1f} -> {st.median(n):.1f} (max {max(o):.1f} -> {max(n):.1f})"
    snap = all(r[i]["snapshot_intact"] for v in dk for r in dk[v])
    print(line + f" | snap={'OK' if snap else 'ERR'}")

print("== ENOSPC")
for r in (1, 2, 3):
    p = root / f"s4b_diskfull_r{r}.json"
    print(f"    r{r}", load(p)["results"][0] if p.exists() else "MISSING")
log = (root / "orchestrator.log").read_text(encoding="utf-8", errors="replace")
print("integrity ic=true:", log.count("ic=true"), " ic=false:", log.count("ic=false"), " panics:", log.count("panicked"))
