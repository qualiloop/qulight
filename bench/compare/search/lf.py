"""One synthetic OTLP control + deterministic search fixture for Langfuse v4.101.0."""
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import urlencode
from datetime import datetime, timezone

START = '2026-11-19T00:00:00Z'
END = '2026-12-19T00:00:00Z'
SEED_TIME = '2026-12-19T00:03:00Z'
SEED_MS = 1797638580000
SEED_ID = 'abcde123abcde123abcde123abcde123'
TOKEN = 'u278afeHBWfgX43aHMpks7w3'
TERM = TOKEN[9:17]
SEED_INPUT = 'Please check the response for request ' + TOKEN + ' in the latest batch of customer orders. Summarize the outcome.'
PATH = '/api/public/v2/observations'
RAW = Path('raw')
PROJECT = 'demo'


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def api(path, payload=None):
    auth = os.environ['AUTH']
    require(re.fullmatch(r'Basic [A-Za-z0-9+/=]+', auth), 'invalid local auth format')
    cmd = ['curl', '-q', '-sS', '--noproxy', '*', '--max-time', '180',
           '-w', '\n%{http_code} %{time_total}', '--config', '-']
    if payload:
        cmd += ['-H', 'Content-Type: application/json',
                '--data-binary', json.dumps(payload, separators=(',', ':'))]
    cmd += [os.environ['BASE'] + path]
    r = subprocess.run(cmd, text=True, input='header = "Authorization: ' + auth + '"\n',
                       capture_output=True)
    require(r.returncode == 0, 'curl exit ' + str(r.returncode))
    body, info = r.stdout.rsplit('\n', 1)
    status, seconds = info.split()
    require(status in ('200','201','202','204'), 'HTTP ' + status)
    return json.loads(body or '{}'), round(float(seconds) * 1_000_000)


def control():
    data = {'input.value': SEED_INPUT, 'openinference.span.kind': 'LLM',
            'llm.model_name': 'synthetic'}
    span = {'traceId': SEED_ID, 'spanId': SEED_ID[-16:], 'name': 'chat', 'kind': 3,
            'startTimeUnixNano': str(SEED_MS * 1000000),
            'endTimeUnixNano': str((SEED_MS + 50)*1000000),
            'attributes': [{'key': key, 'value': {'stringValue': value}}
                           for key, value in data.items()]}
    return {'resourceSpans': [{'resource': {'attributes': [
        {'key':'service.name','value':{'stringValue':'synthetic'}}]},
        'scopeSpans': [{'scope': {'name': 'manual'}, 'spans': [span]}]}]}


