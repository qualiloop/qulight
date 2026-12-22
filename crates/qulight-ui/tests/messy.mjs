// Browser checks of the web UI with messy data and a failing network: what a tidy demo does
// not show. Playwright is installed as for a11y.mjs (see the top of that file); the server
// must take data without a key, and gets about 800 small traces and one of 10,000 spans.
//
//   UITEST_DIR=.uitest PLAYWRIGHT_BROWSERS_PATH=$PWD/.uitest/browsers \
//     node crates/qulight-ui/tests/messy.mjs http://127.0.0.1:4318
//
// UI_ASSETS, CHROME and BROWSERS work as in a11y.mjs. Exit code 1 on any failure.

import { createRequire } from 'node:module';
import { existsSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const base = (process.argv[2] || 'http://127.0.0.1:4318').replace(/\/$/, '');
const { chromium, firefox, webkit } = createRequire(join(resolve(process.env.UITEST_DIR || '.uitest'), 'package.json'))('playwright');
const chrome = [process.env.CHROME, 'C:/Program Files/Google/Chrome/Application/chrome.exe', '/usr/bin/google-chrome', '/usr/bin/chromium'].find((p) => p && existsSync(p));
const failures = [];
let where = '';
const check = (ok, what) => { if (!ok) { failures.push(where + ': ' + what); console.error('FAIL ' + where + ': ' + what); } };

/* The data. Every run has its own service name, so runs do not see each other. */
const run = 'messy-' + Date.now().toString(36);
const hex = (n) => [...crypto.getRandomValues(new Uint8Array(n))].map((b) => b.toString(16).padStart(2, '0')).join('');
const now = Date.now();
const span = (traceId, name, o = {}) => ({
  traceId, spanId: o.id || hex(8), parentSpanId: o.parent, name, kind: 3,
  startTimeUnixNano: String(Math.round(o.start ?? now - 2000)) + '000000', endTimeUnixNano: String(Math.round(o.end ?? now - 1000)) + '000000',
  attributes: o.model ? [
    { key: 'gen_ai.operation.name', value: { stringValue: 'chat' } }, { key: 'gen_ai.request.model', value: { stringValue: o.model } },
    { key: 'gen_ai.usage.input_tokens', value: { intValue: '1000' } }, { key: 'gen_ai.usage.output_tokens', value: { intValue: '10' } }] : [],
});
async function send(spans, service = run) {
  for (let i = 0; i < spans.length; i += 1000) {
    const r = await fetch(base + '/v1/traces', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({
      resourceSpans: [{ resource: { attributes: [{ key: 'service.name', value: { stringValue: service } }] }, scopeSpans: [{ spans: spans.slice(i, i + 1000) }] }] }) });
    if (!r.ok) throw new Error('sending spans: ' + r.status);
  }
}
const ids = { ring: hex(16), deep: hex(16), long: hex(16) };
await send(Array.from({ length: 800 }, (_, i) => span(hex(16), 'row ' + i, { start: now - 60000 - i * 10, end: now - 59000 - i * 10, model: 'gpt-4o-mini' })));
const [a, b] = [hex(8), hex(8)];
await send([span(ids.ring, 'ring a', { id: a, parent: b }), span(ids.ring, 'ring b', { id: b, parent: a })], run + '-odd');
let parent;
await send(Array.from({ length: 10000 }, (_, i) => { const s = span(ids.deep, 'level ' + i, { parent, start: now - 90000 + i, end: now - 60000 - i }); parent = s.spanId; return s; }), run + '-odd');
await send([span(ids.long, 'W'.repeat(3000))], run + '-odd');
await send([span(hex(16), 'comma', { model: 'model, with a comma' })], run + '-comma');

