// Sends one synthetic session of many turns with large unique text (by default 120 turns of
// about 100 KiB, over the 8 MiB page bound of a session view), to try session paging in the
// UI and the API. Node 22 or newer, no packages. The server must take data without a key.
//
//   node crates/qulight-ui/tests/big-session.mjs [base url] [turns] [KiB per turn]
const base = process.argv[2] || 'http://127.0.0.1:4318';
const turns = Number(process.argv[3] || 120);
const kb = Number(process.argv[4] || 100);
const words = 'alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar papa quebec romeo sierra tango uniform victor whiskey xray yankee zulu'.split(' ');
let seed = 7;
const rnd = () => { seed = (seed * 1103515245 + 12345) % 2147483648; return seed / 2147483648; };
const text = (n, tag) => {
  const out = [`Turn ${tag}.`];
  let len = 0;
  while (len < n) { const w = words[Math.floor(rnd() * words.length)] + Math.floor(rnd() * 100000); out.push(w); len += w.length + 1; }
  return out.join(' ');
};
const hex = (n) => Array.from({ length: n }, () => Math.floor(rnd() * 16).toString(16)).join('');
const kv = (k, v) => ({ key: k, value: typeof v === 'number' ? { intValue: String(v) } : { stringValue: v } });
const session = 'qa-big-session-' + hex(8);
const now = Date.now() * 1e6;
const start = now - turns * 60e9;
let sent = 0;
for (let b = 0; b < turns; b += 10) {
  const spans = [];
  for (let t = b; t < Math.min(turns, b + 10); t++) {
    const s = start + t * 60e9;
    spans.push({
      traceId: hex(32), spanId: hex(16), name: 'chat gpt-4o-mini', kind: 3,
      startTimeUnixNano: String(s), endTimeUnixNano: String(s + 2e9),
      attributes: [
        kv('gen_ai.operation.name', 'chat'), kv('gen_ai.provider.name', 'openai'),
        kv('gen_ai.request.model', 'gpt-4o-mini'), kv('gen_ai.response.model', 'gpt-4o-mini'),
        kv('gen_ai.usage.input_tokens', 20000 + t), kv('gen_ai.usage.output_tokens', 800),
        kv('session.id', session), kv('gen_ai.conversation.id', session), kv('user.id', 'qa-user'),
        kv('gen_ai.input.messages', JSON.stringify([{ role: 'user', parts: [{ type: 'text', content: text(kb * 1024, 'U' + t) }] }])),
        kv('gen_ai.output.messages', JSON.stringify([{ role: 'assistant', parts: [{ type: 'text', content: text(2048, 'A' + t) }], finish_reason: 'stop' }])),
      ],
    });
  }
  const body = { resourceSpans: [{ resource: { attributes: [kv('service.name', 'qa-big')] }, scopeSpans: [{ scope: { name: 'qa' }, spans }] }] };
  const r = await fetch(base + '/v1/traces', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });
  if (!r.ok) { console.error('status', r.status, await r.text()); process.exit(1); }
  sent += spans.length;
}
console.log('sent', sent, 'spans in session', session);
