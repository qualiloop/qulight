"""Verify the native OpenObserve store and exercise the same 30 fragments and absent control."""
import json
import os
import re
import sys
import time
from pathlib import Path

from measure import START, END, RAW, fetch

DAY = 86400
COUNT = int(os.environ.get('COUNT', 10_000_000))


def query(sql, start=START, end=END):
    body = {'query': dict(sql=sql, start_time=start * 1000000, end_time=end * 1000000,
                          size=20, **{'from': 0})}
    data, ms = fetch('/api/default/_search?type=traces&use_cache=false', body, os.environ['AUTH'])
    if (data.get('is_partial') is not False or data.get('function_error')
            or data.get('result_cache_ratio', 0) or len(data['hits']) != data['total']):
        raise RuntimeError('Partial, cached or failed result')
    return data['hits'], ms


def verify():
    # One day at a time to bound the memory for COUNT(DISTINCT).
    proof = []
    for day in range(30):
        first, last = COUNT * day // 30, COUNT * (day + 1) // 30
        n = last - first
        start = START + DAY * day
        sql = ('SELECT count(*) AS n, count(DISTINCT trace_id) AS ids, '
               'count(gen_ai_input_messages) AS prompts, min(_timestamp) AS first_ts, '
               'max(_timestamp) AS last_ts FROM "default"')
        rows, _ = query(sql, start, start + DAY - 1)
        expected = dict(n=n, ids=n, prompts=n, first_ts=start*1000000,
                        last_ts=start*1000000+(n-1)*200000)
        if rows != [expected]:
            raise ValueError((day, expected, rows[:1]))
        proof.append(dict(day=day, **expected))
    rows, _ = query('SELECT count(*) AS n FROM "default"')
    if rows != [{'n': COUNT}]:
        raise ValueError('Total rows differ')
    (RAW/'openobserve-proof.json').write_text(json.dumps(proof, indent=2)+'\n')
    print('Verified', COUNT, 'span rows, 30 daily distinct counts, prompt counts and time bounds')


def measure(local=False):
    expected = [line.split() for line in Path('expected.txt').read_text().splitlines()]
    if len(expected) != 30 or len(set(q for _, q in expected)) != 30:
        raise ValueError('Invalid expected.txt')
    order = [15, 0, 29] + [i for i in range(30) if i not in (0, 15, 29)]
    if not local:
        proc = Path('/proc') / os.environ['PIDS']
        if (proc/'comm').read_text().strip() != 'openobserve':
            raise ValueError('Expected the OpenObserve process')
        def rss(key):
            return next(int(l.split()[1]) for l in (proc/'status').read_text().splitlines()
                        if l.startswith(key+':'))
    with (RAW/('local-check.txt' if local else 'openobserve.jsonl')).open('x') as fh:
        for tid, q in [expected[i] for i in order] + [(None, 'zqxjvkw')]:
            if not re.fullmatch(r'[a-zA-Z0-9]+', q):
                raise ValueError('Invalid fragment')
            sql = ('SELECT trace_id,span_id,start_time,end_time,operation_name FROM "default" '
                   f"WHERE gen_ai_input_messages ILIKE '%{q}%'")
            if not local:
                idle = rss('VmRSS')
                (proc/'clear_refs').write_text('5\n')
            hits, ms = query(sql)
            ids = [row['trace_id'] for row in hits]
            if ids != ([tid] if tid else []):
                raise ValueError(('Unexpected matches', q, ids))
            if local:
                print(q, len(ids), file=fh)
                continue
            record = dict(query=q, expected=tid, actual=ids, time_ms=ms, before_kib=idle,
                          peak_kib=rss('VmHWM'), timestamp=int(time.time()))
            print(json.dumps(record), file=fh, flush=True)
            print(q, ms, len(ids), record['peak_kib'], flush=True)
    print('Checked 30 known matches and one absent control')


if __name__ == '__main__':
    if sys.argv[1] == 'verify':
        verify()
    elif sys.argv[1] in ('check', 'time'):
        measure(sys.argv[1] == 'check')
    else:
        raise ValueError('Use verify, check or time')
