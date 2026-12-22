// Sends a volume corpus from `qulight-corpus volume --format pb` to a Qulight
// Observability server, for the browser test and for trying the UI with data.
// Node 22 or newer, no packages.
//
//   node crates/qulight-ui/tests/load-corpus.mjs <corpus dir> [base url] [connections]

import { readFileSync, existsSync } from 'node:fs';

const [dir, base = 'http://127.0.0.1:4318', conns = '8'] = process.argv.slice(2);
if (!dir) {
  console.error('usage: node load-corpus.mjs <corpus dir> [base url] [connections]');
  process.exit(2);
}

/** The requests in a file of length-delimited protobuf messages. */
function* frames(buf) {
  let i = 0;
  while (i < buf.length) {
    let len = 0;
    let shift = 0;
    let b;
    do {
      b = buf[i++];
      len += (b & 0x7f) * 2 ** shift;
      shift += 7;
    } while (b & 0x80);
    yield buf.subarray(i, i + len);
    i += len;
  }
}

async function send(signal) {
  const file = `${dir}/${signal}.pb`;
  if (!existsSync(file)) return { signal, requests: 0, failed: 0 };
  const it = frames(readFileSync(file));
  let requests = 0;
  let failed = 0;
  const worker = async () => {
    for (let f = it.next(); !f.done; f = it.next()) {
      const r = await fetch(`${base}/v1/${signal}`, {
        method: 'POST',
        headers: { 'content-type': 'application/x-protobuf', ...(process.env.QULIGHT_KEY ? { 'x-api-key': process.env.QULIGHT_KEY } : {}) },
        body: f.value,
      });
      await r.arrayBuffer();
      requests++;
      if (!r.ok && ++failed <= 3) console.error(`${signal}: HTTP ${r.status}`);
    }
  };
  await Promise.all(Array.from({ length: Number(conns) }, worker));
  return { signal, requests, failed };
}

const t = Date.now();
const out = [];
for (const s of ['traces', 'logs', 'metrics']) out.push(await send(s));
console.log(JSON.stringify({ results: out, seconds: (Date.now() - t) / 1000 }));
process.exit(out.some((r) => r.failed) ? 1 : 0);
