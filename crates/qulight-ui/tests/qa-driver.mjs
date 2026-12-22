// Manual QA driver for the web UI: one headless Chrome (1440x900) over the DevTools
// protocol, kept open and controlled over HTTP, so a tester can run steps one at a time and
// count the requests each action makes. Node 22 or newer, no packages.
//
//   node crates/qulight-ui/tests/qa-driver.mjs <screenshot dir> [control port, default 4391]
//
// Then POST JavaScript (the body of an async function) to http://127.0.0.1:<port>/; the
// answer is its return value as JSON. Helpers in scope: go(url), ev(expr) (evaluate in the
// page), click(selector, modifiers), clickAt(x, y, modifiers), key(name, modifiers),
// type(text), back(), fwd(), mark(), reqs(since), api(since) (API requests since mark() or a
// time), cons(since) (console messages and exceptions), shot(name), size(w, h), sleep(ms),
// send(method, params) (raw protocol) and quit() (closes the browser and the driver).
// Example: curl -s localhost:4391 --data-binary "await go('http://127.0.0.1:4390/'); mark(); await click('tbody tr a'); await sleep(1000); return api()"
// Modifiers: 2 Ctrl, 4 Meta, 8 Shift. Set CHROME to the browser path if it is not found.
import { spawn } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import http from 'node:http';

const shots = process.argv[2] || '.';
const ctlPort = Number(process.argv[3] || 4391);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const chrome = [
  process.env.CHROME,
  'C:/Program Files/Google/Chrome/Application/chrome.exe',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  '/usr/bin/google-chrome', '/usr/bin/chromium', '/usr/bin/chromium-browser',
].find((p) => p && existsSync(p));
if (!chrome) { console.error('no Chrome, Chromium or Edge found; set CHROME'); process.exit(2); }
const profile = mkdtempSync(join(tmpdir(), 'qa-chrome-'));
const browser = spawn(chrome, [
  '--headless=new', '--remote-debugging-port=0', '--user-data-dir=' + profile,
  '--no-first-run', '--no-default-browser-check', '--disable-extensions', '--disable-gpu',
  '--disable-background-networking', '--disable-sync', '--mute-audio', '--window-size=1440,900', 'about:blank',
], { stdio: 'ignore' });

let ws; let seq = 0; const pending = new Map();
let sid;
const events = [];
const console_ = [];
const reqs = [];
function send(method, params = {}, sessionId = sid) {
  const id = ++seq;
  ws.send(JSON.stringify({ id, method, params, sessionId }));
  return new Promise((resolve, reject) => pending.set(id, { resolve, reject, method }));
}
let port;
for (let i = 0; i < 100 && !port; i++) {
  await sleep(100);
  const f = join(profile, 'DevToolsActivePort');
  if (existsSync(f)) port = readFileSync(f, 'utf8').split('\n')[0];
}
const ver = await (await fetch(`http://127.0.0.1:${port}/json/version`)).json();
ws = new WebSocket(ver.webSocketDebuggerUrl);
await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
ws.onmessage = (m) => {
  const msg = JSON.parse(m.data);
  if (msg.id && pending.has(msg.id)) {
    const p = pending.get(msg.id); pending.delete(msg.id);
    if (msg.error) p.reject(new Error(p.method + ': ' + msg.error.message)); else p.resolve(msg.result);
    return;
  }
  if (msg.method === 'Network.requestWillBeSent') reqs.push({ t: Date.now(), id: msg.params.requestId, url: msg.params.request.url, method: msg.params.request.method, type: msg.params.type });
  else if (msg.method === 'Network.loadingFinished') { const r = reqs.find((x) => x.id === msg.params.requestId); if (r) { r.bytes = msg.params.encodedDataLength; r.ms = Date.now() - r.t; } }
  else if (msg.method === 'Network.responseReceived') { const r = reqs.find((x) => x.id === msg.params.requestId); if (r) r.status = msg.params.response.status; }
  else if (msg.method === 'Network.loadingFailed') { const r = reqs.find((x) => x.id === msg.params.requestId); if (r) r.failed = msg.params.errorText; }
  else if (msg.method === 'Runtime.consoleAPICalled') console_.push({ t: Date.now(), type: msg.params.type, text: msg.params.args.map((a) => a.value ?? a.description).join(' ') });
  else if (msg.method === 'Runtime.exceptionThrown') console_.push({ t: Date.now(), type: 'exception', text: msg.params.exceptionDetails.exception?.description || msg.params.exceptionDetails.text });
  else if (msg.method === 'Log.entryAdded') console_.push({ t: Date.now(), type: 'log-' + msg.params.entry.level, text: msg.params.entry.text + ' ' + (msg.params.entry.url || '') });
  else if (msg.method === 'Page.javascriptDialogOpening') events.push({ t: Date.now(), dialog: msg.params });
};
const { targetInfos } = await send('Target.getTargets', {}, undefined);
const page = targetInfos.find((t) => t.type === 'page');
({ sessionId: sid } = await send('Target.attachToTarget', { targetId: page.targetId, flatten: true }, undefined));
for (const d of ['Page', 'Runtime', 'Network', 'Log', 'DOM']) await send(d + '.enable');
await send('Emulation.setDeviceMetricsOverride', { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false });
await send('Browser.grantPermissions', { permissions: ['clipboardReadWrite', 'clipboardSanitizedWrite'] }, undefined).catch(() => {});

