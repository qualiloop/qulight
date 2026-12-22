"""Verify IDs and print median, nearest rank p95 and peak RSS for 30 hits."""
import json
import math
import statistics
from export import EXPECTED, ROOT, peers, qulight


def show(label, rows):
    if rows.keys() != EXPECTED.keys():
        raise ValueError(f'{label}: incomplete queries')
    times = sorted(ms for ms, _, _ in rows.values())
    if not all(0 < t < math.inf for t in times):
        raise ValueError('Invalid elapsed time')
    p95 = times[math.ceil(len(times) * .95) - 1]
    rss = [kib for _, kib, _ in rows.values()]
    peak = f'{max(rss)/1024:.2f} MiB' if all(rss) else 'separate stack measurement'
    print(f'{label:16} n={len(times)} median={statistics.median(times):.2f} ms '
          f'p95={p95:.2f} ms peak={peak}')


def stack_summary():
    samples = [json.loads(line) for line in (ROOT/'stack.jsonl').read_text().splitlines()]
    timings = [json.loads(line) for line in (ROOT/'langfuse.jsonl').read_text().splitlines()]
    if (not samples or samples[0]['at'] > timings[0]['timestamp']
            or samples[-1]['at'] < timings[-1]['timestamp']):
        raise ValueError('Missing stack measurements during the query run')
    rss = max(row['rss_kib'] for row in samples) / 1024
    working = max(row['working_set_kib'] for row in samples) / 1024
    volumes = (ROOT/'langfuse-volumes.txt').read_text().splitlines()
    allocated = sum(int(line.split()[1]) for line in volumes) / 1024
    parts = (ROOT/'langfuse-tables.tsv').read_text().splitlines()
    query_tables = sum(int(line.split()[2]) for line in parts
                       if line.split()[0] in {'events_full', 'events_core'}) / 1024**2
    print(f'  Stack over {len(samples)} samples including the negative control: '
          f'summed RSS {rss:.2f} MiB, working set {working:.2f} MiB')
    print(f'  Allocated {allocated:.2f} MiB across {len(volumes)} volumes, '
          f'active parts of the two query tables {query_tables:.2f} MiB')


if __name__ == '__main__':
    for key, spec in json.loads((ROOT/'storage.json').read_text()).items():
        show(spec['tool'], qulight() if key == 'qulight' else peers(ROOT/(key+'.jsonl')))
        if key == 'langfuse':
            stack_summary()
        elif key != 'qulight':
            kib = int((ROOT/(key+'.disk')).read_text().splitlines()[0])
            if kib != spec['disk_kib']:
                raise ValueError('Storage evidence differs for ' + key)
            print(f'  Allocated disk {kib/1024:.2f} MiB')
