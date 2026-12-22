// Accessibility and cross-browser check of the web UI with Playwright and axe-core, both
// installed project-locally (nothing global):
//
//   mkdir .uitest && cd .uitest && echo '*' > .gitignore
//   npm init -y && npm install playwright axe-core
//   PLAYWRIGHT_BROWSERS_PATH=$PWD/browsers npx playwright install firefox webkit
//   cd .. && PLAYWRIGHT_BROWSERS_PATH=$PWD/.uitest/browsers \
//     node crates/qulight-ui/tests/a11y.mjs http://127.0.0.1:4318 [out dir]
//
// UITEST_DIR names the folder with node_modules (default .uitest). UI_ASSETS=<folder> serves
// app.js and app.css from that folder instead of the server, to try a change without a
// rebuild. Browsers: Playwright's
// Firefox and WebKit (the engine of Safari; skipped when not installed), and Chrome or Edge
// from CHROME (or the usual install paths) for Chromium. BROWSERS=firefox,webkit picks some.
//
// For each browser, in dark and light: a smoke pass with the page's own
// Content-Security-Policy (every view renders, no page or console error, no request to
// another origin, j j k Enter Esc on the list, f opens the row's filters and Esc closes
// them, l, Shift and j, Ctrl+C, Space to check a row, s to sort, a query in the search box,
// Enter opens the trace over the list and Esc closes it, h and l in the span tree, a busy
// server), then axe-core on every view at 1440 and 360 px wide and on the open dialogs
// (WCAG 2.0, 2.1 and 2.2 A and AA, best practices, colour contrast included) in a context
// that lets the test inject axe. Writes axe results and the accessibility tree (ARIA snapshot) of each
// view to the out dir. Exit code 1 on any failure or axe violation.

import { createRequire } from 'node:module';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const base = (process.argv[2] || 'http://127.0.0.1:4318').replace(/\/$/, '');
const out = process.argv[3] || '';
const origin = new URL(base).origin;
const req = createRequire(join(resolve(process.env.UITEST_DIR || '.uitest'), 'package.json'));
const { chromium, firefox, webkit } = req('playwright');
const wanted = (process.env.BROWSERS || 'firefox,webkit,chromium').split(',');
const axeSource = req('axe-core').source;

const chrome = [
  process.env.CHROME,
  'C:/Program Files/Google/Chrome/Application/chrome.exe',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  '/usr/bin/google-chrome', '/usr/bin/chromium', '/usr/bin/chromium-browser',
].find((p) => p && existsSync(p));

const failures = [];
const fail = (m) => { failures.push(m); console.error('FAIL ' + m); };
if (out) mkdirSync(out, { recursive: true });

async function pick(page) {
  return page.evaluate(async () => {
    const get = (p) => fetch('/api/v1/' + p).then((r) => r.json());
    const traces = (await get('traces?limit=200&kind=agent')).data.sort((a, b) => b.span_count - a.span_count);
    const deep = traces.find((t) => t.span_count >= 6 && t.span_count <= 40) || traces[0];
    const coding = (await get('sessions?limit=100&source=codex-cli,claude-code,gemini-cli')).data.sort((a, b) => b.trace_count - a.trace_count)[0];
    return { trace: deep && deep.trace_id, session: coding && coding.session_id };
  });
}

function viewList(p) {
  return [
    ['traces', '#/traces', '.box tr[data-i]'],
    ['sessions', '#/sessions', '.box tr[data-i]'],
    ['trace-spans', p.trace && '#/traces?trace=' + p.trace, '.ov .box tr[data-i] .tl'],
    ['trace-conversation', p.trace && '#/traces?trace=' + p.trace + '&tab=conversation', '.ov .convo'],
    ['session-turns', p.session && '#/sessions?session=' + encodeURIComponent(p.session), '.ov table.tall tr[data-i]'],
    ['session-conversation', p.session && '#/sessions?session=' + encodeURIComponent(p.session) + '&tab=conversation', '.ov .convo'],
    ['dashboard', '#/dashboard', '.pivot tr[data-i]'],
    ['live', '#/live', '.live-state'],
  ].filter((v) => v[1]);
}