let markT = Date.now();
const H = {
  send, sleep,
  ev: async (expr) => { const r = await send('Runtime.evaluate', { expression: expr, awaitPromise: true, returnByValue: true, userGesture: true }); if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description || r.exceptionDetails.text); return r.result.value; },
  go: async (url) => { await send('Page.navigate', { url }); await sleep(1500); },
  mark: () => { markT = Date.now(); },
  reqs: (since = markT) => reqs.filter((r) => r.t >= since).map((r) => ({ m: r.method, u: r.url.replace(/^https?:\/\/[^/]+/, ''), s: r.status, ms: r.ms, b: r.bytes, f: r.failed })),
  api: (since = markT) => H.reqs(since).filter((r) => r.u.startsWith('/api') || r.u.startsWith('/v1')),
  cons: (since = 0) => console_.filter((c) => c.t >= since),
  events: () => events,
  shot: async (name) => { const r = await send('Page.captureScreenshot', { format: 'png' }); writeFileSync(join(shots, name + '.png'), Buffer.from(r.data, 'base64')); return name; },
  // Mouse click at the centre of the element (real input events).
  click: async (sel, mods = 0) => {
    const box = await H.ev(`(() => { const e = document.querySelector(${JSON.stringify(sel)}); if (!e) return null; e.scrollIntoView({block:'nearest'}); const b = e.getBoundingClientRect(); return { x: b.x + Math.min(b.width/2, 40), y: b.y + b.height/2 }; })()`);
    if (!box) throw new Error('no element ' + sel);
    await H.clickAt(box.x, box.y, mods);
  },
  clickAt: async (x, y, mods = 0) => {
    await send('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y, modifiers: mods });
    await send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'left', clickCount: 1, modifiers: mods });
    await send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'left', clickCount: 1, modifiers: mods });
  },
  key: async (key, mods = 0, code) => {
    const map = { Enter: [13, 'Enter', '\r'], Escape: [27, 'Escape'], ArrowDown: [40, 'ArrowDown'], ArrowUp: [38, 'ArrowUp'], Tab: [9, 'Tab'], ' ': [32, 'Space', ' '], End: [35, 'End'], Home: [36, 'Home'], PageDown: [34, 'PageDown'], Backspace: [8, 'Backspace'] };
    const [kc, cd, txt] = map[key] || [key.toUpperCase().charCodeAt(0), code || 'Key' + key.toUpperCase(), key];
    await send('Input.dispatchKeyEvent', { type: txt ? 'keyDown' : 'rawKeyDown', key, code: cd, windowsVirtualKeyCode: kc, text: mods & 6 ? undefined : txt, modifiers: mods });
    await send('Input.dispatchKeyEvent', { type: 'keyUp', key, code: cd, windowsVirtualKeyCode: kc, modifiers: mods });
  },
  type: async (text) => { await send('Input.insertText', { text }); },
  back: async () => { const h = await send('Page.getNavigationHistory'); if (h.currentIndex > 0) await send('Page.navigateToHistoryEntry', { entryId: h.entries[h.currentIndex - 1].id }); },
  fwd: async () => { const h = await send('Page.getNavigationHistory'); if (h.currentIndex < h.entries.length - 1) await send('Page.navigateToHistoryEntry', { entryId: h.entries[h.currentIndex + 1].id }); },
  size: async (w, hh) => send('Emulation.setDeviceMetricsOverride', { width: w, height: hh, deviceScaleFactor: 1, mobile: false }),
  quit: async () => { setTimeout(async () => { try { ws.close(); } catch {} browser.kill(); await sleep(800); try { rmSync(profile, { recursive: true, force: true }); } catch {} process.exit(0); }, 100); return 'bye'; },
};

http.createServer(async (req, res) => {
  let body = '';
  for await (const c of req) body += c;
  try {
    const fn = new Function(...Object.keys(H), `return (async () => { ${body} })()`);
    const out = await fn(...Object.values(H));
    res.end(JSON.stringify(out, null, 0) + '\n');
  } catch (e) { res.end('ERROR ' + (e.stack || e) + '\n'); }
}).listen(ctlPort, '127.0.0.1', () => console.log('driver ready on ' + ctlPort));
