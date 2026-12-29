"""Makes the tables of BETA4_COMPARISON.md from the raw data next to this file."""
import json, re, statistics as st
from pathlib import Path

H = Path(__file__).parent
RATE = re.compile(r"_c\d+$|^notify_received$")


def lines(p):
    return (H / p).read_text(encoding="utf-8-sig", errors="replace").splitlines()


def put(o, key, value):
    try:
        value = float(value)
        o.setdefault(key, []).append(value)
    except ValueError:
        pass


def show(x):
    if x is None:
        return "-"
    return f"{x:,.0f}" if x >= 1000 else f"{x:.1f}" if x >= 1 or x == 0 else f"{x:.2f}"


def row(name, unit, more, groups):
    """groups: our figure, then others. Bold if another is more than 2 % better."""
    out = [name, unit]
    for g in groups:
        ours = g[0]
        out.append(show(ours))
        for x in g[1:]:
            better = x is not None and ours is not None and x > 0 and (x > ours * 1.02 if more else x * 1.02 < ours)
            out.append(f"**{show(x)}**" if better else show(x))
    return "| " + " | ".join(out) + " |"


def head(*names):
    return "| " + " | ".join(names) + " |\n|" + "---|" * 2 + "---:|" * (len(names) - 2)


def linux(pre, v):
    o = {}
    for i in 1, 2, 3:
        for l in lines(f"linux/{pre}_{v}_{i}.txt"):
            p = l.split()
            if len(p) >= 3 and p[0] == v:
                put(o, p[1], p[2])
    return {k: st.median(x) for k, x in o.items()}


def windows(files):
    o = {}
    for f in files:
        for l in lines("windows/" + f):
            p = l.split()
            if len(p) >= 3 and not p[0].startswith("#"):
                put(o, (p[0], p[1]), p[2])
    return {k: st.median(x) for k, x in o.items()}


def embedded(names):
    ours, other, unit = {}, {}, {}
    for n in names:
        for l in lines(n):
            p = [x.strip() for x in l.strip().strip("|").split("|")]
            if len(p) >= 4 and re.match(r"^[\d.]+$", p[2]):
                put(ours, p[0], p[2]); put(other, p[0], p[3]); unit[p[0]] = p[1]
    m = lambda o: {k: st.median(x) for k, x in o.items()}
    return m(ours), m(other), unit


