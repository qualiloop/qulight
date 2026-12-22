"""Backfill the generated TSV over loopback OTLP/HTTP in batches."""
import os
from http.client import HTTPConnection
from itertools import islice
import json
import time
import sys

client = HTTPConnection("127.0.0.1", int(os.environ["OO_PORT"]), timeout=120)
n = 0
limit = int(sys.argv[1]) if len(sys.argv)>1 else 10_000_000
# Smooth bursts of new traces. A delayed request must not trigger a catch-up burst.
rate = int(sys.argv[2]) if len(sys.argv) > 2 else 20_000
if rate <= 0:
    raise ValueError("rate must be positive")
with open('corpus.tsv') as f:
    while n < limit:
        started = time.monotonic()
        rows = []
        for line in islice(f, min(1000, limit - n)):
            tid, t, prompt = line.rstrip().split('\t')
            # All three fields come from corpus.py. They are plain ASCII with no special characters.
            rows.append('{"traceId":"%s","spanId":"%s","name":"chat","kind":3,'
                        '"startTimeUnixNano":"%s000000","endTimeUnixNano":"%d000000",'
                        '"attributes":[{"key":"input.value","value":{"stringValue":"%s"}},'
                        '{"key":"llm.token_count.prompt","value":{"intValue":"38"}},{"key":"llm.token_count.completion","value":{"intValue":"0"}},'
                        '{"key":"llm.model_name","value":{"stringValue":"synthetic"}},'
                        '{"key":"openinference.span.kind","value":{"stringValue":"LLM"}}]}'
                        % (tid, tid[16:], t, int(t)+50, prompt))
        assert rows
        body = ('{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name",'
                '"value":{"stringValue":"demo"}}]},"scopeSpans":[{"scope":{"name":"manual"},'
                '"spans":[' + ','.join(rows) + ']}]}]}')
        for attempt in range(60):
            client.request('POST', '/api/default/v1/traces', body, {'Content-Type':'application/json','Authorization':os.environ['AUTH']})
            r=client.getresponse()
            payload=r.read()
            if r.status != 429:
                break
            time.sleep(1)
        if r.status != 200 or json.loads(payload or b'{}').get('partialSuccess', {}).get('rejectedSpans',0) not in (0, '0'):
            raise RuntimeError((n,r.status,"OTLP rejected"))
        n += len(rows)
        time.sleep(max(0, len(rows)/rate - (time.monotonic()-started)))
        if n % 500000 == 0:
            print(time.time(), n, flush=True)