def seed():
    require(datetime.fromtimestamp(SEED_MS/1000, timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ') == SEED_TIME,
            'bad control timestamp')
    obj, _ = api('/api/public/otel/v1/traces', control())
    require(not int(obj.get('partialSuccess', {}).get('rejectedSpans',0)), 'OTLP rejected control')
    print('OTLP control accepted')


def search(term, start=START, end=END, inspect=False):
    opts = {'limit':20, 'fromStartTime':start, 'toStartTime':end,
            'fields':'core,basic,io' if inspect else 'core,basic',
            # v4.101 requires a matches predicate alongside contains. All generated
            # prompts include the word request, so it removes no candidate rows.
            'filter':json.dumps([{'type':'string','column':'input','operator':'matches','value':'request'},
                                 {'type':'string','column':'input','operator':'contains','value':term}],
                                separators=(',',':'))}
    pages = []
    rows = []
    seen = set()
    while True:
        obj, us = api(PATH + '?' + urlencode(opts))
        require(isinstance(obj.get('data'),list) and isinstance(obj.get('meta'),dict), 'bad response')
        rows.extend(obj['data'])
        pages.append(us)
        cursor = obj['meta'].get('cursor')
        if not cursor:
            break
        require(cursor not in seen and len(seen)<2000, 'stalled cursor')
        seen.add(cursor)
        opts['cursor'] = cursor
    return rows, pages


def check():
    rows,_ = search(TERM, END, '2026-12-19T00:06:00Z', True)
    require(len(rows)==1, 'input substring control failed, results='+str(len(rows)))
    row = rows[0]
    require(row.get('traceId') == SEED_ID and row.get('id') == SEED_ID[-16:] and
            row.get('projectId') == PROJECT and SEED_INPUT in row.get('input',''), 'wrong indexed control')
    print('control found by interior fragment', TERM, 'with exact trace and span IDs')


def ident(x):
    require(re.fullmatch('[A-Za-z_][A-Za-z_0-9]*', x), 'invalid column')
    return chr(96) + x + chr(96)


def sql():
    # The projection is introspected from system.columns, excluding derived columns.
    cols = [c for c in sys.stdin.read().splitlines() if c]
    require({'trace_id','span_id','input','start_time','end_time','project_id','metadata_values'} <= set(cols),
            'unexpected events_full schema')
    repl = {
        'trace_id':'c.tid', 'span_id':'right(c.tid,16)',
        'start_time':"fromUnixTimestamp64Milli(c.ms, 'UTC')",
        'end_time':"fromUnixTimestamp64Milli(c.ms + 50, 'UTC')",
        'input':"replaceAll(s.input, '"+SEED_INPUT+"', c.prompt)",
        'metadata_values':"arrayMap(v -> replaceAll(v, '"+SEED_INPUT+"', c.prompt), s.metadata_values)",
        'blob_storage_file_path':"''",
        'event_bytes':"toUInt64(greatest(0, toInt64(s.event_bytes)+toInt64(length(c.prompt))-"+str(len(SEED_INPUT))+"))",
    }
    names = ', '.join(map(ident,cols))
    select = ', '.join(repl.get(c,'s.'+ident(c)) for c in cols)
    print("INSERT INTO events_full ("+names+") SELECT "+select+
          " FROM input('tid String, ms Int64, prompt String') AS c CROSS JOIN "
          "(SELECT "+names+" FROM events_full WHERE project_id = 'demo' "
          "AND start_time = fromUnixTimestamp64Milli("+str(SEED_MS)+", 'UTC') "
          "AND trace_id = '"+SEED_ID+"' LIMIT 1) AS s FORMAT TabSeparated")


def expected():
    checks = [line.split() for line in Path('expected.txt').read_text().splitlines()]
    require(len(checks)==30 and len({q for tid,q in checks})==30,'expected 30 unique terms')
    for tid, q in checks:
        require(re.fullmatch('[0-9a-f]{32}',tid) and re.fullmatch('[A-Za-z0-9]{8}',q),'unexpected fixture')
    return [checks[i] for i in [15,0,29]+[j for j in range(30) if j not in (15,0,29)]]+[(None,'zqxjvkw')]


def measure():
    targets=expected()
    dest=RAW/'langfuse.jsonl'
    previous=[json.loads(x) for x in dest.read_text().splitlines()] if dest.exists() else []
    for r,(tid,q) in zip(previous,targets):
        require(r['query']==q and r['actual']==([tid] if tid else []),'prior mismatch in raw output')
    procs=[Path('/proc')/p for p in os.environ.get('PIDS','').split()]
    def rss(key):
        return sum(int(line.split()[1]) for p in procs for line in
                   (p/'status').read_text().splitlines() if line.startswith(key+':'))
    with dest.open('a') as fh:
        for tid,q in targets[len(previous):]:
            idle=rss('VmRSS')
            for p in procs:
                (p/'clear_refs').write_text('5\n')
            rows,us=search(q)
            ids=[r['traceId'] for r in rows]
            out=dict(query=q,expected=tid,actual=ids,time_ms=sum(us)/1000,pages=len(us),
                     page_us=us,before_kib=idle,peak_kib=rss('VmHWM'),timestamp=int(time.time()))
            print(json.dumps(out),file=fh,flush=True)
            print(q,out['time_ms'],len(ids),len(us),out['peak_kib'],flush=True)
            require(ids==([tid] if tid else []),'unexpected IDs')
            require(all(r.get('id')==tid[-16:] and r.get('projectId')==PROJECT for r in rows),
                    'unexpected span or project')


if __name__=='__main__':
    {'seed':seed,'check':check,'sql':sql,'measure':measure}[sys.argv[1]]()
