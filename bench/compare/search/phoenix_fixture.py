"""Expand one verified Phoenix 23.2 fixture row on an offline, disposable SQLite volume."""
import glob
import sqlite3
import time
from itertools import islice
from datetime import datetime, timezone

db = sqlite3.connect(glob.glob('/mnt/data/*.db')[0])
tr = db.execute('SELECT * FROM traces').fetchmany(2)
sp = db.execute('SELECT * FROM spans').fetchmany(2)
assert len(tr) == len(sp) == 1 and tr[0][0:2] == sp[0][0:2] == (1, 1)
assert len(tr[0]) == 7 and len(sp[0]) == 17
assert sp[0][8].count('Please check') == 1
# Only set these on the throwaway, offline database. Restore its journal mode before use.
journal = db.execute('pragma journal_mode').fetchone()[0]
db.execute('pragma journal_mode=OFF')
db.execute('pragma locking_mode=EXCLUSIVE')
with open('/seed/corpus.tsv', encoding='ascii') as src:
    first, _, orig = next(src).rstrip().split('\t')
    assert first == tr[0][2] and orig in sp[0][8] and first.endswith(sp[0][2])
    # Build secondary indexes once, using the exact definitions from the empty instance.
    indexes = db.execute("SELECT name,sql FROM sqlite_master WHERE type='index' AND tbl_name in ('traces','spans') AND sql IS NOT NULL").fetchall()
    db.execute('pragma cache_size=-1800000')
    db.execute('pragma temp_store=FILE')
    db.execute('pragma synchronous=OFF')
    with db:
        for name, _ in indexes:
            db.execute('DROP INDEX "' + name + '"')
    db.execute("BEGIN")
    n = 1
    stamp = ''
    while True:
        traces, spans = [], []
        for line in islice(src, 50000):
            tid, t, prompt = line.rstrip().split('\t')
            n += 1
            assert int(tid[16:], 16) == n
            if stamp != t[:-3]:
                stamp = t[:-3]
                prefix = datetime.fromtimestamp(int(stamp), timezone.utc).strftime('%Y-%m-%d %H:%M:%S.')
            a, b = prefix + t[-3:] + '000', prefix + f'{int(t[-3:])+50:03}000'
            traces.append((n, 1, tid, a, b, None, tr[0][-1]))
            spans.append((n, n, tid[16:], *sp[0][3:6], a, b, sp[0][8].replace(orig, prompt), *sp[0][9:]))
        if not traces:
            break
        db.executemany('INSERT INTO traces VALUES (?,?,?,?,?,?,?)', traces)
        db.executemany('INSERT INTO spans VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)', spans)
        if n % 500000 <= 1:
            print(time.time(), n, flush=True)
    assert n == 10000000
    db.commit()
    for name, sql in indexes:
        print('index', name, flush=True)
        db.execute(sql)
    db.commit()
    assert not db.execute('pragma foreign_key_check').fetchone()
    for table in ('traces','spans'):
        assert db.execute('select count(*) from '+table).fetchone()[0] == n
    db.execute('pragma journal_mode=' + journal)
    db.close()
    print('fixture ready', n)
