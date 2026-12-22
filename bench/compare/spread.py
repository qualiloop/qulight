"""Per-run numbers and their spread for repeated runs written by series.sh.

usage: python bench/compare/spread.py <results dir>
Reads <dir>/<stack>-<n>.json (one JSON object per line, from run.sh) and prints, per stack,
one line per run and then the median with the lowest and highest value of each number.
"""

import json
import pathlib
import statistics
import sys

KEYS = [
    ("ready_s", "start to ready (s)", 1),
    ("idle_mib", "RAM idle, mean (MiB)", 1),
    ("idle_cpu", "CPU idle, mean (% of one core)", 1),
    ("load_peak_mib", "RAM under load, peak (MiB)", 1),
    ("load_mean_mib", "RAM under load, mean (MiB)", 1),
    ("load_cpu", "CPU under load, mean (% of one core)", 0),
    ("late_mib", "RAM in the 15 minutes after, mean (MiB)", 1),
    ("taken", "spans taken", 0),
    ("failed", "requests refused after retries", 0),
    ("send_s", "seconds to send", 0),
    ("rate", "spans a second taken", 0),
    ("stored", "count after the load", 0),
    ("disk", "disk, all volumes (bytes)", 0),
    ("per_span", "disk per span (bytes)", 0),
    ("disk_alloc", "disk, blocks in use (bytes)", 0),
    ("per_span_alloc", "disk per span, blocks in use (bytes)", 0),
    ("tempo_idle_mib", "Tempo container alone, RAM idle (MiB)", 1),
    ("tempo_load_peak_mib", "Tempo container alone, RAM under load, peak (MiB)", 1),
    ("tempo_load_mean_mib", "Tempo container alone, RAM under load, mean (MiB)", 1),
    ("tempo_late_mib", "Tempo container alone, RAM after, mean (MiB)", 1),
    ("samples_idle", "docker stats samples, idle", 0),
    ("samples_load", "docker stats samples, load", 0),
]


def load(p):
    steps = {}
    for line in p.read_text(encoding="utf-8").splitlines():
        if line.strip():
            o = json.loads(line)
            steps[o["step"]] = o
    return steps


def numbers(r):
    ld = r["load"]
    send = ld.get("send") or {}
    stored = r["disk"].get("count") or ld.get("stored_count")
    disk = sum(r["disk"]["volumes"].values())
    alloc = sum((r["disk"].get("volumes_allocated") or {}).values()) or None
    # Jaeger's receiver counter also counts a few spans that are not ours, so its disk is
    # divided by the spans taken instead.
    per = send.get("span_equivalents") if r["start"]["stack"].startswith("jaeger") else stored
    def tempo(step, k):
        c = r[step]["memory"]["containers"].get("plcmp-tempo-tempo-1")
        return c[k] if c else None

    return {
        "tempo_idle_mib": tempo("idle", "mean_mib"),
        "tempo_load_peak_mib": tempo("load", "peak_mib"),
        "tempo_load_mean_mib": tempo("load", "mean_mib"),
        "tempo_late_mib": tempo("late", "mean_mib"),
        "ready_s": r["start"]["ready_secs"],
        "idle_mib": r["idle"]["memory"]["total"]["mean_mib"],
        "idle_cpu": r["idle"]["memory"]["total_cpu_pct"]["mean"],
        "load_peak_mib": ld["memory"]["total"]["peak_mib"],
        "load_mean_mib": ld["memory"]["total"]["mean_mib"],
        "load_cpu": ld["memory"]["total_cpu_pct"]["mean"],
        "late_mib": r["late"]["memory"]["total"]["mean_mib"],
        "taken": send.get("span_equivalents"),
        "failed": send.get("requests_failed"),
        "send_s": send.get("secs"),
        "rate": send.get("spans_per_s"),
        "stored": stored,
        "disk": disk,
        "per_span": round(disk / per) if (per and disk) else None,
        "disk_alloc": alloc,
        "per_span_alloc": round(alloc / per) if (per and alloc) else None,
        "samples_idle": r["idle"]["memory"]["samples"],
        "samples_load": ld["memory"]["samples"],
    }


def main(d):
    d = pathlib.Path(d)
    runs = {}
    for p in sorted(d.glob("*-[0-9].json")):
        stack, n = p.stem.rsplit("-", 1)
        r = load(p)
        if "disk" not in r:
            print(f"{p.name}: incomplete, left out", file=sys.stderr)
            continue
        runs.setdefault(stack, []).append((n, numbers(r)))
    summary = {}
    for stack, rs in runs.items():
        print(f"## {stack} ({len(rs)} runs)\n")
        print("| | " + " | ".join(f"run {n}" for n, _ in rs) + " | median | low to high |")
        print("|---" * (len(rs) + 3) + "|")
        summary[stack] = {}
        for k, label, nd in KEYS:
            if k.startswith("tempo_") and not stack.startswith("tempo"):
                continue
            vals = [x[k] for _, x in rs]
            ok = [v for v in vals if v is not None]
            med = statistics.median(ok) if ok else None
            summary[stack][k] = {"median": med, "low": min(ok) if ok else None,
                                 "high": max(ok) if ok else None, "runs": vals}
            f = lambda v: "n/a" if v is None else f"{v:,.{nd}f}"
            print(f"| {label} | " + " | ".join(f(v) for v in vals)
                  + f" | {f(med)} | {f(min(ok)) if ok else 'n/a'} to {f(max(ok)) if ok else 'n/a'} |")
        print()
    (d / "spread.json").write_text(json.dumps(summary, indent=1), encoding="utf-8")


if __name__ == "__main__":
    main(sys.argv[1])
