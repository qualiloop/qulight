"""Summarise `docker stats` samples written by run.sh.

Input lines: unix_ts,container,"used / limit",cpu%. Output: one JSON object with the
stack total (sum of its containers per sample) and each container, in MiB: mean, peak,
and CPU mean and peak in percent of one core.
"""

import json
import re
import sys
from collections import defaultdict

UNITS = {"B": 1, "KiB": 1024, "MiB": 1024**2, "GiB": 1024**3, "kB": 1e3, "MB": 1e6, "GB": 1e9}


def mib(text: str) -> float:
    m = re.match(r"\s*([\d.]+)\s*([A-Za-z]+)", text)
    if not m:
        return 0.0
    return float(m.group(1)) * UNITS.get(m.group(2), 1) / 1024**2


def main(path: str) -> None:
    per = defaultdict(list)
    cpu = defaultdict(list)
    total = defaultdict(float)
    total_cpu = defaultdict(float)
    with open(path, encoding="utf-8") as f:
        for line in f:
            parts = line.strip().split(",")
            if len(parts) < 4:
                continue
            ts, name, mem, c = parts[0], parts[1], parts[2], parts[3]
            used = mib(mem.split("/")[0])
            pc = float(c.rstrip("%") or 0)
            per[name].append(used)
            cpu[name].append(pc)
            total[ts] += used
            total_cpu[ts] += pc

    def stat(v):
        return {
            "mean_mib": round(sum(v) / len(v), 1) if v else None,
            "peak_mib": round(max(v), 1) if v else None,
        }

    out = {
        "samples": len(total),
        "total": stat(list(total.values())),
        "total_cpu_pct": {
            "mean": round(sum(total_cpu.values()) / len(total_cpu), 1) if total_cpu else None,
            "peak": round(max(total_cpu.values()), 1) if total_cpu else None,
        },
        "containers": {
            n: {**stat(v), "cpu_mean_pct": round(sum(cpu[n]) / len(cpu[n]), 1)}
            for n, v in sorted(per.items())
        },
    }
    print(json.dumps(out))


if __name__ == "__main__":
    main(sys.argv[1])
