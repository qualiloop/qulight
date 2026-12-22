// Headless browser smoke test of the web UI. No npm packages: it drives an installed
// Chrome, Chromium or Edge through the DevTools protocol with Node's built-in WebSocket
// (Node 22 or newer). Nothing is installed; the browser profile lives in a temporary folder
// that is deleted at the end.
//
//   node crates/qulight-ui/tests/browser.mjs http://127.0.0.1:4318 [screenshot dir]
//
// Needs a running server with some data (the synthetic corpus works). Checks every view in
// dark and light, the keyboard, that nothing breaks the Content-Security-Policy and that no
// request leaves the server; prints measurements as JSON. Set CHROME to the browser path if
// it is not found. Exit code 1 on any failure.

import { spawn } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync, mkdirSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const base = (process.argv[2] || 'http://127.0.0.1:4318').replace(/\/$/, '');
const shots = process.argv[3] || '';
const origin = new URL(base).origin;

function findBrowser() {
  const c = [
    process.env.CHROME,
    'C:/Program Files/Google/Chrome/Application/chrome.exe',
    'C:/Program Files (x86)/Google/Chrome/Application/chrome.exe',
    'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
    'C:/Program Files/Microsoft/Edge/Application/msedge.exe',
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    '/usr/bin/google-chrome', '/usr/bin/chromium', '/usr/bin/chromium-browser', '/usr/bin/microsoft-edge',
  ];
  const f = c.find((p) => p && existsSync(p));
  if (!f) throw new Error('no Chrome, Chromium or Edge found; set CHROME');
  return f;
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const failures = [];
const fail = (m) => { failures.push(m); console.error('FAIL ' + m); };

const profile = mkdtempSync(join(tmpdir(), 'qulight-ui-test-'));
const browser = spawn(findBrowser(), [
  '--headless=new', '--remote-debugging-port=0', '--user-data-dir=' + profile,
  '--no-first-run', '--no-default-browser-check', '--disable-extensions', '--disable-gpu',
  '--disable-background-networking', '--disable-sync', '--metrics-recording-only', '--mute-audio',
  '--window-size=1440,900', 'about:blank',
], { stdio: 'ignore' });

let ws;
let seq = 0;
const pending = new Map();
const listeners = [];
function send(method, params = {}, sessionId) {
  const id = ++seq;
  ws.send(JSON.stringify({ id, method, params, sessionId }));
  return new Promise((resolve, reject) => pending.set(id, { resolve, reject, method }));
}
function on(fn) { listeners.push(fn); }

async function cleanup(code) {
  try { if (ws) ws.close(); } catch { /* closed */ }
  browser.kill();
  await sleep(500);
  try { rmSync(profile, { recursive: true, force: true }); } catch { /* still locked */ }
  process.exit(code);
}

try {
  // The browser writes its port to DevToolsActivePort in the profile.
  let port;
  for (let i = 0; i < 100 && !port; i++) {
    await sleep(100);
    const f = join(profile, 'DevToolsActivePort');
    if (existsSync(f)) port = readFileSync(f, 'utf8').split('\n')[0];
  }
  if (!port) throw new Error('browser did not start');
  const ver = await (await fetch(`http://127.0.0.1:${port}/json/version`)).json();
  ws = new WebSocket(ver.webSocketDebuggerUrl);
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
  ws.onmessage = (m) => {
    const msg = JSON.parse(m.data);
    if (msg.id && pending.has(msg.id)) {
      const p = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) p.reject(new Error(p.method + ': ' + msg.error.message)); else p.resolve(msg.result);
    } else if (msg.method) for (const l of listeners) l(msg);
  };

  const { targetId } = await send('Target.createTarget', { url: 'about:blank' });
  const { sessionId: S } = await send('Target.attachToTarget', { targetId, flatten: true });
  const cmd = (m, p) => send(m, p, S);
  await cmd('Page.enable');
  await cmd('Runtime.enable');
  await cmd('Log.enable');
  await cmd('Network.enable');
  await cmd('Emulation.setDeviceMetricsOverride', { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false });

  const requests = new Map();
  // Every URL asked for, in order: the list requests of a step are the ones after its start.
  const urls = [];
  const listAsks = (from) => urls.slice(from).filter((u) => /\/api\/v1\/(traces|sessions|usage)\?/.test(u));
  let transferred = 0;
  let firstLoad = null;
  on((m) => {
    if (m.sessionId !== S) return;
    const p = m.params;
    if (m.method === 'Runtime.exceptionThrown') fail('page error: ' + (p.exceptionDetails.exception?.description || p.exceptionDetails.text));
    if (m.method === 'Runtime.consoleAPICalled' && p.type === 'error') fail('console error: ' + p.args.map((a) => a.value ?? a.description).join(' '));
    if (m.method === 'Log.entryAdded' && (p.entry.level === 'error' || /Content.Security.Policy/i.test(p.entry.text))) {
      // A key the test does not have is not an error: the API answers 401 only with auth on.
      if (!/status of 40[13]/.test(p.entry.text)) fail('browser log: ' + p.entry.text);
    }
    if (m.method === 'Network.requestWillBeSent') {
      requests.set(p.requestId, p.request.url);
      urls.push(p.request.url);
      if (!p.request.url.startsWith(origin) && !p.request.url.startsWith('data:') && !p.request.url.startsWith('blob:')) fail('request to another origin: ' + p.request.url);
    }
    if (m.method === 'Network.loadingFinished') transferred += p.encodedDataLength;
  });

  const evaluate = async (expr) => {
    const r = await cmd('Runtime.evaluate', { expression: expr, awaitPromise: true, returnByValue: true });
    if (r.exceptionDetails) throw new Error('evaluate: ' + (r.exceptionDetails.exception?.description || r.exceptionDetails.text));
    return r.result.value;
  };
  const waitFor = async (expr, ms = 60000) => {
    const t = Date.now();
    while (Date.now() - t < ms) {
      if (await evaluate(`!!(${expr})`)) return Date.now() - t;
      await sleep(50);
    }
    throw new Error('timed out waiting for ' + expr);
  };
  const key = async (k, code = k) => {
    const text = k.length === 1 ? k : undefined;
    const vk = { Enter: 13, Escape: 27 }[k] || k.toUpperCase().charCodeAt(0);
    await cmd('Input.dispatchKeyEvent', { type: 'keyDown', key: k, code, text, windowsVirtualKeyCode: vk });
    await cmd('Input.dispatchKeyEvent', { type: 'keyUp', key: k, code, windowsVirtualKeyCode: vk });
    await sleep(60);
  };
  const theme = (dark) => cmd('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: dark ? 'dark' : 'light' }] });
  const shot = async (name) => {
    if (!shots) return;
    mkdirSync(shots, { recursive: true });
    await sleep(250);
    const { data } = await cmd('Page.captureScreenshot', { format: 'png' });
    writeFileSync(join(shots, name + '.png'), Buffer.from(data, 'base64'));
  };
  const nav = async (hash) => { await evaluate(`location.hash = ${JSON.stringify(hash)}`); await sleep(50); };

  // First load: cold cache, measured.
  await theme(true);
  const t0 = Date.now();
  await cmd('Page.navigate', { url: base + '/#/traces' });
  await waitFor(`document.querySelector('.box tr[data-i]') || document.querySelector('.note') || document.querySelector('.err')`);
  const wall = Date.now() - t0;
  const perf = await evaluate(`(() => {
    const p = (n) => (performance.getEntriesByName(n)[0] || {}).startTime;
    const fcp = performance.getEntriesByType('paint').find((e) => e.name === 'first-contentful-paint');
    const nav = performance.getEntriesByType('navigation')[0];
    const res = performance.getEntriesByType('resource').filter((r) => !r.name.includes('/api/'));
    return { first_contentful_paint_ms: fcp && fcp.startTime, dom_content_loaded_ms: nav.domContentLoadedEventEnd,
      first_rows_ms: p('pl:list-rows'), page_transfer_bytes: nav.transferSize,
      asset_transfer_bytes: res.reduce((a, r) => a + r.transferSize, 0), lists: window.__pl.lists };
  })()`);
  firstLoad = { wall_ms: wall, ...perf };
  if (await evaluate(`!!document.querySelector('.err')`)) fail('traces list shows an error: ' + await evaluate(`document.querySelector('.err').textContent`));
  const hasData = await evaluate(`!!document.querySelector('.box tr[data-i]')`);
  if (!hasData) fail('no traces in the list (load some data first)');

  // Second load: everything but the page comes from the cache.
  const before = transferred;
  await cmd('Page.reload', {});
  await waitFor(`document.querySelector('.box tr[data-i]')`);
  const reloadAssets = await evaluate(`performance.getEntriesByType('resource').filter((r) => r.name.includes('/assets/')).map((r) => r.transferSize)`);
  const secondLoad = { transferred_bytes_all: transferred - before, asset_bytes: reloadAssets };

  // Keyboard on the list: j, k, Enter opens a trace, Escape comes back.
  // Nothing is selected on open; the first key shows the first row.
  if (await evaluate(`!!document.querySelector('.box tr[aria-selected="true"], .box .cur')`)) fail('a list just opened should show nothing selected');
  // Enter, Space and f act on the row under the cursor: while it is hidden they do nothing.
  const listUrl = await evaluate('location.hash');
  await key('Enter'); await key(' '); await key('f');
  if (await evaluate('location.hash') !== listUrl) fail('Enter on a list with no row marked should not open a row');
  if (await evaluate(`document.querySelectorAll('.box tr.ckd').length`) !== 0) fail('Space on a list with no row marked should not check a row');
  if (await evaluate(`!!document.querySelector('dialog[open]')`)) fail('f on a list with no row marked should not open a menu');
  await key('j');
  if (await evaluate(`document.querySelector('.box tr[data-i][aria-selected="true"]')?.dataset.i`) !== '0') fail('the first j should show the first row');
  await key('j'); await key('j'); await key('k');
  const sel = await evaluate(`document.querySelector('.box tr[data-i][aria-selected="true"]')?.dataset.i`);
  if (sel !== '1') fail('j j k should select row 1, got ' + sel);
  const listHash = await evaluate('location.hash');
  const tOpen = Date.now();
  await key('Enter');
  await waitFor(`location.hash.includes('trace=') && document.querySelector('.ov .box tr[data-i] .tl, .ov .convo')`);
  const traceOpenMs = Date.now() - tOpen;
  const traceHash = await evaluate('location.hash');
  const openedId = new URLSearchParams(traceHash.split('?')[1]).get('trace');
  if (!(await evaluate(`!!document.querySelector('.ov-in[role="dialog"][aria-modal="true"]') && document.getElementById('main').inert`))) fail('a trace should open as a modal overlay over the list');
  await key('j');
  await key('Escape');
  await waitFor(`location.hash === ${JSON.stringify(listHash)} && !document.querySelector('.ov')`, 5000).catch(() => fail('Escape should close the trace and go back to the list'));
  if (await evaluate(`document.querySelector('.box tr[data-i][aria-selected="true"]')?.dataset.i`) !== '1') fail('closing the trace should keep the row');
  await key('/');
  if (!(await evaluate(`document.activeElement && document.activeElement.id === 'search'`))) fail('/ should focus search');
  await key('Escape');

  // One target per row: the cursor is the row, never a cell, and no cell value goes to the
  // search box.
  if (await evaluate(`!!document.querySelector('.box td.cur') || !document.querySelector('.box tr.cur')`)) fail('a list should have a row cursor and no cell cursor');
  if (await evaluate(`document.getElementById('search').value`)) fail('a list row should not show a value in the search box');
  // One click anywhere on a row opens its trace; the browser's back closes it.
  await evaluate(`document.querySelector('.box tr[data-i="2"] td:last-child').click()`);
  await waitFor(`location.hash.includes('trace=')`, 5000).catch(() => fail('a click on a row should open its trace'));
  // In the overlay each field has its own copy button.
  await waitFor(`document.querySelector('.ov .totals .cp')`, 10000).catch(() => fail('the trace overlay should have copy buttons'));
  await evaluate('history.back()');
  await waitFor(`!document.querySelector('.ov')`, 5000).catch(() => fail('back should close the trace'));
  // The checkbox cell checks the row and does not open it.
  await evaluate(`document.querySelector('.box tr[data-i="1"] td.ck input').click()`);
  await sleep(300);
  if (await evaluate(`!!document.querySelector('.ov') || location.hash.includes('trace=')`)) fail('the checkbox should not open the trace');
  await evaluate(`document.querySelector('.box tr[data-i="1"] td.ck input').click()`);

  // Checkboxes: Space checks a row, the actions show, Clear unchecks.
  await evaluate(`document.querySelector('.box table').focus()`);
  await key(' ', 'Space');
  if (!(await evaluate(`document.querySelectorAll('.box tr.ckd').length === 1 && !document.querySelector('.act.sel').hidden`))) fail('Space should check the row and show the actions');
  if (!/Export/.test(await evaluate(`document.querySelector('.act.sel').textContent`))) fail('the actions should offer export');
  await evaluate(`[...document.querySelectorAll('.act.sel button')].find((b) => b.textContent === 'Clear').click()`);
  if (await evaluate(`document.querySelectorAll('.box tr.ckd').length`)) fail('Clear should uncheck every row');

  // The delete question has the focus on Close, so one Enter cannot delete. (Only the dry
  // run that counts is sent; Escape closes it.)
  await evaluate(`document.querySelector('.box tr[data-i="0"] td.ck input').click()`);
  await evaluate(`[...document.querySelectorAll('.act.sel button')].find((b) => b.textContent === 'Delete').click()`);
  await waitFor(`document.querySelector('dialog#delete-confirm[open]')`, 10000).catch(() => fail('Delete should ask first'));
  if (await evaluate(`document.activeElement && document.activeElement.textContent`) !== 'Close') fail('the delete question should focus Close, not Delete');
  await key('Escape');
  await waitFor(`!document.querySelector('dialog#delete-confirm')`, 5000).catch(() => fail('Escape should close the delete question'));
  await evaluate(`document.querySelector('.box tr[data-i="0"] td.ck input').click()`);

  // The app opens at / (no #/traces): opening a trace over the list and going back load
  // nothing but the trace.
  await cmd('Page.navigate', { url: base + '/' });
  await waitFor(`location.hash === '#/traces' && document.querySelector('.box tr[data-i]')`).catch(() => fail('/ should show the traces list at #/traces'));
  await sleep(500);
  let mark = urls.length;
  await evaluate(`document.querySelector('.box tr[data-i="2"] td:last-child').click()`);
  await waitFor(`location.hash.includes('trace=') && document.querySelector('.ov .totals')`, 10000).catch(() => fail('a click on a row at / should open its trace'));
  if (listAsks(mark).length) fail('opening a trace from / should not load the list again: ' + listAsks(mark).join(' '));
  mark = urls.length;
  await evaluate('history.back()');
  await waitFor(`!document.querySelector('.ov')`, 5000).catch(() => fail('back should close the trace opened from /'));
  await sleep(500);
  if (listAsks(mark).length) fail('back from a trace opened at / should not load the list again: ' + listAsks(mark).join(' '));
  if (await evaluate(`document.querySelector('.box tr[data-i][aria-selected="true"]')?.dataset.i`) !== '2') fail('back from a trace opened at / should keep the row');

  // Another view and back: the list comes back as it was (checked row too), not loaded again.
  await evaluate(`document.querySelector('.box tr[data-i="1"] td.ck input').click()`);
  await nav('#/dashboard');
  await waitFor(`location.hash === '#/dashboard' && !document.querySelector('.boot')`, 30000).catch(() => fail('the dashboard should load'));
  mark = urls.length;
  await evaluate('history.back()');
  await waitFor(`location.hash === '#/traces' && document.querySelector('.box tr[data-i]')`, 5000).catch(() => fail('back should show the traces list'));
  await sleep(500);
  if (listAsks(mark).length) fail('back to a list seen a moment ago should not load it again: ' + listAsks(mark).join(' '));
  if (await evaluate(`document.querySelectorAll('.box tr.ckd').length`) !== 1) fail('back to a list should keep its checked rows');
  await evaluate(`[...document.querySelectorAll('.act.sel button')].find((b) => b.textContent === 'Clear').click()`);

  // Sort by a column header, both ways.
  await evaluate(`[...document.querySelectorAll('.box th .sh')].find((b) => b.textContent.startsWith('Spans')).click()`);
  const sorted = await evaluate(`[...document.querySelectorAll('.box th')].find((t) => t.getAttribute('aria-sort'))?.getAttribute('aria-sort')`);
  if (!sorted) fail('a click on a header should sort by it');
  await evaluate(`[...document.querySelectorAll('.box th .sh')].find((b) => b.textContent.startsWith('Spans')).click()`);
  await evaluate(`[...document.querySelectorAll('.box th .sh')].find((b) => b.textContent.startsWith('Spans')).click()`);

  // Ctrl+click on a value adds it as a filter.
  const filtered = await evaluate(`(() => { const v = document.querySelector('.box tr[data-i] [data-k]'); if (!v) return null;
    v.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, button: 0, ctrlKey: true })); return v.dataset.k; })()`);
  if (!filtered) fail('no value to Ctrl+click in the list');
  else {
    await waitFor(`location.hash.includes(${JSON.stringify(filtered + '=')})`, 5000).catch(() => fail('Ctrl+click on a value should filter by it'));
    if (await evaluate(`!!document.querySelector('.ov') || location.hash.includes('trace=')`)) fail('Ctrl+click on a value should not open the trace');
    await nav(listHash);
    await waitFor(`document.querySelector('.box tr[data-i]')`);
  }

  // A search, a trace opened from it and closed, another view and back: no second search.
  await nav('#/traces?q=the');
  await waitFor(`location.hash === '#/traces?q=the' && document.querySelector('.box tr[data-i]')`, 60000).catch(() => fail('the search found nothing'));
  await sleep(500);
  const searches = () => [...requests.values()].filter((u) => u.includes('/api/v1/traces?') && u.includes('q=the')).length;
  const asked = searches();
  await evaluate(`document.querySelector('.box tr[data-i="0"] td:last-child').click()`);
  await waitFor(`document.querySelector('.ov .box tr[data-i] .tl, .ov .convo')`, 30000);
  await key('Escape');
  await waitFor(`!document.querySelector('.ov')`, 5000);
  await nav('#/sessions');
  await waitFor(`location.hash === '#/sessions' && document.querySelector('.box tr[data-i]')`);
  await nav('#/traces?q=the');
  await waitFor(`document.querySelector('.box tr[data-i]')`, 5000);
  await sleep(300);
  if (searches() !== asked) fail(`going back to a search should not search again (${searches() - asked} more requests)`);

  // The dashboard opens with nothing boxed, and its sticky first column stays opaque under the pointer.
  await nav('#/dashboard?range=30d');
  await waitFor(`document.querySelector('.pivot tr[data-i]')`, 30000).catch(() => fail('the dashboard should load'));
  if (await evaluate(`!!document.querySelector('.usage td.cur, .usage tr.cur')`)) fail('the dashboard should open with nothing boxed');
  if (await evaluate(`(() => { const a = document.activeElement; return a && a.matches('table') && getComputedStyle(a).outlineStyle !== 'none'; })()`)) fail('the dashboard table should show no focus outline until the reader acts');
  const cell = await evaluate(`(() => { const r = document.querySelector('.pivot tbody tr[data-i] td:first-child').getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2 }; })()`);
  await cmd('Input.dispatchMouseEvent', { type: 'mouseMoved', x: cell.x, y: cell.y });
  await sleep(100);
  const bg = await evaluate(`(() => { const td = document.querySelector('.pivot tbody tr[data-i] td:first-child'); return [td.matches(':hover'), getComputedStyle(td).backgroundColor, getComputedStyle(td.parentNode.lastElementChild).backgroundColor]; })()`);
  if (!bg[0] || /rgba\(.*, 0\)|transparent/.test(bg[1]) || /rgba\(.*, 0\)|transparent/.test(bg[2])) fail('a hovered sticky column should keep an opaque background: ' + bg);
  if (await evaluate(`!!document.querySelector('.usage td.cur, .usage tr.cur')`)) fail('moving the pointer should not box a cell on the dashboard');
  await cmd('Input.dispatchMouseEvent', { type: 'mouseMoved', x: 5, y: 5 });

  // The time range follows the reader between views; an address with its own range wins;
  // Back returns to the range the page had.
  const range = () => evaluate(`new URLSearchParams(location.hash.split('?')[1]).get('range')`);
  const pickRange = (t) => evaluate(`[...document.querySelectorAll('.line [role="group"] button')].find((b) => b.textContent === ${JSON.stringify(t)}).click()`);
  await nav('#/traces?range=30d');
  await waitFor(`document.querySelector('.box tr[data-i]')`, 30000);
  await nav('#/sessions');
  await waitFor(`location.hash.startsWith('#/sessions') && document.querySelector('.box tr[data-i]')`, 30000);
  if (await range() !== '30d') fail('sessions should keep the range chosen on traces, got ' + await range());
  await nav('#/dashboard');
  await waitFor(`location.hash.startsWith('#/dashboard')`);
  if (await range() !== '30d') fail('the dashboard should keep the range, got ' + await range());
  await pickRange('24h');
  await waitFor(`location.hash.includes('range=24h')`);
  await nav('#/traces');
  await waitFor(`location.hash.startsWith('#/traces') && document.querySelector('.box tr[data-i], .note')`, 30000);
  if (await range() !== '24h') fail('traces should take the range chosen on the dashboard, got ' + await range());
  if (await evaluate(`document.querySelector('.line [role="group"] button[aria-pressed="true"]')?.textContent`) !== '24h') fail('the pressed range should be 24h');
  await evaluate(`history.back()`);
  await waitFor(`location.hash.startsWith('#/dashboard')`);
  if (await range() !== '24h') fail('back should return to the range that page had, got ' + await range());
  await nav('#/sessions?range=1h');
  await waitFor(`location.hash.startsWith('#/sessions')`);
  if (await range() !== '1h') fail('an address with its own range should win, got ' + await range());
  await nav('#/traces');
  await waitFor(`location.hash.startsWith('#/traces')`);
  if (await range() !== '1h') fail('the range of that address should be remembered, got ' + await range());
  await nav('#/traces?range=7d');
  await waitFor(`document.querySelector('.box tr[data-i]')`, 30000);

  // Pick good examples for the screenshots: a deep trace, a coding-agent session.
  const pick = await evaluate(`(async () => {
    const get = (p) => fetch('/api/v1/' + p).then((r) => r.json());
    const agents = (await get('traces?limit=200&kind=agent')).data.sort((a, b) => b.span_count - a.span_count);
    const deep = agents.find((t) => t.span_count >= 6 && t.span_count <= 40) || agents[0];
    const coding = (await get('sessions?limit=100&source=codex-cli,claude-code,gemini-cli')).data.sort((a, b) => b.trace_count - a.trace_count)[0];
    return { trace: deep && deep.trace_id, session: coding && coding.session_id };
  })()`);

  const trace = '#/traces?trace=' + (pick.trace || openedId);
  const session = pick.session && '#/sessions?session=' + encodeURIComponent(pick.session);
  const views = [
    ['traces', '#/traces'],
    ['sessions', '#/sessions'],
    ['trace-spans', trace],
    ['trace-conversation', trace + '&tab=conversation'],
    ['session-turns', session],
    ['session-conversation', session && session + '&tab=conversation'],
    ['usage', '#/dashboard'],
    ['usage-month', '#/dashboard?range=30d'],
    ['traces-month', '#/traces?range=30d'],
    ['live', '#/live'],
    ['storage', '#/storage'],
  ];
  const timings = {};
  for (const dark of [true, false]) {
    await theme(dark);
    for (const [name, hash] of views) {
      if (!hash) continue;
      const t = Date.now();
      await nav(hash);
      const ready = {
        traces: `document.querySelector('.box tr[data-i]')`,
        sessions: `location.hash.startsWith('#/sessions') && document.querySelector('.box tr[data-i]')`,
        'traces-month': `location.hash.includes('range=30d') && document.querySelector('.box tr[data-i]')`,
        usage: `document.querySelector('.pivot tr[data-i]') || document.querySelector('.err')`,
        live: `document.querySelector('.live-state') && document.querySelector('.live-state').textContent.includes('Connected')`,
        storage: `location.hash === '#/storage' && document.querySelector('.kpi tr[data-i]') && !document.querySelector('.boot')`,
      }[name.replace('usage-month', 'usage')] || `document.querySelector('.box tr[data-i] .tl, .convo, .tall tr[data-i]') && !document.querySelector('.boot')`;
      try {
        timings[name + (dark ? '' : '-light')] = await waitFor(ready, 90000) + (Date.now() - t - 0);
      } catch (e) { fail(name + ': ' + e.message); }
      if (await evaluate(`!!document.querySelector('.err')`)) fail(name + ' shows an error: ' + await evaluate(`document.querySelector('.err').textContent`));
      await shot(name + '-' + (dark ? 'dark' : 'light'));
    }
  }

  // Server settings stay a preview. Opening or cancelling a switch needs no new key.
  await waitFor(`document.querySelector('#project:not([hidden])')`);
  const settings = await evaluate(`(() => {
    const $ = s => document.querySelector(s);
    const button = [...document.querySelectorAll('.line button')].find(b => b.textContent === 'Retention settings');
    if (!button) return 'Missing retention settings';
    button.click();
    const days = $('#retention input');
    if (!days) return 'Missing retention preview';
    days.value = '0';
    days.dispatchEvent(new Event('input'));
    if ($('#retention code')?.textContent !== 'retention_days = 0') return 'Wrong server default';
    days.value = '-1';
    days.dispatchEvent(new Event('input'));
    if ($('#retention code')) return 'Negative retention produced TOML';
    $('#retention').close();
    $('#project').click();
    const name = $('#project-access details input');
    if (!name) return 'Missing project setup';
    name.value = 'invalid;name';
    name.dispatchEvent(new Event('input'));
    if ($('#project-access code')) return 'Unsafe project name';
    name.value = 'team-1';
    name.dispatchEvent(new Event('input'));
    const commands = [...document.querySelectorAll('#project-access code')].map(c => c.textContent);
    $('#project-access').close();
    if (commands.join('|') !== 'qulight key create team-1 --scope ingest|qulight key create team-1 --scope read') return 'Unexpected project key scopes';
    return '';
  })()`);
  if (settings) fail(settings);

  // Live tail: send a span and see it arrive.
  await theme(true);
  await nav('#/live');
  await waitFor(`document.querySelector('.live-state').textContent.includes('Connected')`, 10000);
  const now = BigInt(Date.now()) * 1000000n;
  const traceId = [...crypto.getRandomValues(new Uint8Array(16))].map((b) => b.toString(16).padStart(2, '0')).join('');
  const body = { resourceSpans: [{ resource: { attributes: [{ key: 'service.name', value: { stringValue: 'ui-smoke-test' } }] }, scopeSpans: [{ spans: [{
    traceId, spanId: '0102030405060708', name: 'chat smoke-model', kind: 3,
    startTimeUnixNano: String(now - 900000000n), endTimeUnixNano: String(now),
    attributes: [{ key: 'gen_ai.operation.name', value: { stringValue: 'chat' } }, { key: 'gen_ai.request.model', value: { stringValue: 'smoke-model' } },
      { key: 'gen_ai.usage.input_tokens', value: { intValue: '12' } }, { key: 'gen_ai.usage.output_tokens', value: { intValue: '3' } }],
  }] }] }] };
  const tSend = Date.now();
  const r = await fetch(base + '/v1/traces', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });
  if (!r.ok) fail('sending a span failed: ' + r.status);
  let liveMs = null;
  try {
    await waitFor(`[...document.querySelectorAll('.box tr[data-i]')].some((r) => r.textContent.includes('chat smoke-model'))`, 15000);
    liveMs = Date.now() - tSend;
  } catch { fail('live tail did not show the new span'); }
  await shot('live-with-span-dark');

  // A big list: keep scrolling until every trace is loaded, timing each page.
  await nav('#/traces');
  await waitFor(`document.querySelector('.box tr[data-i]')`);
  const tAll = Date.now();
  for (let i = 0; i < 400; i++) {
    const doneNow = await evaluate(`(() => { const v = document.querySelector('.box'); v.scrollTop = v.scrollHeight; return !document.querySelector('#row').textContent.endsWith('+'); })()`);
    if (doneNow && i > 2) break;
    await sleep(150);
  }
  const big = await evaluate(`(() => { const l = window.__pl.lists.filter((x) => x.kind === 'traces'); const last = l[l.length - 1] || {};
    return { rows: last.total, pages: l.length, render_ms_max: Math.max(...l.map((x) => x.render_ms)), render_ms_sum: l.reduce((a, x) => a + x.render_ms, 0), fetch_ms_sum: l.reduce((a, x) => a + x.fetch_ms, 0), dom_rows: document.querySelectorAll('.box tr[data-i]').length }; })()`);
  big.wall_ms = Date.now() - tAll;
  // Scroll speed over the full list: frames while jumping through it.
  big.scroll = await evaluate(`new Promise((done) => { const v = document.querySelector('.box'); let n = 0; const t = []; let last = performance.now();
    const step = () => { const now = performance.now(); t.push(now - last); last = now; v.scrollTop = (n * 997 * 28) % v.scrollHeight; if (++n < 120) requestAnimationFrame(step); else { t.sort((a, b) => a - b); done({ frames: n, p50_ms: t[60], p95_ms: t[114], max_ms: t[t.length - 1] }); } };
    requestAnimationFrame(step); })`);

  console.log(JSON.stringify({ base, first_load: firstLoad, second_load: secondLoad, trace_open_ms: traceOpenMs, view_ready_ms: timings, live_tail_ms: liveMs, all_traces: big, failures }, null, 2));
  await cleanup(failures.length ? 1 : 0);
} catch (e) {
  console.error(e);
  await cleanup(1);
}
