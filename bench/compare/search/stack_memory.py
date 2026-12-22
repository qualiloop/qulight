"""Sample the simultaneous aggregate RSS of a disposable multi-container stack."""
import json
import pathlib
import subprocess
import sys
import time

P = pathlib.Path
stack = sys.argv[1:]
if not stack or not all(n.startswith('qlc-lf-') for n in stack):
    raise ValueError("Supply the fixture's Langfuse container names")
groups = []
for name in stack:
    pid = subprocess.check_output(['docker','inspect','-f','{{.State.Pid}}',name],text=True).strip()
    cg = (P('/proc') / pid / 'cgroup').read_text().strip().split('::')[-1]
    if not cg.startswith('/') or cg == '/':
        raise ValueError("Expected a dedicated cgroup v2 path")
    groups.append(P('/sys/fs/cgroup') / cg[1:])
with P('raw/stack.jsonl').open('w') as out:
    while not P('measurement.finished').exists():
        rss = working = 0
        for group in groups:
            mem = {line.split()[0]: int(line.split()[1]) for line in (group/'memory.stat').read_text().splitlines()}
            working += max(0,int((group/'memory.current').read_text())-mem['inactive_file'])
            for pid in (group/'cgroup.procs').read_text().splitlines():
                try:
                    rss += sum(int(line.split()[1]) for line in (P('/proc')/pid/'status').read_text().splitlines() if line.startswith('VmRSS:'))
                except (FileNotFoundError,ProcessLookupError):
                    pass
        print(json.dumps(dict(at=time.time(),rss_kib=rss,working_set_kib=working//1024)), file=out,flush=True)
        time.sleep(.1)
