#!/usr/bin/env python3
"""Renders the benchmark tables in docs/RESULTS.md from results/raw/*.jsonl.

Repeated runs of the same configuration are summarised by their median (per metric), so a
single noisy run on the shared machine does not decide a number. Usage:

    scripts/report.py > /tmp/tables.md
"""
import json
import statistics
import sys
from collections import defaultdict
from pathlib import Path

RAW = Path(__file__).resolve().parent.parent / "results" / "raw"


def load(name):
    p = RAW / f"{name}.jsonl"
    if not p.exists():
        return []
    out = []
    for line in p.read_text().splitlines():
        line = line.strip()
        if line.startswith("{"):
            out.append(json.loads(line))
    return out


def med(values):
    values = [v for v in values if v is not None]
    return statistics.median(values) if values else None


def fmt_us(us):
    if us is None:
        return "-"
    if us >= 1000:
        return f"{us / 1000:.2f} ms"
    if us >= 100:
        return f"{us:.0f} µs"
    if us >= 10:
        return f"{us:.1f} µs"
    return f"{us:.2f} µs"


def fmt_n(n):
    if n is None:
        return "-"
    if n >= 1e6:
        return f"{n / 1e6:.2f}M"
    if n >= 1e3:
        return f"{n / 1e3:.1f}K"
    return f"{n:.0f}"


def table(headers, rows):
    out = ["| " + " | ".join(headers) + " |", "|" + "|".join("---" for _ in headers) + "|"]
    out += ["| " + " | ".join(str(c) for c in r) + " |" for r in rows]
    return "\n".join(out)


def index_section():
    rows = []
    for r in load("index"):
        if r["bench"] != "query_latency":
            continue
        rows.append([
            r["kind"], fmt_n(r["n"]), r["query"], f'{r["mean_results"]:.1f}',
            fmt_us(r["indexed"]["mean_us"]), fmt_us(r["indexed"]["p99_us"]),
            fmt_us(r["linear_scan"]["mean_us"]), f'{r["speedup_mean"]:,.0f}x',
            f'{r["latency_reduction_pct"]:.3f}%', f'{r["mismatches"]}/{r["brute_queries"]}',
        ])
    builds = [[r["kind"], fmt_n(r["n"]), f'{r["bulk_load_s"]:.2f} s', r["height"]]
              for r in load("index") if r["bench"] == "index_build"]
    return (table(["data", "features", "query", "avg hits", "indexed mean", "indexed p99", "linear scan mean",
                   "speedup", "latency reduction", "mismatches"], rows)
            + "\n\nBulk load (STR, parallel):\n\n"
            + table(["data", "features", "build time", "tree height"], builds))


def scaling_section():
    rows = []
    for r in load("scaling"):
        if r["bench"] != "read_scaling":
            continue
        rows.append([r["threads"], "yes" if r["concurrent_writer"] else "no", fmt_n(r["reads_per_s"]),
                     fmt_us(r["latency"]["p50_us"]), fmt_us(r["latency"]["p99_us"]),
                     fmt_n(r["writes_per_s"]) if r["concurrent_writer"] else "-"])
    return table(["reader threads", "writer running", "reads/s", "p50", "p99", "writes/s"], rows)


def grouped(records, key):
    g = defaultdict(list)
    for r in records:
        g[key(r)].append(r)
    return g


def http_rows(records, label):
    rows = {}
    for k, rs in grouped(records, lambda r: (r["kind"], r["workload"], r.get("window"), r["output"])).items():
        rows[k] = {
            "qps": med([r["qps"] for r in rs]),
            "p50": med([r["latency"]["p50_us"] for r in rs]),
            "p99": med([r["latency"]["p99_us"] for r in rs]),
            "p999": med([r["latency"]["p999_us"] for r in rs]),
            "runs": len(rs),
            "errors": sum(r.get("errors", 0) for r in rs),
        }
    return rows


def describe(k):
    workload, window, output = k[-3:]
    w = {"bbox": f"window {window:.0f}", "knn": "10-NN", "intersects": f"intersects polygon ~{window:.0f}",
         "within-distance": f"within {window / 2:.0f}", "get": "get by id"}.get(workload, workload)
    return f"{w} ({output})"


def http_section():
    ours = http_rows([r for r in load("http") if r["bench"] == "http_query"], "sdbd")
    pg = http_rows([r for r in load("postgis") if r["bench"] == "postgis_query"], "postgis")
    rows = []
    for k, o in sorted(ours.items(), key=lambda kv: (kv[0][0], kv[0][1], kv[0][2] or 0, kv[0][3])):
        p = pg.get(k)
        rows.append([
            k[0], describe(k), fmt_n(o["qps"]), fmt_us(o["p50"]), fmt_us(o["p99"]), fmt_us(o["p999"]),
            fmt_n(p["qps"]) if p else "-", fmt_us(p["p99"]) if p else "-",
            f'{o["qps"] / p["qps"]:.1f}x' if p and p["qps"] else "-", o["runs"],
        ])
    return table(["data", "query", "sdbd req/s", "p50", "p99", "p99.9", "PostGIS req/s", "PostGIS p99", "throughput ratio",
                  "runs"], rows)


