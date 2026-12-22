// Checks how the web UI groups a session into turns, on session views from the API, and how
// it reads queries, copies cells, writes numbers and builds the span tree.
// Run by `cargo test -p qulight-ingest --test it web_ui::` (which serves the coding-agent
// fixtures in testdata/corpus and writes their views to a file), or by hand:
//
//   node crates/qulight-ui/tests/turns.test.mjs views.json
//
// views.json: [{ "name": ..., "turns": <expected turns>, "view": <GET /api/v1/sessions/{id}> }].
// No packages; app.js exports its turn functions when loaded outside a browser.

import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
const app = require(fileURLToPath(new URL('../assets/app.js', import.meta.url)));
const cases = JSON.parse(readFileSync(process.argv[2], 'utf8'));
const failures = [];
const near = (a, b) => Math.abs(a - b) <= 1e-9 * Math.max(1, Math.abs(b));

for (const { name, turns: want, view } of cases) {
  const turns = app.turnsOf(view);
  const fail = (m) => failures.push(name + ': ' + m);
  if (turns.length !== want) fail(`${turns.length} turns, want ${want}`);
  turns.forEach((x, i) => { if (!x.prompt) fail(`turn ${i + 1} shows "Prompt not recorded"`); });
  // Joining traces must not count anything twice or lose it.
  const s = view.session;
  const cost = turns.reduce((a, x) => a + x.t.cost_usd, 0);
  const calls = turns.reduce((a, x) => a + x.t.llm_call_count, 0);
  const input = turns.reduce((a, x) => a + x.t.usage.input_tokens, 0);
  if (!near(cost, s.cost_usd)) fail(`turn costs add up to ${cost}, session ${s.cost_usd}`);
  if (calls !== s.llm_call_count) fail(`turn model calls add up to ${calls}, session ${s.llm_call_count}`);
  if (input !== s.usage.input_tokens) fail(`turn input tokens add up to ${input}, session ${s.usage.input_tokens}`);
  // Every span lands in exactly one turn.
  const placed = app.turnGroups(view).reduce((a, g) => a + g.spans.length, 0);
  if (placed !== view.spans.length) fail(`${placed} spans in turns, view has ${view.spans.length}`);
  console.log(`${name}: ${view.traces.length} traces, ${turns.length} turns, prompts: ${turns.map((x) => JSON.stringify(x.prompt.slice(0, 40))).join(', ')}`);
}

// Copied rows: nothing from a trace may start a formula in a spreadsheet.
for (const [v, want] of [
  ['=HYPERLINK("http://x","y")', '\'=HYPERLINK("http://x","y")'], ['+1+1', "'+1+1"], ['-2+3', "'-2+3"], ['@SUM(1)', "'@SUM(1)"],
  ['\t\n=1+1', "' =1+1"], ['"=1+1"', '\'"=1+1"'], ['＝1+1', "'＝1+1"],
  ['a\tb\n=1', 'a b =1'], ['gpt-5', 'gpt-5'], ['$0.12', '$0.12'], ['', ''],
]) if (app.safeCell(v) !== want) failures.push(`safeCell(${JSON.stringify(v)}) is ${JSON.stringify(app.safeCell(v))}, want ${JSON.stringify(want)}`);

// Text that names a built-in property is text, not a filter.
for (const q of ['constructor:x', '__proto__:x']) {
  const got = app.parseQuery(q);
  if (got.q !== q) failures.push(`parseQuery(${q}) is ${JSON.stringify(got)}`);
}

const same = (what, got, want) => { if (JSON.stringify(got) !== JSON.stringify(want)) failures.push(`${what} is ${JSON.stringify(got)}, want ${JSON.stringify(want)}`); };

same('unpriced call', app.costText({cost_usd: 0, cost_call_count: 1, unpriced_count: 1}, true), 'Missing usage or price');
same('free call', app.costText({cost_usd: 0, cost_call_count: 1, unpriced_count: 0}), '$0');
same('no tokens', app.priceCoverage({flags:['missing_usage'], cost_usd:null}), 'No token usage reported');
same('no rate', app.priceCoverage({flags:['no_price'], cost_usd:null}), 'No matching rate');
same('rates', app.rateText({source:'computed',from:'m',usd_per_million:{table:'custom',input:0.125,output:1}}), 'custom table / m / $0.125 input, $1 output per million tokens');
same('legacy cost and new unknown', app.costText({cost_usd: 1, pricing_incomplete: true, cost_call_count: 1, unpriced_count: 1}), '$1.00*');
same('mixed calls', app.priceCoverage({cost_usd: 0.1, cost_call_count: 3, unpriced_count: 1}), '2 of 3 calls priced');
same('old zero cost', app.priceCoverage({cost_usd: 0, cost_call_count: 0, usage: {input_tokens: 1}}), 'Price coverage unavailable');

// The formula bar writes a query that it reads back as the same filters.
for (const f of [
  { q: 'Hello, world' }, { q: 'Hello, "world" C:\\tmp' },
  { model: 'a "b" c' }, { service: 'x"y' }, { model: 'a\\, b' }, { q: 'say "hi" there' }, { q: 'x model:"a b"' }, { agent: 'support bot', status: 'error', min_cost: '0.1' },
  { q: 'refund', q_all: 'order 12,a\\, b', q_not: 'test', q_regex: 'id-\\d+,x"y' }, { q_not: 'a b' }, { q: 'x', q_regex: '(?i)a\\,b' },
]) same('queryText and parseQuery of ' + JSON.stringify(f), app.parseQuery(app.queryText(new URLSearchParams(f))), f);