/** In the page: WCAG contrast of each selector's text against its nearest opaque background. */
function contrastOf(selectors) {
  // rgb(r, g, b[, a]) or color(srgb r g b[ / a]) (what color-mix() computes to).
  const rgb = (c) => {
    const m = (c.match(/[\d.]+/g) || []).map(Number);
    if (c.startsWith('color(srgb')) return [m[0] * 255, m[1] * 255, m[2] * 255, m[3] ?? 1];
    return m.length >= 3 ? [m[0], m[1], m[2], m[3] ?? 1] : [0, 0, 0, 0];
  };
  const lum = ([r, g, b]) => { const f = (x) => { x /= 255; return x <= 0.03928 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4; }; return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b); };
  const blend = (fg, bg) => { const a = fg[3] ?? 1; return [0, 1, 2].map((i) => fg[i] * a + bg[i] * (1 - a)); };
  const bgOf = (el) => {
    const layers = [];
    for (let e = el; e; e = e.parentElement) {
      const c = rgb(getComputedStyle(e).backgroundColor);
      if ((c[3] ?? 1) > 0) { layers.push(c); if ((c[3] ?? 1) >= 1) break; }
    }
    let bg = layers.length && (layers[layers.length - 1][3] ?? 1) >= 1 ? layers.pop().slice(0, 3) : [255, 255, 255];
    while (layers.length) bg = blend(layers.pop(), bg);
    return bg;
  };
  return selectors.map((sel) => {
    const el = document.querySelector(sel);
    if (!el) return { target: sel, ratio: 0, need: 0, note: 'gone' };
    const cs = getComputedStyle(el);
    const isSvg = el instanceof SVGElement;
    const bg = bgOf(isSvg ? el.ownerSVGElement || el : el);
    const fg = blend(rgb(isSvg && cs.fill !== 'none' ? cs.fill : cs.color), bg);
    const size = parseFloat(cs.fontSize);
    const large = size >= 24 || (size >= 18.66 && Number(cs.fontWeight) >= 700);
    // A data bar is a gradient over the background: text must be readable on both.
    const tints = [...cs.backgroundImage.matchAll(/(?:rgba?|color)\([^()]*\)/g)].map((m) => blend(rgb(m[0]), bg));
    const ratio = Math.min(...[bg, ...tints].map((c) => { const [x, y] = [lum(fg), lum(c)].sort((p, q) => q - p); return (x + 0.05) / (y + 0.05); }));
    return { target: sel, ratio: Math.round(ratio * 100) / 100, need: large ? 3 : 4.5, fg: fg.map(Math.round), bg: bg.map(Math.round) };
  });
}

async function goTo(page, hash, ready) {
  const t = Date.now();
  await page.evaluate((h) => { location.hash = h; }, hash);
  await page.waitForSelector(ready, { timeout: 90000 });
  await page.waitForFunction(() => !document.querySelector('.boot'), null, { timeout: 90000 });
  return Date.now() - t;
}

async function localAssets(ctx) {
  const dir = process.env.UI_ASSETS;
  if (!dir) return;
  await ctx.route(/\/assets\/app\.[0-9a-f]+\.(js|css)$/, (route, request) => {
    const ext = request.url().endsWith('.js') ? 'js' : 'css';
    route.fulfill({ body: readFileSync(join(dir, 'app.' + ext)), contentType: ext === 'js' ? 'text/javascript' : 'text/css' });
  });
}

