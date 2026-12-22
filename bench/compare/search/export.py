"""Write validated single-hit timings to stdout for the search study."""
import csv
import hashlib
import json
import math
from pathlib import Path
import sys

ROOT = Path(__file__).parent / "results"
EXPECTED = {q: tid for tid,q in (row.split() for row in (ROOT/'queries.txt').read_text().splitlines())}
if len(EXPECTED) != 30 or len(set(EXPECTED.values())) != 30:
    raise ValueError('Expected 30 distinct probe/trace pairs')


def qulight():
    data = {}
    negative = 0
    group = 0
    for line in (ROOT/'qulight.log').read_text().splitlines():
        if line.startswith('check-normal idle='):
            group += 1
        if group != 2 or not line.startswith('check-normal '):
            continue
        _, q, *fields = line.split()
        if q == 'zqxjvkw':
            control = dict(field.split('=', 1) for field in fields)
            if (control['hits'], control['complete'], control['pages'], control['ids']) != ('0', 'yes', '1', 'e3b0c44298fc'):
                raise ValueError('Invalid Qulight negative control')
            negative += 1
        if q not in EXPECTED:
            continue
        f = dict(field.split('=', 1) for field in fields)
        signature = hashlib.sha256(f'"trace_id":"{EXPECTED[q]}"\n'.encode()).hexdigest()[:12]
        if q in data or f['ids'] != signature or f['complete'] != 'yes' or f['hits'] != '1' or f['pages'] != '1':
            raise ValueError(f'Invalid Qulight probe {q}')
        data[q] = (round(float(f['first'])*1000, 3), int(f['hwm']), EXPECTED[q])
    if negative != 1:
        raise ValueError("Expected exactly one Qulight negative control")
    return data


def peers(file):
    data = {}
    negative = 0
    for line in file.read_text().splitlines():
        r = json.loads(line)
        q = r['query']
        if not 0 < r['time_ms'] < math.inf:
            raise ValueError(f'Invalid {file.stem} timing')
        if file.stem == 'langfuse':
            if not (r['pages'] == len(r['page_us']) and sum(r['page_us']) / 1000 == r['time_ms']):
                raise ValueError(f'Invalid page total for {q}')
        elif r['peak_kib'] <= 0:
            raise ValueError(f'Missing process RSS for {file.stem}')
        if q == 'zqxjvkw' and r['actual'] == [] and r['expected'] is None:
            negative += 1
            continue
        if q in data or q not in EXPECTED or r['expected'] != EXPECTED[q] or r['actual'] != [EXPECTED[q]]:
            raise ValueError(f'Invalid {file.stem} probe {q}')
        data[q] = r['time_ms'], r['peak_kib'] or '', r['actual'][0]
    if negative != 1:
        raise ValueError(f'Expected exactly one {file.stem} negative control')
    return data


def emit():
    rows = []
    specs = json.loads((ROOT/'storage.json').read_text())
    for key,spec in specs.items():
        data = qulight() if key == 'qulight' else peers(ROOT/(key+'.jsonl'))
        if data.keys() != EXPECTED.keys():
            raise ValueError('Missing queries for ' + key)
        for q in sorted(data):
            ms, rss, tid = data[q]
            rows.append([spec['tool'],spec['version'],q,f'{ms:.3f}',rss,spec['disk_kib'],
                         EXPECTED[q],tid,spec['storage_scope']])
    out = csv.writer(sys.stdout,lineterminator='\n')
    out.writerow(['tool','version','fragment','elapsed_ms','peak_rss_kib','disk_kib','expected_id','returned_id','storage_scope'])
    out.writerows(rows)


if __name__ == '__main__':
    emit()
