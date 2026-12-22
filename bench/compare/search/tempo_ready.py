"""Check the isolated Tempo backend and both month boundaries before timing.

Run from the corpus directory with read access to the /var/tempo bind mount:
    venv/bin/python tempo_ready.py /path/to/tempo-data 10000000
"""
import json
import os
import sys
import time
from pathlib import Path
from urllib.parse import urlencode
from urllib.request import urlopen

BASE = os.environ.get("BASE", "http://127.0.0.1:28602")
START = 20776 * 86400
END = START + 30 * 86400


def get(path):
    with urlopen(BASE + path, timeout=60) as response:
        return response.read().decode()


def verify(path, count):
    metrics = {}
    for line in get('/metrics').splitlines():
        if not line or line.startswith('#'):
            continue
        name, value = line.rsplit(None, 1)
        if name.startswith('tempodb_backend_objects_total') and 'status="live"' not in name:
            continue
        metrics[name.split('{')[0]] = float(value)
    blocks = [json.loads(p.read_text()) for p in (path/'blocks'/'single-tenant').glob('*/meta.json')]
    proof = dict(objects=sum(b['totalObjects'] for b in blocks),
                 size=sum(b['size'] for b in blocks), blocks=len(blocks),
                 indexed=int(metrics.get('tempodb_backend_objects_total', 0)),
                 received=int(metrics.get('tempo_distributor_spans_received_total', 0)),
                 created=int(metrics.get('tempo_live_store_traces_created_total', 0)),
                 live=int(metrics.get('tempo_live_store_live_traces', -1)),
                 complete=int(metrics.get('tempo_live_store_blocks_completed_total', -1)),
                 flushed=int(metrics.get('tempo_live_store_local_blocks_flushed_total', -1)),
                 listed=int(metrics.get('tempodb_blocklist_length', 0)))
    if any(proof[k] > count for k in ('received', 'created')):
        raise ValueError('Unexpected extra traces. Start with a fresh volume: '+str(proof))
    if not (proof['objects'] == proof['indexed'] == proof['received'] == proof['created'] == count and
            proof['blocks'] == proof['listed'] > 0 and
            proof['complete'] == proof['flushed'] > 0 and proof['live'] == 0):
        raise RuntimeError(proof)
    # These exact-ID queries avoid a text scan before the timed runs.
    with open('corpus.tsv', 'rb') as corpus:
        first = corpus.readline()
        corpus.seek(-512, 2)
        last = corpus.read().splitlines()[-1]
    for row in (first, last):
        tid, start_ms, _ = row.decode().split('\t')
        query = dict(q='{ trace:id = "' + tid + '" }', start=START, end=END, limit=20)
        result = json.loads(get('/api/search?' + urlencode(query)))
        hits = result.get('traces', [])
        m = result.get('metrics', {})
        if not (len(hits) == 1 and hits[0]['traceID'].zfill(32) == tid and
                hits[0]['startTimeUnixNano'] == start_ms + '000000' and
                m.get('completedJobs') == m.get('totalJobs', 0) > 0 and
                m.get('totalBlocks') == proof['blocks'] and int(m.get('totalBlockBytes',0)) == proof['size']):
            raise RuntimeError((tid, m, proof))
    proof.update(first=first.decode().split()[0], last=last.decode().split()[0])
    return proof


if __name__ == '__main__':
    folder = Path(sys.argv[1])
    count = int(sys.argv[2]) if len(sys.argv) > 2 else 10_000_000
    deadline = time.monotonic() + 600
    while True:
        try:
            ready = verify(folder, count)
            Path('tempo-proof.json').write_text(json.dumps(ready, indent=2)+'\n')
            print(json.dumps(ready), flush=True)
            break
        except (RuntimeError, OSError) as pending:
            print("Waiting for backend:", pending, flush=True)
            if time.monotonic() > deadline:
                raise
            time.sleep(5)