def tables():
    out = {}
    # Embedded
    n, s, unit = embedded([f"linux/emb_new_{i}.txt" for i in (1, 2, 3)])
    b, _, _ = embedded([f"linux/emb_b3_{i}.txt" for i in (1, 2, 3)])
    w, ws, _ = embedded([f"windows/sqlite{i}.txt" for i in (1, 2, 3)])
    t = [head("Work", "Unit", "Linux: beta 4", "SQLite", "beta 3", "Windows: beta 4", "SQLite")]
    for k, u in unit.items():
        if u != "-":
            t.append(row(k, u, "/s" in u, [(n[k], s[k], b.get(k)), (w[k], ws[k])]))
    out["embedded"] = "\n".join(t)
    # Server
    n, b, p, j = (linux("wire", v) for v in ("new", "b3", "pg", "jem"))
    w = windows(["wire.txt"])
    t = [head("Work", "Unit", "Linux: beta 4", "PostgreSQL", "beta 3", "Windows: beta 4", "PostgreSQL", "with its default sync")]
    for k in n:
        if k in ("rss_mb", "hwm_mb", "idle_after_mb", "ram_old_kinds_mb", "disk_mb"):
            continue
        more = bool(RATE.search(k)); wk = "load" if k == "load_ms" else k
        t.append(row(wk, "/s" if more else "ms", more, [(n[k], p.get(k), b.get(k)), (w.get(("dt", wk)), w.get(("pg", wk)), w.get(("pgdefault", wk)))]))
    ram = {}
    for l in lines("windows/ram.txt"):
        k, v, *_ = l.split(); ram[k] = max(ram.get(k, 0), float(v))
    peak = lambda v: st.median(float(lines(f"linux/ram_{v}_{i}.txt")[-1]) for i in (1, 2, 3))
    t.append(row("RAM peak, this table", "MiB", False, [(n["ram_old_kinds_mb"], p["ram_old_kinds_mb"], b["ram_old_kinds_mb"]), (ram["dt"], ram["pg"], None)]))
    t.append(row("RAM peak, with the next table", "MiB", False, [(peak("new"), peak("pg"), None), (ram["dt-kinds"], ram["pg-kinds"], None)]))
    t.append(row("Disk", "MiB", False, [(n["disk_mb"], p["disk_mb"], b["disk_mb"]), (w[("dt", "disk")], w[("pg", "disk")], None)]))
    out["server"] = "\n".join(t)
    kn, kp, kj = (linux("kinds", v) for v in ("new", "pg", "jem"))
    w = windows(["kinds_dt.txt", "kinds_pg.txt"])
    t = [head("Work", "Unit", "Linux: beta 4", "PostgreSQL", "Windows: beta 4", "PostgreSQL")]
    for k in kn:
        more = bool(RATE.search(k))
        t.append(row(k, "/s" if more else "ms", more, [(kn[k], kp.get(k)), (w.get(("dt", k)), w.get(("pg", k)))]))
    out["kinds"] = "\n".join(t)
    n["ram_whole_run"], j["ram_whole_run"] = peak("new"), peak("jem")
    t = [head("Work", "Unit", "glibc", "jemalloc")]
    for a, c in (n, j), (kn, kj):
        for k in a:
            if k in c and a[k] and abs(c[k] / a[k] - 1) > 0.05 and k not in ("rss_mb", "hwm_mb", "order_pk_limit", "index_newest_20", "index_offset_2000"):
                more = bool(RATE.search(k))
                t.append(row(k, "MiB" if k.endswith("_mb") or k.startswith("ram") else "/s" if more else "ms", more, [(a[k], c[k])]))
    out["jemalloc"] = "\n".join(t)
    # 32 scenarios
    def har(f):
        o = {}
        for l in lines(f):
            c = [x.strip() for x in l.split("|")]
            if len(c) > 9 and re.match(r"[\d.]+ ms", c[3]):
                o[c[2]] = (float(c[3].split()[0]), float(c[4].split()[0]), f"{c[6].split()[0]} / {c[7].split()[0]}", f"{c[8].split()[0]} / {c[9].split()[0]}")
        return o
    n, b, w = har("linux/harness_new.md"), har("linux/harness_b3.md"), har("windows/harness.md")
    t = ["| Scenario, ms | Linux: beta 4 | SQLite | beta 3 | Windows: beta 4 | SQLite | RAM peak MiB, Linux (ours / SQLite) | Disk MiB, Linux (ours / SQLite) |\n|---|---:|---:|---:|---:|---:|---:|---:|"]
    for k, x in n.items():
        r = row(k, "", False, [(x[0], x[1], b[k][0]), w[k][:2]]).replace(" |  | ", " | ", 1)
        t.append(r + f" {x[2]} | {x[3]} |")
    out["scenarios"] = "\n".join(t)
    out["behind"] = {name: [k for k, x in o.items() if x[0] > x[1] * 1.02] for name, o in (("linux", n), ("windows", w))}

    def scen(v):
        o = {}
        for i in 1, 2, 3:
            for r in json.loads((H / f"linux/scen_{v}_{i}.json").read_text())["results"]:
                for side in "dt", "pg18":
                    if isinstance(r.get(side, {}).get("qps"), (int, float)):
                        o.setdefault((r["scenario"], side), []).append(r[side]["qps"])
        return {k: st.median(x) for k, x in o.items()}
    n, b = scen("new"), scen("b3")
    t = ["| Scenario, per second | beta 4 | PostgreSQL | beta 3 |\n|---|---:|---:|---:|"]
    for (s, side), x in n.items():
        if side == "dt":
            t.append(row(s, "", True, [(x, n.get((s, "pg18")), b[(s, "dt")])]).replace(" |  | ", " | ", 1))
    out["fifteen"] = "\n".join(t)
    return out


if __name__ == "__main__":
    for k, v in tables().items():
        print(f"## {k}\n{v}\n")