def sweep_section():
    recs = load("sweep")
    if not recs:
        return "(not run)"
    best = {}
    rows = []
    for k, rs in grouped(recs, lambda r: (r["workload"], r.get("window"), r["output"], r["conns"])).items():
        o = [r for r in rs if r["bench"] == "http_query"]
        p = [r for r in rs if r["bench"] == "postgis_query"]
        rows.append([describe(k[:3]), k[3], fmt_n(med([r["qps"] for r in o])), fmt_us(med([r["latency"]["p99_us"] for r in o])),
                     fmt_n(med([r["qps"] for r in p])), fmt_us(med([r["latency"]["p99_us"] for r in p]))])
        for sys_, rr in (("sdbd", o), ("postgis", p)):
            q = med([r["qps"] for r in rr])
            if q and q > best.get((k[:3], sys_), (0, 0))[0]:
                best[(k[:3], sys_)] = (q, k[3])
    rows.sort(key=lambda r: (r[0], r[1]))
    summary = []
    for q in sorted({k for (k, _) in best}):
        (a, ca), (b, cb) = best.get((q, "sdbd"), (0, 0)), best.get((q, "postgis"), (0, 1))
        summary.append([describe(q), f"{fmt_n(a)} @ {ca}", f"{fmt_n(b)} @ {cb}", f"{a / b:.1f}x" if b else "-"])
    return (table(["query", "clients", "sdbd req/s", "sdbd p99", "PostGIS req/s", "PostGIS p99"], rows)
            + "\n\nBest of each system (peak throughput and the client count that reached it):\n\n"
            + table(["query", "sdbd best", "PostGIS best", "ratio"], summary))


def other_sections():
    out = []
    ingest = [r for r in load("ingest") if r["bench"] == "http_ingest"]
    if ingest:
        out.append("### Ingest\n\n" + table(
            ["data", "features", "batch", "clients", "seconds", "features/s", "batch p99"],
            [[r["kind"], fmt_n(r["written"]), r["batch"], r["conns"], f'{r["seconds"]:.1f}', fmt_n(r["features_per_s"]),
              fmt_us(r["batch_latency"]["p99_us"])] for r in ingest]))
    pgload = [r for r in load("postgis") if r["bench"] == "postgis_load"]
    if pgload:
        out.append("PostGIS load of the same data: " + "; ".join(
            f'{fmt_n(r["n"])} rows COPY {r["copy_s"]:.1f} s + GiST index {r["gist_index_s"]:.1f} s' for r in pgload))
    rec = [r for r in load("recovery") if "recover_total_ms" in r]
    if rec:
        out.append("### Recovery (restart with the ingested data)\n\n" + table(
            ["run", "features", "parallel streams", "Postgres stream", "index build + total", "process start to ready"],
            [[r["run"], fmt_n(r["features"]), r["streams"], f'{r["stream_ms"] / 1000:.2f} s',
              f'{r["recover_total_ms"] / 1000:.2f} s', f'{r["start_to_ready_ms"] / 1000:.2f} s'] for r in rec]))
    mixed = [r for r in load("mixed") if r["bench"] == "http_mixed"]
    if mixed:
        out.append("### Mixed reads and writes\n\n" + table(
            ["write fraction", "reads/s", "read p50", "read p99", "writes/s", "write p50", "write p99"],
            [[r["write_fraction"], fmt_n(r["reads_per_s"]), fmt_us(r["read_latency"]["p50_us"]),
              fmt_us(r["read_latency"]["p99_us"]), fmt_n(r["writes_per_s"]), fmt_us(r["write_latency"]["p50_us"]),
              fmt_us(r["write_latency"]["p99_us"])] for r in mixed]))
    ver = [r for r in load("verify") if r["bench"] == "postgis_verify"]
    if ver:
        out.append("### Agreement with PostGIS\n\n" + table(
            ["data", "query", "queries", "avg results", "mismatches"],
            [[r["kind"], describe((r["workload"], r["window"], "ids")).replace(" (ids)", ""), r["queries"],
              f'{r["mean_results"]:.1f}', r["mismatches"]] for r in ver]))
    chaos = load("chaos")
    if chaos:
        w = [r for r in chaos if r["bench"] == "chaos_write"]
        s = [r for r in chaos if r["bench"] == "chaos_summary"]
        v = [r for r in chaos if r["bench"] == "chaos_verify"]
        ready = sorted(r["ready_ms"] for r in chaos if r["bench"] == "chaos_restart")
        if w and s and v:
            out.append("### Crash test\n\n" + table(
                ["duration", "sdbd SIGKILLs", "Postgres crashes", "acknowledged writes", "lost", "restart to ready p50"],
                [[f'{s[-1]["seconds"]} s', s[-1]["sdbd_sigkills"], s[-1]["postgres_crashes"],
                  f'{w[-1]["acked_writes"]:,}', v[-1]["lost_acknowledged"],
                  f'{ready[len(ready) // 2]} ms' if ready else "-"]]))
    return "\n\n".join(out)


def main():
    sections = [
        ("Index vs linear scan (in process)", index_section),
        ("Read scaling (in process)", scaling_section),
        ("HTTP throughput and latency vs PostGIS", http_section),
        ("Concurrency sweep", sweep_section),
    ]
    for title, f in sections:
        print(f"### {title}\n")
        print(f())
        print()
    print(other_sections())


if __name__ == "__main__":
    sys.exit(main())