// Stacked text conditions: typed, split, and taken out one at a time.
same('parseQuery stacks texts', app.parseQuery('refund text:"order 1" not:test not:"a, b" regex:"x+"'), { q: 'refund', q_all: 'order 1', q_not: 'test,a\\, b', q_regex: 'x+' });
same('splitList', app.splitList('a\\,b, c,,d'), ['a,b', 'c', 'd']);
same('joinList', app.joinList(['a,b', 'c']), 'a\\,b,c');
const dropped = (p, k, v) => String(app.dropFilter(new URLSearchParams(p), k, v));
same('dropping q keeps the next text', dropped('q=a&q_all=b,c&trace=x', 'q', 'a'), 'q=b&q_all=c');
same('dropping one of q_not', dropped('q_not=a,b%5C,c', 'q_not', 'a'), 'q_not=b%5C%2Cc');
same('dropping the last of q_regex', dropped('q_regex=a&model=m', 'q_regex', 'a'), 'model=m');
same('dropping a custom range', dropped('from=1&to=2&model=m', 'from', ''), 'model=m');

// Whole-word search (q_match=word, the word index): typed as word:, read back, and gone
// with its text.
for (const f of [{ q: 'time out', q_match: 'word' }, { q: 'refund', q_match: 'word', q_all: 'late,a\\, b' }, { q_match: 'contains', q: 'x' }]) {
  same('queryText and parseQuery of ' + JSON.stringify(f), app.parseQuery(app.queryText(new URLSearchParams(f))), f);
}
same('parseQuery word:', app.parseQuery('refund word:timeout model:m'), { model: 'm', q: 'timeout', q_match: 'word', q_all: 'refund' });
same('parseQuery second word: is a contains text', app.parseQuery('word:a word:b'), { q: 'a', q_match: 'word', q_all: 'b' });
same('dropping the word text drops q_match', dropped('q=a&q_match=word&q_all=b', 'q', 'a'), 'q=b');
same('dropping another text keeps q_match', dropped('q=a&q_match=word&q_all=b', 'q_all', 'b'), 'q_match=word&q=a');
same('dropping a q_all text equal to q keeps q', dropped('q=a&q_match=word&q_all=a', 'q_all', 'a'), 'q_match=word&q=a');

// Short numbers round before they pick a unit, and a small cost is not shown as none.
for (const [n, want] of [[0, '0'], [999, '999'], [999.6, '1.0k'], [9960, '10k'], [999960, '1.0M'], [2.25e10, '23B'], [9e15, '9000T']]) same(`fmtCompact(${n})`, app.fmtCompact(n), want);
for (const [x, want] of [[0, '$0'], [1.5e-7, '<$0.0001'], [0.0045, '$0.0045'], [0.331, '$0.331'], [0.9999, '$1.00'], [1.5, '$1.50'], [9999.99, '$9,999.99'], [12345.67, '$12,346'], [2.25e10, '$23B']]) same(`fmtUsd(${x})`, app.fmtUsd(x), want);
for (const [x, want] of [[0, '$0'], [1.5e-7, '$0.00000015'], [10, '$10'], [15.39081988, '$15.39081988']]) same(`exactUsd(${x})`, app.exactUsd(x), want);
for (const [ms, want] of [[0, '0 ms'], [0.2, '<1 ms'], [999.7, '1.00 s'], [59990, '1m 0s'], [119700, '2m 0s'], [3599900, '1h 0m'], [47 * 3600e3, '47h 0m'], [75 * 3600e3, '3d 3h']]) same(`fmtDur(${ms})`, app.fmtDur(ms), want);

// A tool result carries only the call id; the title takes the tool name from the call.
same('toolNames', [...app.toolNames([{ parts: [{ type: 'tool_call', id: 'c1', name: 'get_weather' }, { type: 'text' }] }, { parts: [{ type: 'tool_result', id: 'c1' }] }]).entries()], [['c1', 'get_weather']]);

// The span tree: every span is in it once, however deep, also when spans are each other's
// parents (c hangs from the ring a, b).
const sp = (id, parent, start) => ({ trace_id: 't', span_id: id, parent_span_id: parent, name: id, start_unix_nano: String(start * 1e6), end_unix_nano: String(start * 1e6 + 1) });
const tree = (spans) => app.flatten(app.buildTree(spans).roots).map((n) => n.sp.span_id + n.depth);
same('a ring', tree([sp('c', 'a', 1), sp('a', 'b', 2), sp('b', 'a', 3), sp('self', 'self', 4), sp('root', null, 0)]).sort(), ['a0', 'b1', 'c1', 'root0', 'self0']);
same('an ordinary tree', tree([sp('x', null, 0), sp('z', 'x', 2), sp('y', 'x', 1), sp('y1', 'y', 5), sp('lost', 'gone', 3)]), ['x0', 'y1', 'y12', 'z1', 'lost0']);
const deep = tree(Array.from({ length: 50000 }, (_, i) => sp('s' + i + '.', i ? 's' + (i - 1) + '.' : null, i)));
same('50,000 spans deep', [deep.length, deep.at(-1)], [50000, 's49999.49999']);
for (const f of failures) console.error('FAIL ' + f);
process.exit(failures.length ? 1 : 0);