async function run(name, type, launchOpts) {
  const browser = await type.launch({ headless: true, ...launchOpts });
  const version = browser.version();
  const result = { browser: name, version, smoke: {}, axe: {} };
  for (const scheme of ['dark', 'light']) {
    // Smoke, with the page's own CSP.
    const ctx = await browser.newContext({ colorScheme: scheme, viewport: { width: 1440, height: 900 } });
    await localAssets(ctx);
    const page = await ctx.newPage();
    page.on('pageerror', (e) => fail(`${name} ${scheme}: page error: ${e.message}`));
    // Playwright's screenshot adds a style sheet of its own, which the page's CSP refuses in
    // WebKit; messages while one is taken are the test's, not the page's.
    let shooting = false;
    page.on('console', (m) => {
      if (shooting) return;
      if (m.type() === 'error' && !/40[13]/.test(m.text())) fail(`${name} ${scheme}: console error: ${m.text()}`);
      if (/Content.Security.Policy/i.test(m.text())) fail(`${name} ${scheme}: CSP: ${m.text()}`);
    });
    page.on('request', (r) => {
      const u = r.url();
      if (!u.startsWith(origin) && !u.startsWith('data:') && !u.startsWith('blob:')) fail(`${name}: request to another origin: ${u}`);
    });
    const t0 = Date.now();
    await page.goto(base + '/#/traces');
    await page.waitForSelector('.box tr[data-i]', { timeout: 90000 });
    result.smoke[scheme + '_first_rows_ms'] = Date.now() - t0;
    await page.locator('[role=grid]').first().focus();
    for (const k of ['j', 'j', 'j', 'k']) await page.keyboard.press(k);
    const sel = await page.evaluate(() => document.querySelector('.box tr[data-i][aria-selected="true"]')?.dataset.i);
    if (sel !== '1') fail(`${name} ${scheme}: j j k should select row 1, got ${sel}`);
    // f: the row's model and source filters in a dialog, for the keyboard.
    await page.keyboard.press('f');
    const menu = await page.waitForSelector('dialog#filter-menu[open] button', { timeout: 5000 }).catch(() => null);
    if (!menu) fail(`${name} ${scheme}: f should open the filter dialog`);
    else {
      await page.keyboard.press('Escape');
      await page.waitForFunction(() => !document.querySelector('dialog#filter-menu') && document.activeElement?.role === 'grid', null, { timeout: 5000 })
        .catch(() => fail(`${name} ${scheme}: Esc should close the filter dialog and focus the list`));
      await page.keyboard.press('f');
      await page.waitForSelector('dialog#filter-menu[open] button', { timeout: 5000 });
      await page.keyboard.press('Enter');
      await page.waitForFunction(() => /[?&](model|source)=/.test(location.hash) && document.querySelector('.chip'), null, { timeout: 10000 })
        .catch(() => fail(`${name} ${scheme}: Enter in the filter dialog should filter the list`));
      await page.goto(base + '/#/traces');
      await page.waitForSelector('.box tr[data-i]', { timeout: 90000 });
      await page.locator('[role=grid]').first().focus();
      for (const k of ['j', 'j', 'j', 'k']) await page.keyboard.press(k);
    }
    // One target per row: the cursor is a row (no cell cursor, l does not move it, no value
    // in the search box); Shift and j select rows that the status bar adds up, Ctrl+C copies
    // them as tab-separated text.
    const ref = () => page.evaluate(() => document.querySelector('.box tr.cur')?.dataset.i ?? '');
    const c0 = await ref();
    await page.keyboard.press('l');
    if (c0 !== '1' || await ref() !== c0) fail(`${name} ${scheme}: the row cursor should stay on row 1, ${c0} to ${await ref()}`);
    if (await page.locator('.box td.cur').count()) fail(`${name} ${scheme}: a list should have no cell cursor`);
    if (await page.locator('#search').inputValue() !== '') fail(`${name} ${scheme}: a list row should not put a value in the search box`);
    await page.keyboard.press('Shift+ArrowDown');
    await page.keyboard.press('Shift+J');
    const sum = await page.locator('#sum').textContent();
    if (!/\(3 rows\).*average/.test(sum) || await page.locator('tr[data-i][aria-selected="true"]').count() !== 3) fail(`${name} ${scheme}: Shift and j should add up 3 rows, got "${sum}"`);
    const tsv = await page.evaluate(() => {
      const e = new ClipboardEvent('copy', { clipboardData: new DataTransfer(), bubbles: true, cancelable: true });
      document.activeElement.dispatchEvent(e);
      return e.clipboardData.getData('text/plain');
    });
    if (tsv.split('\n').length !== 4 || !tsv.startsWith('Status\tStarted')) fail(`${name} ${scheme}: copying 3 rows should give a header and 3 lines, got ${JSON.stringify(tsv.slice(0, 80))}`);
    await page.keyboard.press('Escape');
    if (await page.locator('tr[data-i][aria-selected="true"]').count() !== 1) fail(`${name} ${scheme}: Esc should drop the range`);
    // Space checks the row for the actions; Space again unchecks it.
    await page.keyboard.press('Space');
    if (await page.locator('.box tr.ckd').count() !== 1 || await page.locator('.act.sel').isHidden()) fail(`${name} ${scheme}: Space should check the row and show the actions`);
    await page.keyboard.press('Space');
    if (await page.locator('.box tr.ckd').count()) fail(`${name} ${scheme}: Space again should uncheck the row`);
    // s sorts by the column of the cursor.
    await page.keyboard.press('s');
    if (!await page.locator('.box th[aria-sort]').count()) fail(`${name} ${scheme}: s should sort by the column`);
    // The search box takes a query and writes it back.
    await page.keyboard.press('/');
    await page.keyboard.type('status:error cost>0.000001');
    await page.keyboard.press('Enter');
    await page.waitForFunction(() => /status=error/.test(location.hash) && /min_cost=0.000001/.test(location.hash) && document.querySelector('.box tr[data-i] .r'), null, { timeout: 10000 })
      .catch(() => fail(`${name} ${scheme}: the formula bar should filter the list`));
    await page.keyboard.press('/');
    if (await page.locator('#search').inputValue() !== 'status:error cost>0.000001') fail(`${name} ${scheme}: the formula bar should show the query again, got ${await page.locator('#search').inputValue()}`);
    await page.keyboard.press('Escape');
    await page.goto(base + '/#/traces');
    await page.waitForSelector('.box tr[data-i]', { timeout: 90000 });
    await page.keyboard.press('j');
    const opened = await ref();
    await page.keyboard.press('Enter');
    await page.waitForFunction(() => location.hash.includes('trace=') && document.querySelector('.ov .box tr[data-i] .tl, .ov .convo'), null, { timeout: 30000 }).catch(() => fail(`${name}: Enter should open a trace`));
    await page.keyboard.press('Escape');
    await page.waitForFunction(() => location.hash.startsWith('#/traces') && !location.hash.includes('trace=') && !document.querySelector('.ov'), null, { timeout: 10000 }).catch(() => fail(`${name}: Escape should close the trace`));
    await page.waitForFunction((r) => document.querySelector('.box tr.cur')?.dataset.i === r, opened, { timeout: 10000 }).catch(() => fail(`${name}: closing the trace should keep the row`));
    const views = viewList(await pick(page));
    // Span tree: h closes the first span with children, l opens it again.
    const nested = views.find((v) => v[0] === 'trace-spans');
    if (nested) {
      await goTo(page, nested[1], nested[2]);
      const open = page.locator('tr[aria-expanded="true"]').first();
      if (await open.count()) {
        const before = await page.locator('#row').textContent();
        for (let i = Number(await open.getAttribute("data-i")); i >= 0; i--) await page.keyboard.press('j');
        await page.keyboard.press('h');
        if (!await page.locator('tr[aria-expanded="false"]').count()) fail(`${name} ${scheme}: h should close a span`);
        await page.keyboard.press('l');
        if ((await page.locator('#row').textContent()).split(' of ')[1] !== before.split(' of ')[1]) fail(`${name} ${scheme}: l should open the span again`);
      }
    }
    // A busy server (503 with Retry-After): the page says so, waits and tries again.
    let refused = 0;
    await page.route('**/api/v1/sessions?*', (r) => (refused++ ? r.continue() : r.fulfill({ status: 503, headers: { 'retry-after': '1' }, contentType: 'application/json', body: '{"error":{"code":"busy","message":"busy"}}' })));
    shooting = true; // The browser logs the 503 itself.
    await page.evaluate(() => { location.hash = '#/sessions?range=24h'; });
    await page.waitForFunction(() => /busy.*Trying again/.test(document.querySelector('.boot')?.textContent), null, { timeout: 5000 }).catch(() => fail(`${name} ${scheme}: a busy server should show as busy`));
    await page.waitForFunction(() => !document.querySelector('.boot') && document.querySelector('.box tr[data-i], .note'), null, { timeout: 8000 }).catch(() => fail(`${name} ${scheme}: a busy server should be asked again`));
    shooting = false;
    await page.unroute('**/api/v1/sessions?*');
    for (const [v, hash, ready] of views) {
      try { result.smoke[`${v}-${scheme}_ms`] = await goTo(page, hash, ready); } catch (e) { fail(`${name} ${scheme} ${v}: ${e.message.split('\n')[0]}`); }
      if (await page.$('.err')) fail(`${name} ${scheme} ${v}: shows an error`);
      if (out && name !== 'chromium') {
        shooting = true;
        await page.screenshot({ path: join(out, `${name}-${v}-${scheme}.png`) });
        await page.waitForTimeout(200);
        shooting = false;
      }
    }
    await ctx.close();

    // axe, in a context that may inject it (the page's CSP forbids inline scripts).
    const actx = await browser.newContext({ colorScheme: scheme, viewport: { width: 1440, height: 900 }, bypassCSP: true });
    await localAssets(actx);
    const ap = await actx.newPage();
    await ap.goto(base + '/#/traces');
    await ap.waitForSelector('.box tr[data-i]', { timeout: 90000 });
    for (const [v, hash, ready] of views) {
      try { await goTo(ap, hash, ready); } catch { continue; }
      await ap.waitForTimeout(300);
      await ap.evaluate(axeSource);
      const r = await ap.evaluate(() => window.axe.run(document, {
        runOnly: { type: 'tag', values: ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa', 'best-practice'] },
        resultTypes: ['violations', 'incomplete'],
      }));
      const vio = r.violations.map((x) => ({ id: x.id, impact: x.impact, help: x.help, nodes: x.nodes.length, targets: x.nodes.slice(0, 5).map((n) => n.target.join(' ')), summary: x.nodes[0] && x.nodes[0].failureSummary }));
      // Nodes axe cannot decide (text over SVG or a gradient): measure them here against the
      // nearest opaque background, with the WCAG formula.
      const undecided = (r.incomplete.find((x) => x.id === 'color-contrast') || { nodes: [] }).nodes.map((n) => n.target.join(' '));
      const review = await ap.evaluate(contrastOf, undecided);
      for (const x of review) if (x.ratio < x.need) fail(`${name} ${scheme} ${v}: contrast ${x.ratio} < ${x.need} on ${x.target}`);
      result.axe[`${v}-${scheme}`] = { violations: vio, passes_contrast: !vio.some((x) => x.id === 'color-contrast'), contrast_undecided_by_axe: review };
      for (const x of vio) fail(`${name} ${scheme} ${v}: axe ${x.id} (${x.impact}) on ${x.nodes} nodes: ${x.targets.join(', ')}`);
      if (out && name === 'chromium') writeFileSync(join(out, `aria-${v}-${scheme}.yml`), await ap.locator('body').ariaSnapshot());
    }
    const axeNow = async (what) => {
      await ap.evaluate(axeSource);
      const r = await ap.evaluate(() => window.axe.run(document, {
        runOnly: { type: 'tag', values: ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa', 'best-practice'] },
      }));
      const vio = r.violations.map((x) => ({ id: x.id, impact: x.impact, nodes: x.nodes.length, targets: x.nodes.slice(0, 5).map((n) => n.target.join(' ')) }));
      result.axe[`${what}-${scheme}`] = { violations: vio };
      for (const x of vio) fail(`${name} ${scheme} ${what}: axe ${x.id} (${x.impact}) on ${x.nodes} nodes: ${x.targets.join(', ')}`);
    };
    // In between, every column keeps room for its text.
    for (const width of [600, 700, 768, 900, 1024, 1150, 1280]) {
      await ap.setViewportSize({ width, height: 900 });
      for (const [v, hash, ready] of views.filter((x) => /^(traces|sessions|trace-spans|session-turns)$/.test(x[0]))) {
        await goTo(ap, hash, ready).catch(() => {});
        await ap.waitForTimeout(100);
        const narrow = await ap.evaluate(() => [...document.querySelectorAll('.box:not(.totals) thead th:not(.ck)')].filter((th) => th.offsetWidth < 44).map((th) => th.textContent));
        if (narrow.length) fail(`${name} ${scheme} ${v}: no room for ${narrow} at ${width} px`);
      }
    }
    // Phone width: nothing may be wider than the window.
    await ap.setViewportSize({ width: 360, height: 740 });
    for (const [v, hash, ready] of views) {
      await goTo(ap, hash, ready).catch(() => {});
      await ap.waitForTimeout(200);
      if (await ap.evaluate(() => document.documentElement.scrollWidth > innerWidth || document.querySelector('#main').scrollWidth > innerWidth)) fail(`${name} ${scheme} ${v}: wider than a phone`);
      await axeNow(v + '-phone');
    }
    await ap.setViewportSize({ width: 1440, height: 900 });
    // The key list and the filter dialog of a row, open.
    try {
      await goTo(ap, '#/traces', '.box tr[data-i]');
      await ap.locator('[role=grid]').first().focus();
      await ap.keyboard.press('f');
      await ap.waitForSelector('dialog#filter-menu[open] button', { timeout: 5000 });
      await axeNow('filter-menu');
      if (out && name !== 'chromium') await ap.screenshot({ path: join(out, `${name}-filter-menu-${scheme}.png`) });
      await ap.keyboard.press('Escape');
      await ap.keyboard.press('?');
      await ap.waitForSelector('dialog#help[open]', { timeout: 5000 });
      await axeNow('help');
      await ap.keyboard.press('Escape');
      await ap.locator('.line .add').click();
      await ap.waitForSelector('dialog#add-filter[open]', { timeout: 5000 });
      await axeNow('add-filter');
      if (out && name !== 'chromium') await ap.screenshot({ path: join(out, `${name}-add-filter-${scheme}.png`) });
      await ap.keyboard.press('Escape');
      await ap.locator('.line button', { hasText: 'Custom' }).click();
      await ap.waitForSelector('dialog[open] input[type="datetime-local"]', { timeout: 5000 });
      await axeNow('time-range');
      await ap.keyboard.press('Escape');
    } catch (e) { fail(`${name} ${scheme} filter-menu: ${e.message.split('\n')[0]}`); }
    await actx.close();
  }
  await browser.close();
  return result;
}

const results = [];
try {
  if (wanted.includes('firefox')) results.push(await run('firefox', firefox, {}));
  if (wanted.includes('webkit')) {
    if (existsSync(webkit.executablePath())) results.push(await run('webkit', webkit, {}));
    else console.error('Playwright WebKit not installed: WebKit pass skipped');
  }
  if (!wanted.includes('chromium')) { /* not asked for */ } else if (chrome) results.push(await run('chromium', chromium, { executablePath: chrome }));
  else console.error('no Chrome or Edge found: Chromium pass skipped');
} catch (e) {
  fail('run: ' + e.message);
}
const report = { base, results, failures };
if (out) writeFileSync(join(out, 'a11y.json'), JSON.stringify(report, null, 2));
console.log(JSON.stringify(report, null, 2));
process.exit(failures.length ? 1 : 0);
