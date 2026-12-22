"""Time one local HTTP request at a time and check every result against the generator."""
import json
import os
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import urlencode

START = 20776 * 86400
END = START + 30 * 86400
ISO = ['2026-11-19T00:00:00Z', '2026-12-19T00:00:00Z']
RAW = Path("raw")
MODE = sys.argv[1] if len(sys.argv) > 1 else None
TIMEOUT = 180
BASE = os.environ.get('BASE', '')


def fetch(path, body=None, auth=''):
    # Do not include credentials in command arguments or result archives.
    cmd = ['curl', '-q', '--noproxy', '*', '-sS', '--max-time', str(TIMEOUT), '-o', '-',
           '-w', '\n%{http_code} %{time_total}', '--config', '-', BASE + path]
    if body:
        cmd += ['-H', 'Content-Type: application/json', '--data-binary', json.dumps(body)]
    cfg = f'header = "Authorization: {auth}"' if auth else ''
    result = subprocess.run(cmd, input=cfg, text=True, capture_output=True)
    if result.returncode:
        raise RuntimeError('curl exit ' + str(result.returncode))
    answer, info = result.stdout.rsplit('\n', 1)
    status, duration = info.split()
    if status != '200':
        raise RuntimeError('HTTP ' + status)
    return json.loads(answer), round(1000*float(duration), 3)


def setup():
    global auth, project
    auth = os.environ.get("AUTH", "")
    if MODE == 'phoenix':
        r, _ = fetch('/graphql', {'query': '{projects(first:10){edges{node{id name}}}}'}, auth)
        project, = [e['node']['id'] for e in r['data']['projects']['edges'] if e['node']['name'] == "default"]


def search(q):
    if MODE == 'phoenix':
        body = {'query': """query Find($id: ID!, $cond: String!) {
          node(id:$id) { ... on Project {
            spans(first:20, filterCondition:$cond,
              timeRange:{start:"2026-11-19T00:00:00Z", end:"2026-12-19T00:00:00Z"}) {
              pageInfo{hasNextPage} edges { node { name startTime endTime context {traceId spanId} } }
            }
          }}
        }""", 'variables': {'id': project, 'cond': f'"{q}" in input.value'}}
        obj, ms = fetch('/graphql', body, auth)
        if obj.get('errors'):
            raise ValueError(str(obj['errors'][0]['message'])[:300])
        spans = obj['data']['node']['spans']
        assert not spans['pageInfo']['hasNextPage']
        return ms, [e['node']['context']['traceId'] for e in spans['edges']]
    if MODE == 'tempo':
        params = dict(q='{ span.input.value =~ "(?i).*'+q+'.*" }', start=START, end=END, limit=20)
        obj, ms = fetch('/api/search?' + urlencode(params))
        metrics = obj.get('metrics', {})
        if not metrics.get('totalBlocks') or not metrics.get('totalJobs') or metrics['totalJobs'] != metrics.get('completedJobs'):
            raise ValueError("incomplete search " + str(metrics))
        if Path('tempo-proof.json').exists():
            proof = json.loads(Path('tempo-proof.json').read_text())
            if int(metrics['totalBlocks']) != proof['blocks'] or int(metrics.get('totalBlockBytes',0)) != proof['size']:
                raise ValueError("block set changed " + str(metrics))
        return ms, [t['traceID'].zfill(32) for t in obj.get('traces', [])]
    if MODE == 'qulight':
        obj, ms = fetch('/api/v1/traces?' + urlencode(dict(q=q,limit=20,**{'from':ISO[0],'to':ISO[1]})))
        assert not obj.get('next_cursor') and not obj.get('partial')
        return ms, [t['trace_id'] for t in obj['data']]
    raise ValueError(MODE)


if __name__ == '__main__':
    expected = [line.split() for line in Path('expected.txt').read_text().splitlines()]
    assert len(expected) == 30
    setup()
    order = [15, 0, 29] + [i for i in range(30) if i not in (0,15,29)]
    pid = [Path('/proc')/p for p in os.environ.get('PIDS','').split()]
    def rss(key):
        return sum(int(line.split()[1]) for p in pid for line in (p/'status').read_text().splitlines() if line.startswith(key+':'))
    output = RAW / (MODE+'.jsonl')
    done = set()
    if output.exists():
        for row in output.read_text().splitlines():
            record = json.loads(row)
            if record['actual'] != ([record['expected']] if record['expected'] else []):
                raise ValueError("Review the previous mismatch before resuming")
            done.add(record['query'])
    with output.open('a') as fh:
        for i in order + [-1]:
            tid, q = expected[i] if i != -1 else (None,'zqxjvkw')
            if q in done:
                continue
            idle = rss('VmRSS')
            for p in pid:
                (p/'clear_refs').write_text('5\n')
            ms, ids = search(q)
            r = dict(query=q, expected=tid, actual=ids, time_ms=ms, before_kib=idle,
                     peak_kib=rss('VmHWM'), timestamp=int(time.time()))
            print(json.dumps(r), file=fh, flush=True)
            print(q, ms, len(ids), r['peak_kib'],flush=True)
            if ids != ([tid] if tid else []):
                raise ValueError("unexpected result IDs")
