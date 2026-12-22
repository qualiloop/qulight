"""Prints the measured comparison table from one run per stack as Markdown.

usage: python bench/compare/table.py [results dir]   (default bench/compare/results/laptop)
"""

import json
import pathlib
import sys

HERE = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else pathlib.Path(__file__).parent / "results" / "laptop")
STACKS = ["qulight", "phoenix", "jaeger", "tempo", "langfuse"]
NAMES = {
    "qulight": "Qulight Observability",
    "phoenix": "Arize Phoenix",
    "jaeger": "Jaeger v2",
    "tempo": "Grafana Tempo",
    "langfuse": "Langfuse v4",
}


def load(stack):
    p = HERE / f"{stack}.json"
    if not p.exists():
        return None
    steps = {}
    for line in p.read_text(encoding="utf-8").splitlines():
        if line.strip():
            o = json.loads(line)
            steps[o["step"]] = o
    return steps


def fmt(v, nd=0):
    if v is None:
        return "not measured"
    return f"{v:,.{nd}f}"


def row(s, r, images):
    img = sum(i["content_bytes"] for i in images.get(s, [])) / 1e6
    ld = r["load"]
    send = ld.get("send") or {}
    stored = r["disk"].get("count") or ld.get("stored_count")
    disk = sum(r["disk"]["volumes"].values())
    return {
        "stack": NAMES[s],
        "containers": r["start"]["containers"],
        "images_mb": img,
        "ready_s": r["start"]["ready_secs"],
        "idle_mib": r["idle"]["memory"]["total"]["mean_mib"],
        "load_peak_mib": ld["memory"]["total"]["peak_mib"],
        "load_mean_mib": ld["memory"]["total"]["mean_mib"],
        "after_mean_mib": r["late"]["memory"]["total"]["mean_mib"],
        "load_cpu_mean_pct": ld["memory"]["total_cpu_pct"]["mean"],
        "sent": 100003,
        "delivered": send.get("span_equivalents"),
        "failed_requests": send.get("requests_failed"),
        "send_secs": send.get("secs"),
        "delivered_per_s": send.get("spans_per_s"),
        "stored": stored,
        "disk_bytes": disk,
        "disk_per_span": disk / stored if (stored and disk) else None,
    }


def main():
    images = json.loads((HERE / "images.json").read_text(encoding="utf-8"))
    rows = [row(s, r, images) for s in STACKS if (r := load(s)) and "disk" in r]
    out = sys.stdout
    out.write(
        "| | Containers | Images (MB) | Start to ready (s) | RAM idle (MiB) | RAM under load, peak / mean (MiB) | RAM after load (MiB) | Spans taken (of 100,003) | Spans a second taken | Disk per span (B) |\n"
        "|---|---|---|---|---|---|---|---|---|---|\n"
    )
    for r in rows:
        disk = fmt(r["disk_per_span"]) if r["disk_bytes"] else "none, in memory"
        out.write(
            f"| {r['stack']} | {r['containers']} | {fmt(r['images_mb'], 1)} | {fmt(r['ready_s'], 1)} | "
            f"{fmt(r['idle_mib'], 1)} | {fmt(r['load_peak_mib'], 1)} / {fmt(r['load_mean_mib'], 1)} | "
            f"{fmt(r['after_mean_mib'], 1)} | {fmt(r['delivered'])} | {fmt(r['delivered_per_s'])} | {disk} |\n"
        )
    out.write("\n")
    for r in rows:
        out.write(json.dumps(r) + "\n")


if __name__ == "__main__":
    main()