async function test(name, type, options) {
  where = name;
  const browser = await type.launch({ headless: true, ...options });
  const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  if (process.env.UI_ASSETS) {
    await context.route(/\/assets\/app\.[0-9a-f]+\.(js|css)$/, (route, request) => {
      const js = request.url().endsWith('.js');
      route.fulfill({ body: readFileSync(join(process.env.UI_ASSETS, js ? 'app.js' : 'app.css')), contentType: js ? 'text/javascript' : 'text/css' });
    });
  }
  const page = await context.newPage();
  page.setDefaultTimeout(10000);
  page.on('pageerror', (e) => check(false, 'page error: ' + e.message));
  const text = (selector) => page.locator(selector).first().textContent().catch(() => '');
  const settled = () => page.waitForFunction(() => document.querySelector('#main').children.length && !document.querySelector('.boot')).then(() => page.waitForTimeout(300)).then(() => true, () => false);
  const open = async (hash) => { await page.goto('about:blank'); await page.goto(base + '/' + hash); return settled(); };
  const list = '#/traces?service=' + run;
  const step = async (what, f) => { where = name + ', ' + what; try { await f(); } catch (e) { check(false, e.message.split('\n')[0]); } };

  await step('broken addresses', async () => {
    check(await open('#/trace/%'), '#/trace/% stays on "Loading"');
    check(await open('#/traces?trace=%25'), '#/traces?trace=%25 stays on "Loading"');
    await page.waitForSelector('.ov .note, .ov .err');
    check(/not found|trace.?id/i.test(await text('.ov .note, .ov .err')), 'a trace id of "%" should say what is wrong, says ' + await text('.ov .note, .ov .err'));
    await open('#/session/');
    check(!await page.$('.ov') && page.url().endsWith('#/sessions?session='), '#/session/ should show the sessions list, shows ' + page.url());
  });
  await step('10,000 spans deep', async () => {
    await open('#/trace/' + ids.deep);
    check(await text('#row') === 'Span 1 of 10,000', 'shows ' + await text('#row') + await text('.err').then((t) => t.slice(0, 80)));
    const room = await page.locator('.split tr[data-i="25"] td').first().evaluate((td) => td.clientWidth - parseFloat(getComputedStyle(td).paddingLeft));
    check(room > 60, 'a deep span has ' + room + ' px for its name');
  });
  await step('spans that are each other\'s parent', async () => {
    await open('#/trace/' + ids.ring);
    check(await page.locator('.split tr[data-i]').count() === 2, 'should show both spans');
  });
  await step('a name of 3,000 characters', async () => {
    await page.setViewportSize({ width: 360, height: 740 });
    await open('#/trace/' + ids.long);
    check(await page.locator('.split [role=treegrid]').evaluate((t) => t.getBoundingClientRect().top < 400), 'pushes the spans out of the window');
    await page.setViewportSize({ width: 1440, height: 900 });
  });
  await step('back to the row', async () => {
    for (const pages of [2, 10]) {
      await open(list);
      for (let i = 0; i < pages; i++) { await page.keyboard.press('PageDown'); await page.waitForTimeout(150); }
      const was = await text('#row');
      await page.keyboard.press('Enter');
      await page.waitForSelector('.ov .split tr[data-i]');
      await page.keyboard.press('Escape');
      await page.waitForFunction((r) => !document.querySelector('.ov') && document.querySelector('#row').textContent === r, was, { timeout: 5000 })
        .catch(async () => check(false, `from ${was} it is at "${await text('#row')}" ${await page.locator('.err').allTextContents()}`));
    }
  });
  await step('a page that fails', async () => {
    let fail = true;
    await page.route(/traces\?.*cursor/, (r) => (fail ? r.abort() : r.continue()));
    await open(list);
    for (let i = 0; i < 5; i++) await page.keyboard.press('PageDown');
    await page.waitForSelector('.err button');
    check(/of 100\+$/.test(await text('#row')), 'the list is not complete, but shows ' + await text('#row'));
    fail = false;
    await page.locator('.err button').click();
    await page.waitForTimeout(1000);
    check(/^Row 100 of 600\+$/.test(await text('#row')), '"Try again" should go on from there, shows ' + await text('#row'));
    await page.unroute(/traces\?.*cursor/);
  });
  await step('an empty list', async () => {
    await open('#/traces?service=none');
    for (const k of ['j', 'Enter', 'f', 'Shift+J', 'Control+End']) await page.keyboard.press(k);
  });
  await step('filters', async () => {
    await open('#/dashboard?service=' + run);
    // Only the values that drill down are links; a click elsewhere in a row does nothing.
    const before = page.url();
    await page.locator('.pivot tbody tr[data-i] td').first().click({ position: { x: 190, y: 5 } }).catch(() => {});
    await page.waitForTimeout(200);
    check(page.url() === before && !(await page.locator('.pivot tr[aria-selected="true"]').count()), 'the dashboard should not select or open a row');
    await page.locator('.pivot td.heat a').first().click();
    await page.waitForFunction(() => location.hash.startsWith('#/traces'));
    check(page.url().includes('service=' + run), 'a cell of the filtered dashboard opens ' + page.url());
    await open('#/traces?service=' + run + '-comma');
    await page.keyboard.press('f');
    await page.locator('#filter-menu .pick button').first().click();
    await page.waitForFunction(() => /[?&]model=/.test(location.hash));
    await settled();
    check(await page.locator('tr[data-i]').count() === 1, 'a model with a comma in its name finds nothing');
  });
  await step('a trace that is still running', async () => {
    const id = hex(16);
    const root = hex(8);
    await send([span(id, 'first', { parent: root })]);
    await open('#/trace/' + id);
    await page.keyboard.press('g');
    await page.keyboard.press('u');
    await page.waitForSelector('.pivot');
    await send([span(id, 'root', { id: root })]);
    await page.evaluate((h) => { location.hash = h; }, '#/trace/' + id);
    await page.waitForSelector('.split tr[data-i]');
    check(await page.locator('.split tr[data-i]').count() === 2, 'opened again it should show the span that came since');
  });
  await step('the same view again', async () => {
    await open('#/traces?service=' + run + '-' + name);
    await send([span(hex(16), 'new')], run + '-' + name);
    await page.locator('[aria-pressed=true]').first().click();
    await page.waitForSelector('tr[data-i]', { timeout: 3000 }).catch(() => check(false, 'the pressed time range should load the list again'));
  });
  await step('Esc after a link', async () => {
    await open('#/trace/' + ids.ring);
    await page.keyboard.press('2');
    await page.waitForSelector('.convo');
    await page.keyboard.press('Escape');
    await page.waitForTimeout(300);
    check(page.url().endsWith('#/traces'), 'should go to the traces, not leave the page: ' + page.url());
  });
  await step('copying on plain http', async () => {
    await page.addInitScript(() => Object.defineProperty(Navigator.prototype, 'clipboard', { get: () => undefined }));
    await open('#/trace/' + ids.ring);
    await page.getByRole('button', { name: 'Copy id' }).click();
    check(await text('#say') === 'Id copied', '"Copy id" says ' + JSON.stringify(await text('#say')));
  });
  await browser.close();
  console.log(name + ' done');
}

const wanted = (process.env.BROWSERS || 'firefox,webkit,chromium').split(',');
if (wanted.includes('firefox')) await test('firefox', firefox, {});
if (wanted.includes('webkit')) await test('webkit', webkit, {});
if (wanted.includes('chromium')) await test('chromium', chromium, chrome ? { executablePath: chrome } : {});
console.log(failures.length + ' failures');
process.exit(failures.length ? 1 : 0);
