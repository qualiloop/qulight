// Qulight Observability web UI. Plain modern JavaScript, no framework, no build step.
// Every list is a table drawn by one component (Grid). Traces and sessions open in an
// overlay over the list. Reads everything through the query API (/api/v1/...). DOM is
// built with textContent only, never from HTML strings, so content from traces cannot run
// as code.

'use strict';

/* ------------------------------------------------------------------ helpers */

const $ = (sel, el = document) => el.querySelector(sel);

/** Builds an element. attrs: class, text, on<event>, data-*, aria-*, any attribute. */
function h(tag, attrs, ...kids) {
  const el = document.createElement(tag);
  for (const k in attrs) {
    const v = attrs[k];
    if (v == null || v === false) continue;
    if (k === 'class') el.className = v;
    else if (k === 'text') el.textContent = v;
    else if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
    else el.setAttribute(k, v === true ? '' : v);
  }
  if (kids.length) el.append(...kids.flat(2).filter((c) => c != null && c !== false));
  return el;
}
const btn = (text, onclick, attrs) => h('button', { type: 'button', text, onclick, ...attrs });
/** The key that adds a filter with a click: Cmd on Apple systems, Ctrl elsewhere. */
const MAC = typeof navigator === 'object' && /Mac|iPhone|iPad/.test((navigator.userAgentData && navigator.userAgentData.platform) || navigator.platform || '');
const MOD = MAC ? '⌘ Cmd' : 'Ctrl';
const modKey = (e) => e.ctrlKey || e.metaKey;

const nf = new Intl.NumberFormat('en-US');
const usd = new Intl.NumberFormat('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 });
const fmtInt = (n) => nf.format(Math.round(n || 0));
/** A short number: 950, 1.2k, 35k, 4.0M. Rounds before it picks the unit, so never "1000k". */
function fmtCompact(n) {
  let x = n || 0;
  let unit = 0;
  while (Math.abs(x) >= 999.5 && unit < 4) { x /= 1000; unit++; }
  return (unit && Math.abs(x) < 9.95 ? x.toFixed(1) : String(Math.round(x))) + ['', 'k', 'M', 'B', 'T'][unit];
}
function fmtUsd(x) {
  if (!x) return '$0';
  if (x < 0.0001) return '<$0.0001';
  if (x < 0.9995) return '$' + x.toFixed(x < 0.01 ? 4 : 3);
  return '$' + (x < 1e4 ? usd.format(x) : x < 1e6 ? nf.format(Math.round(x)) : fmtCompact(x));
}
function fmtDur(ms) {
  if (ms == null) return '';
  if (ms < 1) return ms === 0 ? '0 ms' : '<1 ms';
  if (ms < 999.5) return Math.round(ms) + ' ms';
  if (ms < 59950) return (ms / 1000).toFixed(ms < 9995 ? 2 : 1) + ' s';
  const s = Math.round(ms / 1000);
  if (s < 3600) return Math.floor(s / 60) + 'm ' + (s % 60) + 's';
  const h = Math.floor(s / 3600);
  return h < 48 ? h + 'h ' + Math.floor((s % 3600) / 60) + 'm' : Math.floor(h / 24) + 'd ' + (h % 24) + 'h';
}
// 24-hour times, so a short "10:05" is never ambiguous.
const dtTime = new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23' });
const dtDay = new Intl.DateTimeFormat(undefined, { month: 'short', day: 'numeric' });
const dtFull = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'medium', hourCycle: 'h23' });
function fmtWhen(iso) {
  const d = new Date(iso);
  if (isNaN(d)) return '';
  const time = dtTime.format(d);
  return d.toDateString() === new Date().toDateString() ? time : dtDay.format(d) + ' ' + time.slice(0, 5);
}
const fmtFull = (iso) => (iso ? dtFull.format(new Date(iso)) : '');
// A UTC day as the store numbers it (20261206): "2026-12-06", and "Dec 6, 2026" to show.
const dtDate = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeZone: 'UTC' });
const isoDay = (n) => String(n ?? '').replace(/^(\d{4})(\d\d)(\d\d)$/, '$1-$2-$3');
function fmtDayNumber(n) {
  const t = Date.parse(isoDay(n) + 'T00:00:00Z');
  return isNaN(t) ? String(n ?? '') : dtDate.format(t);
}
const tokens = (u) => (u ? (u.input_tokens || 0) + (u.output_tokens || 0) : 0);
const shortId = (id) => (id.length > 14 ? id.slice(0, 8) + '..' + id.slice(-4) : id);
const exactUsd = (x) => '$' + (x || 0).toFixed(9).replace(/\.?0+$/, '');
const named = (name) => (/\S/.test(name) ? name : '(no name)');
const exactTokens = (u) => fmtInt(tokens(u)) + (tokens(u) ? ' (' + fmtInt(u.input_tokens) + ' in, ' + fmtInt(u.output_tokens) + ' out' +
  (u.cache_read_tokens ? ', ' + fmtInt(u.cache_read_tokens) + ' cache read' : '') +
  (u.reasoning_tokens ? ', ' + fmtInt(u.reasoning_tokens) + ' reasoning' : '') + ')' : '');

/** Puts text in a part of the status bar, only when it changed (some are read out). */
function put(sel, text) {
  const el = $(sel);
  if (el.textContent !== text) el.textContent = text;
}
let sayTimer = 0;
function say(msg, ms = 2500) {
  put('#say', msg);
  clearTimeout(sayTimer);
  sayTimer = setTimeout(() => put('#say', ''), ms);
}
/** Text that the copy event puts on the clipboard instead of the selected cells. */
let copying = null;
function copy(text, what) {
  // Browsers offer navigator.clipboard on https and this machine only.
  const byEvent = () => {
    copying = text;
    // WebKit copies only when something is selected.
    getSelection().selectAllChildren($('footer'));
    const done = document.execCommand('copy') && copying === null;
    copying = null;
    getSelection().removeAllRanges();
    say(done ? what + ' copied' : 'Copy failed');
  };
  if (navigator.clipboard) navigator.clipboard.writeText(text).then(() => say(what + ' copied'), byEvent); else byEvent();
}

/* --------------------------------------------------------------------- api */

const KEY_STORE = 'qulight.key';
const auth = { generation: 0, key: null, remembered: false, waiting: null };
try {
  const k = localStorage.getItem(KEY_STORE);
  if (k) { auth.key = k; auth.remembered = true; }
} catch { /* storage may be off */ }

class ApiError extends Error {
  constructor(status, code, message) { super(message); this.status = status; this.code = code; }
}

function headers() {
  return auth.key ? { authorization: 'Bearer ' + auth.key } : {};
}

function qs(params) {
  const u = new URLSearchParams();
  for (const k in params) {
    const v = params[k];
    if (v == null || v === '') continue;
    u.set(k, v);
  }
  const t = u.toString();
  return t ? '?' + t : '';
}

const BUSY_TRIES = 6;
/** GET a JSON route (under /api/v1/, or a path from the root when it starts with /). Asks
 * for a key on 401 or 403; when the server is busy (503) waits as long as it says and tries
 * again. */
async function api(path, params, opt = {}) {
  for (let busy = 0; ;) {
    const generation = auth.generation;
    const valid = () => {
      if (generation !== auth.generation || opt.signal?.aborted) throw new DOMException('Project changed', 'AbortError');
    };
    let r;
    try {
      r = await fetch((path[0] === '/' ? path : '/api/v1/' + path) + qs(params || {}), { headers: headers(), signal: opt.signal });
    } catch (e) {
      if (e.name === 'AbortError') throw e;
      throw new ApiError(0, 'network', 'Cannot reach the server.');
    }
    valid();
    if (r.status === 401 || r.status === 403) {
      const body = await r.json().catch(() => ({}));
      valid();
      await askKey(r.status, body.error && body.error.message);
      valid();
      continue;
    }
    if (!r.ok) {
      const body = await r.json().catch(() => ({}));
      const e = body.error || {};
      if (r.status === 503 && e.code === 'busy' && ++busy < BUSY_TRIES) {
        const s = Number(r.headers.get('retry-after')) || 5;
        const b = $('.boot');
        const msg = 'The server is busy. Trying again in ' + s + ' s.';
        if (b) b.textContent = msg; else say(msg, s * 1000);
        await new Promise((res) => setTimeout(res, s * 1000));
        if (b) b.textContent = 'Loading';
        continue;
      }
      throw new ApiError(r.status, e.code || 'error', e.message || 'Request failed (' + r.status + ')');
    }
    try {
      const data = await r.json();
      valid();
      return data;
    } catch (e) {
      if (e.name === 'AbortError') throw e;
      throw new ApiError(0, 'network', 'The answer of the server was cut off.');
    }
  }
}

/** Small cache of trace and session views, so going back and forth is instant. Kept for a
 * minute, and only when they ended a while ago: others may still get spans. */
const viewCache = new Map();
async function cachedView(path, signal, progress) {
  const old = viewCache.get(path);
  const now = Date.now();
  if (old && now - old.at < 60e3) return old.v;
  const v = await (path.startsWith('sessions/') ? sessionPages(path, signal, progress) : api(path, null, { signal }));
  viewCache.delete(path);
  if (now - Date.parse((v.trace || v.session).end_time) < 600e3) return v;
  viewCache.set(path, { v, at: now });
  if (viewCache.size > 16) viewCache.delete(viewCache.keys().next().value);
  return v;
}

/** A session view read in pages, so a session too large for one answer still opens. Each
 * page has the totals, traces and threads of the whole session, and the spans and content
 * of its own traces; content indexes are per page, and each thread keeps its place.
 * progress(text) says which part is loading (shown in the overlay that waits for it). */
async function sessionPages(path, signal, progress) {
  const view = { spans: [], content: [], threads: [] };
  const at = new Map();
  let cursor = null;
  let pages = 0;
  for (;;) {
    const page = await api(path, { limit: 10000, cursor }, { signal });
    pages++;
    const map = page.content.map((x) => {
      if (!at.has(x.id)) { at.set(x.id, view.content.length); view.content.push(x); }
      return at.get(x.id);
    });
    const one = (i) => (i == null ? i : map[i]);
    for (const sp of page.spans) {
      for (const k of ['system', 'tool_call', 'input_value', 'output_value']) if (sp[k] != null) sp[k] = one(sp[k]);
      for (const k of ['tool_definitions', 'input', 'output']) if (sp[k]) sp[k] = sp[k].map(one);
      view.spans.push(sp);
    }
    page.threads.forEach((t, j) => {
      if (!view.threads[j]) view.threads[j] = { messages: [] };
      for (const m of t.messages) view.threads[j].messages.push(map[m]);
    });
    view.session = page.session;
    view.traces = page.traces;
    cursor = page.next_cursor;
    if (!cursor) break;
    // What is in so far, as a view of its own (later pages add to the arrays), to show
    // before the rest is loaded.
    if (progress) progress('Loading a large session: part ' + (pages + 1), sessionView({ ...view, spans: view.spans.slice(), content: view.content.slice(), threads: view.threads.map((t) => ({ messages: t.messages.slice() })) }, pages));
  }
  return sessionView(view, pages);
}
/** A session view read in pages as one answer: threads with messages, spans in start order
 * across pages (times are decimal strings). */
function sessionView(view, pages) {
  view.threads = view.threads.filter((t) => t.messages.length);
  const cmp = (x, y) => (x < y ? -1 : x > y ? 1 : 0);
  if (pages > 1) view.spans.sort((a, b) => a.start_unix_nano.length - b.start_unix_nano.length || cmp(a.start_unix_nano, b.start_unix_nano) || cmp(a.trace_id, b.trace_id));
  return view;
}

const projectName = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const command = (text) => h('div', { class: 'command' }, h('code', { text }),
  btn('Copy', () => copy(text, 'Command'), { 'aria-label': 'Copy ' + text }));

function projectSetup() {
  const name = h('input', { placeholder: 'my-app', maxlength: 64, 'aria-label': 'New project name', autocomplete: 'off', spellcheck: 'false' });
  const commands = h('div', {});
  name.oninput = () => {
    const v = name.value;
    commands.replaceChildren();
    if (!v) return;
    if (!projectName.test(v)) {
      commands.append('Start with a lowercase letter or digit. Use only lowercase letters, digits, hyphens and underscores.');
      return;
    }
    commands.append('For the app (send only)', command('qulight key create ' + v + ' --scope ingest'),
      'For the viewer (read only)', command('qulight key create ' + v + ' --scope read'),
      'Paste the read key above. Give each teammate a separate key so you can revoke access individually.');
  };
  return h('details', { class: 'setup' }, h('summary', { text: 'Create a project on the server' }),
    h('p', { text: 'Enter a name to get the commands. Run them on the server with the same --data-dir or --config used at startup. The first key creates the project.' }),
    name, commands);
}

function askKey(status, message, active) {
  if (auth.waiting) return auth.waiting;
  auth.waiting = new Promise((resolve) => {
    const input = h('input', { type: 'password', autocomplete: 'off', spellcheck: 'false', placeholder: 'ql_...', 'aria-label': 'API key' });
    const remember = h('input', { type: 'checkbox' });
    const err = h('div', { class: 'r', role: 'alert' });
    const submit = h('button', { type: 'submit', text: active ? 'Switch project' : 'Use key' });
    const dlg = h('dialog', { id: 'project-access', 'aria-labelledby': 'key-h' },
      h('h2', { id: 'key-h', text: active ? 'Project ' + active.project : 'API key needed' }),
      active && h('p', { class: 'd' }, active.access, ' · ', h('a', { href: '#/storage', text: 'Storage and retention', onclick: () => dlg.close() })),
      h('p', { text: active ? 'Paste a read key to switch projects or change your access.'
        : 'Ask the server operator for a read key for your project.' }),
      h('form', { method: 'dialog', onsubmit: async (e) => {
        e.preventDefault();
        if (submit.disabled) return;
        const v = input.value.trim();
        // Other characters cannot be sent in a header.
        if (!/^[!-~]+$/.test(v)) { err.textContent = v ? 'This is not a key: keys have no spaces or special letters.' : 'Paste a key first.'; return; }
        // Verify before replacing a working key or discarding the current view.
        submit.disabled = input.disabled = true;
        err.textContent = '';
        try {
          const r = await fetch('/api/v1/me', { headers: { authorization: 'Bearer ' + v }, redirect: 'error', cache: 'no-store' });
          if (r.status === 403) { err.textContent = 'This key can only send data. Use a read key.'; return; }
          if (r.status === 401) { err.textContent = 'This server did not recognize that key.'; return; }
          if (!r.ok || !(await r.json()).project) throw new Error();
        } catch {
          err.textContent = 'Could not check the key. Check the server connection and try again.';
          return;
        } finally {
          submit.disabled = input.disabled = false;
          if (dlg.open && err.textContent) input.focus();
        }
        if (!dlg.open) return;
        const replacing = auth.key !== v;
        if (replacing && (active || auth.key)) {
          history.replaceState(null, '', '#/traces');
          remembered = null;
          navigations = 0;
        }
        auth.key = v;
        if (replacing) auth.generation++;
        viewCache.clear();
        if (replacing) {
          asking = null;
          clearTimeout(checkTimer);
          put('#project', '');
          $('#project').hidden = true;
          $('#project').onclick = null;
          $('#version').hidden = true;
          for (const old of document.querySelectorAll('dialog')) if (old !== dlg) old.remove();
          reload(true);
        }
        auth.remembered = remember.checked;
        try {
          if (remember.checked) localStorage.setItem(KEY_STORE, v);
          else localStorage.removeItem(KEY_STORE);
        } catch { /* ignore */ }
        dlg.close();
      } },
        input,
        h('label', {}, remember, 'Remember this key in this browser'),
        auth.remembered && h('p', { class: 'd', text: 'Switching removes the previously saved key.' }),
        err,
        h('div', { class: 'btns' }, active && btn('Cancel', () => dlg.close()), submit)),
      projectSetup());
    if (status === 403) err.textContent = 'This key cannot read. Ask for a read key.';
    else if (message && auth.key) err.textContent = message;
    dlg.addEventListener('close', () => { dlg.remove(); auth.waiting = null; showKeyButton(); showProject(); resolve(); });
    if (!active) dlg.addEventListener('cancel', (e) => e.preventDefault());
    document.body.append(dlg);
    dlg.showModal();
    input.focus();
  });
  return auth.waiting;
}

let asking = null, checkTimer, dismissed;
try { dismissed = sessionStorage.getItem('qulight.dismissed'); } catch { /* storage may be off */ }
function showProject() {
  if (asking) return;
  clearTimeout(checkTimer);
  const pending = api('me').then((me) => {
    if (asking !== pending) return;
    const access = { read: 'Read only', full: 'Read and send', admin: 'Read, send and delete', local: 'Local access without a key, including deletion', anonymous: 'Anonymous read and send' }[me.access];
    const project = $('#project');
    project.hidden = false;
    project.title = 'Switch project · ' + me.project + ' · ' + (access || me.access);
    put('#project', 'Project ' + me.project + (me.access ? ' / ' + me.access : ''));
    project.onclick = () => askKey(null, null, { project: me.project, access });
    if (!me.update) return;
    const u = me.update;
    const button = $('#version');
    const available = ['available', 'manual'].includes(u.status) && u.latest !== dismissed;
    button.hidden = false;
    button.textContent = available ? 'Update v' + u.latest : 'v' + me.version;
    button.classList.toggle('available', available);
    button.title = 'Qulight ' + me.version + ' · Updates';
    button.onclick = () => updateDialog(me, available);
    if (u.status !== 'off') checkTimer = setTimeout(showProject, u.status === 'checking' ? 3000 : 3600000);
  }, () => {}).finally(() => { if (asking === pending) asking = null; });
  asking = pending;
}

// All instructions are for the operator. No installation endpoints or third-party requests.
function updateDialog(me, available) {
  const u = me.update;
  const newer = ['available', 'manual'].includes(u.status);
  const note = (text) => h('p', { text });
  const checks = {
    off: 'Automatic checks are off. The server stays offline for updates.',
    checking: 'Checking for stable releases…',
    current: 'No newer stable release was found.',
    unavailable: 'The last check failed. Check the server log or try the command below.',
    manual: 'The automatic update could not start. Check the service log before retrying.',
    available: u.automatic ? 'Automatic updates are enabled. Check the update log if the version stays the same.' : 'A stable release is available.',
  };
  const image = 'ghcr.io/' + u.repo + ':' + (newer ? u.latest : 'latest');
  const dlg = dialog('updates', newer ? 'Qulight ' + u.latest + ' is available' : 'Qulight updates',
    note('Running v' + me.version + '. ' + (checks[u.status] || '')),
    newer && h('a', { href: 'https://github.com/' + u.repo + '/releases/tag/v' + u.latest,
      target: '_blank', rel: 'noreferrer', text: 'Read release notes on GitHub' }),
    u.container ? [
      note('On the Docker host, pull the image, then recreate the container with the same /data volume and settings.'),
      command('docker pull ' + image),
      note('For Compose, set the image to ' + image + ' and run docker compose up -d.'),
      u.mode === 'off' && note('For daily GitHub checks set QULIGHT_UPDATES=notify on the container.'),
    ] : [
      note(newer ? 'Run on the server to verify and install the update.' : 'Check once from the server without installing anything.'),
      command(newer ? 'qulight update' : 'qulight update --check'),
      newer && note(u.service ? 'The login service will restart briefly. If its health check fails, Qulight restores the previous executable.' :
        'Restart the server after installing.'),
      u.mode === 'off' && note('For daily GitHub checks, run this on the server and restart Qulight.'),
      u.mode === 'off' && command('qulight settings set updates notify'),
    ],
    u.mode === 'auto' && !u.automatic && note('Only the login service can install automatic updates. This server checks for releases only.'),
    u.mode !== 'off' && note('To disable checks, set updates = "off" in the server configuration and restart.'));
  if (available) $('.btns', dlg).prepend(btn('Dismiss this version', () => {
    dismissed = u.latest;
    try { sessionStorage.setItem('qulight.dismissed', dismissed); } catch { /* tab memory only */ }
    dlg.close();
    showProject();
  }));
}

function showKeyButton() {
  const old = $('#forget-key');
  if (old) old.remove();
  if (!auth.key) return;
  $('#help-btn').before(btn('Forget key', () => {
    auth.key = null;
    try { localStorage.removeItem(KEY_STORE); } catch { /* ignore */ }
    // A new document drops every retained list, selection, stream and pending
    // project or version response before another key can be used.
    $('#main').replaceChildren();
    put('#project', '');
    history.replaceState(null, '', '#/traces');
    location.reload();
  }, { id: 'forget-key', title: 'Remove the API key from this page' + (auth.remembered ? ' and this browser' : '') }));
}

/** Downloads an API answer as a file (with the key, so not a plain link). */
async function download(path, params, name) {
  try {
    const r = await fetch('/api/v1/' + path + qs(params), { headers: headers() });
    if (!r.ok) throw new Error('status ' + r.status);
    const url = URL.createObjectURL(await r.blob());
    const a = h('a', { href: url, download: name });
    document.body.append(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 5000);
  } catch (e) {
    say('Download failed: ' + e.message, 6000);
  }
}

/** DELETE /api/v1/traces with the key: the answer, or an Error with the server's message. */
async function deleteCall(params) {
  const r = await fetch('/api/v1/traces' + qs(params), { method: 'DELETE', headers: headers() });
  const body = await r.json().catch(() => ({}));
  if (!r.ok) {
    const m = (body.error && body.error.message) || 'Request failed (' + r.status + ')';
    throw new Error(r.status === 401 || r.status === 403 ? m + ' Deletes need a key with scope admin, or no key on the server\'s own machine.' : m);
  }
  return body;
}

// Freeze the exact IDs from the project the operator previewed. A new trace can
// join a session between preview and confirmation. Never repeat the session filter.
async function deleteChecked(kind, ids, done) {
  const isTraces = kind === 'traces';
  if (ids.length > (isTraces ? 500 : 100)) { say('Check fewer rows before deleting.', 6000); return; }
  const generation = auth.generation;
  const ensureProject = () => {
    if (generation !== auth.generation) throw new Error('Project changed. Select the rows again.');
  };
  // Keep URLs small enough for proxies, even with a full selection.
  const batches = (values) => Array.from({ length: Math.ceil(values.length / 100) }, (_, i) =>
    ({ trace_id: joinList(values.slice(i * 100, i * 100 + 100)) }));
  const selectors = isTraces ? batches(ids) : ids.map((session_id) => ({ session_id }));
  const snapshot = new Set();
  let project;
  try {
    for (const selector of selectors) {
      ensureProject();
      const p = await deleteCall({ ...selector, dry_run: 'true' });
      ensureProject();
      if (!Array.isArray(p.trace_ids) || p.trace_ids.length !== p.traces || !p.project ||
          p.trace_ids.some((id) => !/^[a-f0-9]{32}$/i.test(id))) throw new Error('No complete preview. For sessions over 10,000 traces, select individual traces instead.');
      project ??= p.project;
      if (project !== p.project) throw new Error('Project changed. Select the rows again.');
      for (const id of p.trace_ids) snapshot.add(id);
    }
  } catch (e) { say('Cannot delete: ' + e.message, 8000); return; }
  const traces = snapshot.size;
  if (!traces) { say('These traces are already gone. Refreshing the list.'); done(); return; }
  const asks = batches([...snapshot]);
  const noun = (n) => fmtInt(n) + ' trace' + (n === 1 ? '' : 's');
  const go = btn('Delete ' + noun(traces), async () => {
    go.disabled = true;
    dlg.querySelector('.btns button:last-child').disabled = true;
    dlg.addEventListener('cancel', (event) => event.preventDefault());
    let n = 0;
    try {
      ensureProject();
      const me = await api('me');
      ensureProject();
      if (me.project !== project) throw new Error('Project changed. Select the rows again.');
      for (const p of asks) {
        ensureProject();
        if (!dlg.isConnected) throw new Error('Confirmation closed.');
        n += (await deleteCall(p)).traces;
      }
      dlg.close();
      say('Deleted ' + noun(n) + '.', 4000);
      done();
    } catch (e) {
      dlg.close();
      say('Delete stopped: ' + e.message + (n ? ' (' + noun(n) + ' were deleted)' : ''), 8000);
      if (n) done();
    }
  }, { class: 'danger' });
  const dlg = dialog('delete-confirm', 'Delete ' + noun(traces) + '?',
    h('p', {}, 'Project ', h('strong', { text: project }), ' / All dates'),
    h('p', { text: noun(traces) + (isTraces ? '' : ' in the selected sessions') +
      ' will be removed from all views, totals and exports. This cannot be undone.' }),
    !isTraces && h('p', { text: 'New traces added after this preview will be kept.' }));
  dlg.querySelector('.btns').prepend(go);
  // Close has the focus (the safe choice): one Enter must not delete. Delete is a Tab away.
  dlg.querySelector('.btns').lastChild.focus();
}

/* -------------------------------------------------------------------- grid */

/** Row height in px; the same as --row in app.css. */
const ROW = typeof matchMedia === 'function' && matchMedia('(pointer: coarse)').matches ? 40 : 28;
/** When a Tab key last went down: a focus soon after it is the reader's, not the program's. */
let tabbed = -1e9;
if (typeof document !== 'undefined') document.addEventListener('keydown', (e) => { if (e.key === 'Tab') tabbed = performance.now(); }, true);
let gridSeq = 0;
/** The sheet the keyboard moves in: the last one used. */
let G = null;

/** A value as one cell of tab-separated text. Names and prompts come from traces: one that
 * starts like a formula (or with a quote, which spreadsheets take off first) gets an
 * apostrophe in front, so pasting it cannot run it. */
const safeCell = (v) => v.replace(/\s+/g, ' ').replace(/^ ?["=+\-@＝＋－＠]/, "'$&");

/** Rows as tab-separated text with a header. */
const tsvOf = (cols, rows, value) => [cols.map((c) => c.label)].concat(rows.map((r) => cols.map((c) => safeCell(value(r, c)))))
  .map((x) => x.join('\t')).join('\n');

/**
 * The table that draws every view: a cell cursor and a range of rows, as a table with
 * role grid (or treegrid). Only the rows in view are in the page, so 100,000 rows cost the
 * same as 30; `flat` draws all of them, as tall as their text.
 *
 * The table itself takes the focus and names its cursor cell in aria-activedescendant.
 * Options: check: a checkbox per row (key(row) names it, onCheck() hears of changes);
 * clickOpens: a click on a row opens it; sortable: the headers sort the rows; filter(key,
 * value): Ctrl or Cmd and a click on a value. rowMode: one target per row (trace and session
 * lists): the cursor is a row, not a cell, and no cell value goes to the search box.
 * links: only the links in it do something (dashboard): no row hover, no selection, the
 * cell cursor shows for the keyboard only. copyCells: a copy button in each cell.
 * Columns: { label, w: px (none: the rest), at: width in px it needs to show,
 *   n: right-aligned, text(row), full(row): value for the search box and copying,
 *   v(row): number for sums, bars and sorting, sv(row): sort value when not v, fmt(number),
 *   sum: the column the status bar adds up by default, bar: data bar, href(row),
 *   cell(row, td): fills the cell itself, filter(row): [key, value] to filter by }.
 */
class Grid {
  constructor(o) {
    Object.assign(this, { rows: [], unit: 'Row', sel: -1, anchor: -1, col: 0, trs: new Map(), id: 'g' + ++gridSeq, checked: new Set(), sort: null }, o);
    this.all = o.cols;
    this.cols = [];
    this.off = this.check ? 1 : 0;
    this.tbody = h('tbody');
    this.thead = h('thead');
    this.table = h('table', {
      role: o.tree ? 'treegrid' : 'grid', tabindex: '0', 'aria-label': o.label, 'aria-multiselectable': 'true', 'aria-keyshortcuts': o.keys,
      class: [o.tall && 'tall', o.rowMode && 'rowmode', o.links && 'links'].filter(Boolean).join(' ') || null,
      onfocus: () => {
        // Only a Tab into the table shows the cursor; focus from the program, or from a
        // click (which selects by itself), keeps it hidden.
        const tab = performance.now() - tabbed < 400;
        if (tab && (G !== this || !this.live)) this.select(Math.max(0, this.sel));
        else if (G !== this) this.select(Math.max(0, this.sel), undefined, { quiet: true });
      },
      onpointerdown: (e) => this.down(e), onpointerover: (e) => this.over(e), onclick: (e) => this.click(e),
      ondragstart: (e) => e.preventDefault(),
    }, this.thead, this.tbody);
    this.gaps = [0, 1].map(() => h('tr', { class: 'gap', 'aria-hidden': 'true' }, h('td')));
    this.el = h('div', { class: 'box ' + (o.cls || ''), onscroll: () => this.schedule() }, this.table);
    this.ro = new ResizeObserver(() => {
      const w = this.el.clientWidth;
      if (this.flat && w === this.width) return;
      this.width = w;
      this.schedule();
    });
    this.ro.observe(this.el);
    this.scale();
  }
  destroy() { this.ro.disconnect(); cancelAnimationFrame(this.raf); }
  focus() { this.table.focus({ preventScroll: true }); }

  /* Rows */
  set(rows) {
    this.rows = rows;
    this.order();
    this.clear();
    this.sel = this.anchor = Math.min(this.sel, rows.length - 1);
    this.schedule();
  }
  append(more) {
    this.rows = this.rows.concat(more);
    if (this.sort) {
      const keep = this.current();
      this.order();
      this.clear();
      if (keep) this.sel = this.anchor = this.rows.indexOf(keep);
    } else if (this.scale()) this.clear();
    this.total = null;
    if (G === this) this.status();
    this.schedule();
  }
  /** Puts the rows in the order of the sorted column; equal values keep their order, and
   * the Total row stays last. */
  order() {
    if (!this.sort) return;
    const { c, dir } = this.sort;
    const val = c.sv || c.v || ((r) => String((c.full || c.text)(r)).toLowerCase());
    const keyed = this.rows.filter((r) => !r.tot).map((r, i) => [val(r) ?? -Infinity, i, r]);
    keyed.sort((a, b) => (a[0] < b[0] ? -dir : a[0] > b[0] ? dir : 0) || a[1] - b[1]);
    this.rows = keyed.map((x) => x[2]).concat(this.rows.filter((r) => r.tot));
  }
  /** Sorts by a column of those shown; again: the other way round. */
  sortBy(j) {
    const c = this.cols[j];
    if (!this.sortable || !c) return;
    const dir = this.sort && this.sort.c === c ? -this.sort.dir : c.n || c.sv ? -1 : 1;
    this.sort = { c, dir };
    const keep = this.current();
    this.order();
    this.clear();
    this.head();
    if (keep) this.sel = this.anchor = this.rows.indexOf(keep);
    this.paint();
    if (G === this) this.show();
    say('Sorted by ' + c.label + (c.n || c.sv ? (dir < 0 ? ', biggest or newest first' : ', smallest or oldest first') : dir < 0 ? ', Z to A' : ', A to Z') + (this.more ? ' (the rows loaded so far)' : ''));
    if (this.onSort) this.onSort();
  }
  /** Checks or unchecks rows lo to hi. */
  toggle(lo, hi, on) {
    if (!this.check) return;
    for (const r of this.rows.slice(lo, hi + 1)) if (!r.tot) { if (on) this.checked.add(this.key(r)); else this.checked.delete(this.key(r)); }
    this.mark();
    this.total = null;
    if (G === this) this.status();
    if (this.onCheck) this.onCheck();
  }
  /** Space: checks the cursor's row (or the range), or unchecks it when it is checked. */
  toggleHere() {
    const [lo, hi] = this.range();
    const r = this.rows[this.sel];
    if (r) this.toggle(lo, hi, !this.checked.has(this.key(r)));
  }
  picked() { return this.check && this.checked.size ? this.rows.filter((r) => this.checked.has(this.key(r))) : null; }
  /** Puts rows in front (newest first); keeps what the reader sees in place. */
  prepend(more, max) {
    this.rows = more.concat(this.rows).slice(0, max);
    const keep = this.el.scrollTop > 0;
    const shift = (i) => (i < 0 ? i : Math.min(i + more.length, this.rows.length - 1));
    this.sel = shift(this.sel);
    this.anchor = shift(this.anchor);
    this.clear();
    this.paint();
    if (keep) this.el.scrollTop += more.length * ROW;
    if (G === this) this.show();
  }
  clear() {
    for (const tr of this.trs.values()) tr.remove();
    this.trs.clear();
    this.total = null;
    this.scale();
  }
  /** Finds the biggest value of each data bar column; true when one changed. */
  scale() {
    let changed = false;
    for (const c of this.all) {
      if (!c.bar) continue;
      const max = this.rows.reduce((a, r) => Math.max(a, c.v(r)), 0);
      if (max !== c.max) { c.max = max; changed = true; }
    }
    return changed;
  }

  /* Drawing */
  schedule() {
    if (!this.raf) this.raf = requestAnimationFrame(() => { this.raf = 0; this.paint(); });
  }
  /** Picks the columns that fit and draws the header when they changed. */
  layout() {
    // Kept until the size changes: reading it between rows makes the browser lay out each time.
    const w = this.width ||= this.el.clientWidth || innerWidth;
    const px = (c) => (c.w > 0 ? c.w : c.w ? (parseFloat(c.w) * w) / 100 : 160);
    let cols = this.all.filter((c) => !(c.at > w));
    // The column without a width gets at least 160 px: others go, the widest-only ones first.
    while (!this.wide && cols.reduce((a, c) => a + px(c), this.off * 36) > w) {
      const least = Math.max(...cols.map((c) => c.at || 0));
      if (!least) break;
      cols = cols.filter((c) => c.at !== least);
    }
    if (cols.length === this.cols.length) return;
    const at = this.cols[this.col] || this.start;
    this.cols = cols;
    this.col = Math.max(0, cols.indexOf(at));
    this.clear();
    this.head();
    // A wide table scrolls sideways instead of dropping columns.
    if (this.wide) this.table.style.minWidth = cols.reduce((a, c) => a + (c.w || 160), 0) + 'px';
    for (const g of this.gaps) g.firstChild.colSpan = cols.length + this.off;
    if (G === this) this.show();
  }
  /** The header row: a box to check every row, and a button per column that sorts by it. */
  head() {
    if (this.check) this.allBox = h('input', { type: 'checkbox', tabindex: '-1', 'aria-label': 'Select all rows loaded' });
    this.thead.replaceChildren(h('tr', { 'aria-rowindex': 1 }, this.check ? h('th', { class: 'ck', scope: 'col' }, this.allBox) : null, this.cols.map((c, j) => {
      const on = this.sort && this.sort.c === c;
      const th = h('th', { scope: 'col', class: c.head ? 'tl' : c.n ? 'n' : null, 'aria-sort': on ? (this.sort.dir > 0 ? 'ascending' : 'descending') : null },
        this.sortable && !c.head ? h('button', { type: 'button', class: 'sh', tabindex: '-1', title: 'Sort by ' + c.label + ' (s)', onclick: () => this.sortBy(j) }, c.label, on ? (this.sort.dir > 0 ? ' ▴' : ' ▾') : '') : c.head || c.label);
      if (c.w) th.style.width = c.w > 0 ? c.w + 'px' : c.w;
      return th;
    })));
  }
  paint() {
    this.layout();
    const n = this.rows.length;
    let a = 0;
    let b = n;
    if (!this.flat) {
      const top = this.el.scrollTop;
      // Some rows more than fit, so none are missing while scrolling; after a far jump only
      // one, as every row is new then.
      const spare = Math.abs(top - this.top) < 10 * ROW ? 6 : 1;
      this.top = top;
      a = Math.min(n, Math.max(0, Math.floor(top / ROW) - spare));
      b = Math.min(n, Math.ceil((top + (this.el.clientHeight || 800)) / ROW) + spare);
      this.table.setAttribute('aria-rowcount', this.more ? -1 : n + 1);
    }
    for (const [i, tr] of this.trs) if (i < a || i >= b) { tr.remove(); this.trs.delete(i); }
    const [g0, g1] = this.gaps;
    if (!g0.parentNode) this.tbody.append(g0, g1);
    g0.firstChild.style.height = a * ROW + 'px';
    g1.firstChild.style.height = (n - b) * ROW + 'px';
    g0.hidden = !a;
    g1.hidden = b === n;
    let last = g0;
    for (let i = a; i < b; i++) {
      let tr = this.trs.get(i);
      if (!tr) this.trs.set(i, tr = this.tr(i));
      if (last.nextSibling !== tr) last.after(tr);
      last = tr;
    }
    this.mark();
    if (this.onEnd && n && b >= n - 40) this.onEnd();
  }
  tr(i) {
    const r = this.rows[i];
    const id = this.id + '-' + i;
    return h('tr', { 'data-i': i, id: this.rowMode ? id : null, 'aria-rowindex': i + 2, class: r.tot ? 'tot' : r.fresh ? 'new' : null, ...(this.attrs && this.attrs(r)) },
      this.check ? h('td', { class: 'ck' }, r.tot ? null : h('input', { type: 'checkbox', tabindex: '-1', 'aria-label': 'Select ' + (this.name ? this.name(r) : 'row ' + (i + 1)) })) : null,
      this.cols.map((c, j) => {
        // fv: a value Ctrl or Cmd and a click filters by (underlined on row hover).
        const cls = (c.n ? 'n ' : '') + (this.filter && c.filter ? 'fv ' : '') + (typeof c.cls === 'function' ? c.cls(r) : c.cls || '');
        const td = h('td', { id: id + '-' + j, class: cls.trim() || null });
        if (c.cell) c.cell(r, td);
        else if (c.href && c.href(r)) td.append(h('a', { href: c.href(r), tabindex: '-1', text: c.text(r) }));
        else td.textContent = c.text(r);
        if (this.copyCells && td.textContent) td.append(btn('⧉', () => copy(this.value(r, c), c.label), { class: 'cp', tabindex: '-1', 'aria-label': 'Copy ' + c.label, title: 'Copy ' + c.label }));
        if (c.bar && c.max && !r.tot) {
          td.classList.add('bar');
          td.style.setProperty('--w', (c.v(r) / c.max) * 100 + '%');
        }
        return td;
      }));
  }

  /* Cursor and selection */
  range() { return [Math.min(this.sel, this.anchor), Math.max(this.sel, this.anchor)]; }
  mark() {
    const [lo, hi] = this.range();
    const mine = G === this && this.live;
    this.table.classList.toggle('idle', !this.live);
    for (const x of this.table.querySelectorAll('.cur, .on')) x.classList.remove('cur', 'on');
    for (const [i, tr] of this.trs) {
      tr.setAttribute('aria-selected', mine && !this.links && i >= lo && i <= hi);
      if (!this.check) continue;
      const on = this.checked.has(this.key(this.rows[i]));
      tr.classList.toggle('ckd', on);
      const box = tr.cells[0].firstChild;
      if (box) box.checked = on;
    }
    if (this.allBox) {
      const n = this.rows.filter((r) => !r.tot).length;
      this.allBox.checked = n > 0 && this.checked.size >= n;
      this.allBox.indeterminate = this.checked.size > 0 && !this.allBox.checked;
    }
    const tr = this.trs.get(this.sel);
    if (mine && tr && this.rowMode) {
      // One target per row: the cursor is the row.
      tr.classList.add('cur');
      this.table.setAttribute('aria-activedescendant', tr.id);
    } else if (mine && tr) {
      tr.cells[this.col + this.off].classList.add('cur');
      this.thead.rows[0].cells[this.col + this.off].classList.add('on');
      this.table.setAttribute('aria-activedescendant', this.id + '-' + this.sel + '-' + this.col);
    } else this.table.removeAttribute('aria-activedescendant');
  }
  /** Moves the cursor to a cell. extend: keep the other end of the range. */
  select(i, j = this.col, { extend, scroll, quiet } = {}) {
    if (!this.rows.length) return;
    // quiet: the cursor is placed but not shown until the reader acts (keys, a click, Tab).
    if (!quiet) this.live = true;
    const was = G;
    const old = this.rows[this.sel];
    G = this;
    if (was && was !== this) was.mark();
    this.sel = Math.max(0, Math.min(this.rows.length - 1, i));
    this.col = Math.max(0, Math.min(Math.max(0, this.cols.length - 1), j));
    if (!extend || this.anchor < 0) this.anchor = this.sel;
    if (scroll && !this.flat) {
      // Near enough for the row to be drawn; scrollIntoView below does the rest.
      const y = this.sel * ROW;
      const room = this.el.clientHeight - 2 * ROW;
      this.el.scrollTop = Math.max(y - room, Math.min(y, this.el.scrollTop));
    }
    this.paint();
    if (scroll) (this.rowMode ? this.trs.get(this.sel) : this.trs.get(this.sel).cells[this.col + this.off]).scrollIntoView({ block: 'nearest', inline: 'nearest' });
    this.show();
    const r = this.rows[this.sel];
    if (this.onSelect && r !== old) this.onSelect(r);
  }
  move(di, dj, extend) {
    if (this.rowMode) dj = 0;
    // The first key into a list with a hidden cursor shows it on the first row.
    if (!this.live && this.sel >= 0 && !extend) { this.select(this.sel, this.col, { scroll: true }); return; }
    const i = this.sel + di;
    const next = di < 0 ? this.prev : this.next;
    // Past the edge of a sheet the cursor goes to the one above or below it.
    if (!extend && di && next && (i < 0 || i >= this.rows.length)) {
      next.select(di < 0 ? next.rows.length - 1 : 0, next.col, { scroll: true });
      next.focus();
    } else this.select(i, this.col + dj, { extend, scroll: true });
  }
  current() { return this.rows[this.sel]; }
  value(r, c) { return String((c.full || c.text)(r)); }
  /** Search box and status bar: the cell, its row, the sum of the selection. */
  show() {
    const r = this.current();
    const c = this.cols[this.col];
    if (!r || !c) return;
    // Lists and the dashboard have no cell to show: the search box keeps the query.
    bar.show(this.rowMode || this.links ? '' : this.value(r, c));
    this.status();
  }
  status() {
    const n = this.rows.length && this.rows[this.rows.length - 1].tot ? this.rows.length - 1 : this.rows.length;
    const [lo, hi] = this.range();
    if (this.sel >= 0) put('#row', this.sel < n ? this.unit + ' ' + fmtInt(this.sel + 1) + ' of ' + fmtInt(n) + (this.more ? '+' : '') + (this.sort ? ', by ' + this.sort.c.label + (this.more ? ' (loaded rows only)' : '') : '') : 'Total');
    const picked = this.picked();
    const some = picked || hi > lo;
    const here = this.cols[this.col];
    const c = some && here && here.v ? here : this.all.find((x) => x.sum);
    if (n < 2 && !picked) { put('#row', ''); put('#sum', ''); return; }
    if (!some && this.total) { put('#sum', this.total); return; }
    const rows = picked || (some ? this.rows.slice(lo, hi + 1) : this.rows).filter((r) => !r.tot);
    const what = picked ? ' selected' : ' rows';
    let text = some ? fmtInt(rows.length) + what : '';
    if (c) {
      const f = c.fmt || fmtInt;
      const sum = rows.reduce((a, r) => a + (c.v(r) || 0), 0);
      if (c.label === 'Cost' && rows.some(priceCoverage)) {
        text = rows.every(priceCoverage) && !sum && !rows.some((r) => r.cost_call_count > r.unpriced_count)
          ? rows.some((r) => tokens(r.usage)) ? 'No matching rates' : 'No token usage reported'
          : 'Known cost ' + f(sum) + ' (some usage or rates missing)';
      } else text = 'Sum of ' + c.label + ' (' + fmtInt(rows.length) + what + ') ' + f(sum) + (some && rows.length ? ', average ' + f(sum / rows.length) : '');
    }
    if (!some) this.total = text;
    put('#sum', text);
  }
  /** The checked rows, else the selected ones, for the clipboard, tab-separated with a
   * header; one row: its cell. */
  tsv() {
    const picked = this.picked();
    if (picked) return tsvOf(this.cols, picked, (r, c) => this.value(r, c));
    const [lo, hi] = this.range();
    if (lo < 0) return '';
    if (lo === hi && !this.rowMode) return this.value(this.rows[lo], this.cols[this.col]);
    return tsvOf(this.cols, this.rows.slice(lo, hi + 1), (r, c) => this.value(r, c));
  }
  /** Enter: opens the row, or follows the link in the cell. */
  activate() {
    const a = this.table.querySelector('.cur a');
    if (!this.current()) return;
    if (this.open) this.open(this.current(), this.cols[this.col]);
    else if (a) a.click();
  }

  /* Mouse and touch: a click on a row opens it (clickOpens; else click a cell to select it
   * and again to open its row); drag (or Shift and click) to select rows; Ctrl or Cmd and a
   * click on a value filters by it. Links work as links. */
  at(e) {
    const td = e.target.closest('tbody td, tbody th');
    return td && td.parentNode.dataset.i ? [+td.parentNode.dataset.i, Math.max(0, td.cellIndex - this.off)] : null;
  }
  down(e) {
    const p = this.at(e);
    const mouse = e.pointerType === 'mouse';
    this.drag = this.moved = false;
    this.again = !!p && G === this && p[0] === this.sel && this.sel === this.anchor && (!mouse || p[1] === this.col);
    // The dashboard selects nothing: only its links act.
    if (this.links || !p || !mouse || e.button || modKey(e) || e.target.closest('button, input, .ck')) return;
    this.drag = true;
    // On a link the cursor stays until the pointer leaves the row: then it is a drag.
    this.from = e.target.closest('a') && !e.shiftKey ? p : null;
    if (!this.from) this.select(...p, { extend: e.shiftKey });
  }
  over(e) {
    const p = this.drag && e.buttons & 1 && this.at(e);
    if (!p || (this.from || [this.sel])[0] === p[0]) return;
    if (this.from) this.select(...this.from);
    this.from = null;
    this.moved = true;
    this.select(p[0], this.col, { extend: true, scroll: true });
  }
  click(e) {
    if (this.allBox && e.target === this.allBox) { this.toggle(0, this.rows.length - 1, e.target.checked); return; }
    if (e.target.closest('button')) return;
    const p = this.at(e);
    if (p && e.target.closest('.ck')) {
      const on = !this.checked.has(this.key(this.rows[p[0]]));
      const from = e.shiftKey && this.lastCheck != null ? this.lastCheck : p[0];
      this.toggle(Math.min(from, p[0]), Math.max(from, p[0]), on);
      this.lastCheck = p[0];
      return;
    }
    if (p && modKey(e) && this.filter) {
      e.preventDefault();
      const el = e.target.closest('[data-k]');
      const c = this.cols[p[1]];
      const f = el ? [el.dataset.k, el.dataset.v] : c.filter && c.filter(this.rows[p[0]]);
      if (f && f[1]) this.filter(f[0], String(f[1])); else say('No value to filter by in this cell');
      return;
    }
    if (e.target.closest('a')) { if (e.shiftKey) e.preventDefault(); return; }
    if (!p || this.links) return;
    if (this.clickOpens && !e.shiftKey && !this.moved) { this.select(...p); this.activate(); }
    else if (this.again && !e.shiftKey) this.activate();
    else if (!this.drag) this.select(...p);
  }
}

/** Joins the sheets of a page, so j and k go from one to the next. */
function chain(grids) {
  grids.forEach((g, i) => { g.prev = grids[i - 1]; g.next = grids[i + 1]; });
}

/* ----------------------------------------------------------------- routing */

// Without a prototype: names from the address such as "constructor" are not found in them.
const VIEWS = { __proto__: null };
let current = null;
/** Views with a time range, the parameters that hold it, and the range chosen last. */
const RANGED = ['traces', 'sessions', 'dashboard'];
const RANGE_KEYS = ['range', 'day', 'from', 'to'];
let remembered = null;
const ranges = { __proto__: null, '1h': 3600e3, '24h': 86400e3, '7d': 7 * 86400e3, '30d': 30 * 86400e3 };
const FILTER_LABEL = { __proto__: null, q: 'Contains', q_match: 'Match', q_all: 'Contains', q_not: 'Does not contain', q_regex: 'Matches regex', model: 'Model', provider: 'Provider', service: 'Service', source: 'Source', kind: 'Kind', name: 'Name', agent: 'Agent', user: 'User', session_id: 'Session', status: 'Status', min_cost: 'Cost at least', max_cost: 'Cost at most', min_tokens: 'Tokens at least', max_tokens: 'Tokens at most' };
const FILTER_KEYS = Object.keys(FILTER_LABEL);
/** Text conditions: each holds a list of texts, comma-separated with `\,` for a comma, as the API reads them. */
const TEXT_KEYS = ['q', 'q_all', 'q_not', 'q_regex'];
const LIST_KEYS = ['q_all', 'q_not', 'q_regex'];
/** The values of a list parameter (as the API splits them). */
const splitList = (v) => (v || '').split(/(?<!\\),/).map((x) => x.replaceAll('\\,', ',').trim()).filter(Boolean);
const joinList = (list) => list.map((x) => x.replaceAll(',', '\\,')).join(',');
/** The parameters of the overlay: what is open over the view, not the view itself. */
const OVERLAY_KEYS = ['trace', 'session', 'tab', 'span'];

/** A part of the address; a broken one (a lone %) as it is. */
function decode(part) {
  try { return decodeURIComponent(part); } catch { return part; }
}
function parseHash() {
  const [path, query] = location.hash.replace(/^#\/?/, '').split('?');
  return { parts: path.split('/').map(decode), params: new URLSearchParams(query || '') };
}
const hashOf = (parts, params) => '#/' + parts.map(encodeURIComponent).join('/') + (String(params || '') ? '?' + params : '');

/** Goes to an address; when it is the one shown, loads it again. */
function goTo(hash) {
  if (hash === location.hash) reload(); else location.hash = hash;
}
/** Shows the same view with other parameters. */
function setParams(params, replace) {
  const hash = hashOf(parseHash().parts, params);
  if (!replace) { goTo(hash); return; }
  history.replaceState(null, '', hash);
  // Not a step that Esc could go back.
  navigations--;
  route();
}

/** A time from the address (an ISO time or a date) in ms, or NaN. */
const timeParam = (v) => Date.parse(/^\d{4}-\d\d-\d\d$/.test(v || '') ? v + 'T00:00:00Z' : v || '');

function apiFilters(params, withRange = true) {
  const out = {};
  // The live tail takes span fields only: no text conditions.
  for (const k of FILTER_KEYS) if (params.get(k) && (withRange || !TEXT_KEYS.includes(k) && k !== 'q_match')) out[k] = params.get(k);
  if (!withRange) return out;
  const day = Date.parse((params.get('day') || '') + 'T00:00:00Z');
  const from = timeParam(params.get('from'));
  const to = timeParam(params.get('to'));
  if (day) {
    out.from = new Date(day).toISOString();
    out.to = new Date(day + 86400e3).toISOString();
  } else if (from || to) {
    out.from = new Date(from || (to || Date.now()) - ranges['7d']).toISOString();
    if (to) out.to = new Date(to).toISOString();
  } else out.from = new Date(Date.now() - (ranges[params.get('range')] || ranges['7d'])).toISOString();
  return out;
}

/** The address of the view shown, without the overlay. */
function baseKey() {
  const { parts, params } = parseHash();
  for (const k of OVERLAY_KEYS) params.delete(k);
  return parts.join('/') + '?' + params;
}

let navigations = 0;
function route() {
  const { parts, params } = parseHash();
  navigations++;
  // Old addresses: a trace or session opens over its list; usage is the dashboard.
  // Any other address (such as `/`, where the app opens) is the traces list: written out, so
  // opening a trace over it and going back keep the same list.
  const old = { trace: 'traces', session: 'sessions', usage: 'dashboard' }[parts[0]];
  if (old || !VIEWS[parts[0]]) {
    if (old && parts[0] !== 'usage') params.set(parts[0], parts[1] || '');
    history.replaceState(null, '', hashOf([old || 'traces'], params));
    navigations--;
    route();
    return;
  }
  const name = parts[0];
  // The time range follows the reader from view to view. An address that names its own
  // range wins (and is remembered); one that names none gets the remembered range.
  if (RANGED.includes(name)) {
    if (RANGE_KEYS.some((k) => params.get(k))) {
      if (!params.get('day')) remembered = ['range', 'from', 'to'].filter((k) => params.get(k)).map((k) => [k, params.get(k)]);
    } else if (remembered) {
      for (const [k, v] of remembered) params.set(k, v);
      history.replaceState(null, '', hashOf(parts, params));
      navigations--;
      route();
      return;
    }
  }
  const key = baseKey();
  if (!current || current.key !== key) {
    closeOverlay(true);
    if (current && current.destroy) current.destroy();
    G = null;
    bar.show('');
    put('#row', '');
    put('#sum', '');
    current = VIEWS[name](parts, params);
    current.key = key;
    current.name = name;
    $('#main').replaceChildren(current.el);
    if (current.grid) { G = current.grid; G.paint(); G.focus(); }
    for (const a of document.querySelectorAll('nav a')) {
      if (a.getAttribute('href') === '#/' + name) a.setAttribute('aria-current', 'page');
      else a.removeAttribute('aria-current');
    }
    document.title = current.title + ' · Qulight Observability';
  }
  syncOverlay(params);
}
function reload(resetProject = false) {
  closeOverlay(true);
  if (current && current.destroy) current.destroy();
  if (resetProject) { lastRow.clear(); kept.clear(); }
  else { lastRow.delete(baseKey()); kept.delete(baseKey()); }
  viewCache.clear();
  current = null;
  route();
}

/* ----------------------------------------------------------------- overlay */

/** The trace or session open over the view: { kind, id, ctx, el, under, pushed }. */
let overlay = null;

/** The address of the view shown with a trace or session open over it. */
function overlayHref(kind, id, extra) {
  const { parts, params } = parseHash();
  for (const k of OVERLAY_KEYS) params.delete(k);
  params.set(kind, id);
  for (const k in extra || {}) params.set(k, extra[k]);
  return hashOf(VIEWS[parts[0]] ? parts : ['traces'], params);
}

function syncOverlay(params) {
  const kind = params.get('trace') ? 'trace' : params.get('session') ? 'session' : null;
  const id = kind && params.get(kind);
  if (!kind) { closeOverlay(); return; }
  if (overlay && overlay.kind === kind && overlay.id === id) {
    if (overlay.ctx.update) overlay.ctx.update();
    return;
  }
  const under = overlay ? overlay.under : G;
  closeOverlay(true);
  const ctx = detailView(kind, id);
  const label = (kind === 'trace' ? 'Trace ' : 'Session ') + shortId(id);
  const close = btn('Close', () => ctx.back(), { class: 'x', title: 'Close (Esc)' });
  const el = h('div', { class: 'ov', onclick: (e) => { if (e.target === el) ctx.back(); } },
    h('div', { class: 'ov-in', role: 'dialog', 'aria-modal': 'true', 'aria-label': label }, close, ctx.el));
  overlay = { kind, id, ctx, el, under, pushed: navigations > 1 };
  // Back where the reader came from; from a shared address, to the view under it.
  ctx.back = () => {
    if (overlay && overlay.pushed) { history.back(); return; }
    const { params: p } = parseHash();
    for (const k of OVERLAY_KEYS) p.delete(k);
    setParams(p);
  };
  for (const s of ['#main', 'header']) $(s).inert = true;
  document.body.append(el);
  G = null;
  bar.show('');
  close.focus();
  document.title = label + ' · Qulight Observability';
}

/** Closes the overlay; unless another opens, the view under it gets the keys back. */
function closeOverlay(switching) {
  if (!overlay) return;
  const under = overlay.under;
  overlay.ctx.destroy();
  overlay.el.remove();
  overlay = null;
  for (const s of ['#main', 'header']) $(s).inert = false;
  if (switching || !current) return;
  G = under || current.grid || null;
  if (G) { G.mark(); G.show(); G.focus(); }
  document.title = current.title + ' · Qulight Observability';
}

/* ------------------------------------------------- formula bar and filters */

const BOUNDS = { 'cost>': 'min_cost', 'cost<': 'max_cost', 'tokens>': 'min_tokens', 'tokens<': 'max_tokens' };
const CLAUSE = /([a-z_]+)(:|[<>]=?)("(?:\\"|[^"])*"|[^\s"]+)|"[^"]*"|\S+/gi;

/** A clause such as model:gpt-5 or cost>0.1 as [parameter, value], or null for plain text. */
function clause([, key, op, value]) {
  if (!key) return null;
  key = key.toLowerCase();
  const k = op === ':' ? { session: 'session_id', text: 'q', word: 'q_word', not: 'q_not', regex: 'q_regex' }[key] || key : BOUNDS[key + op[0]];
  return (FILTER_LABEL[k] && k !== 'q_all') || k === 'q_word' ? [k, value[0] === '"' ? value.slice(1, -1).replaceAll('\\"', '"') : value] : null;
}
/** Whether the address searches q as whole words (the word index of the API). */
const wordSearch = (params) => params.get('q_match') === 'word' && !!params.get('q');
/** Reads what is typed in the search box: filters, and the rest as text to search for.
 * Each `text:` is one more text that must appear; `not:` and `regex:` stack the same way.
 * `word:` is a text that must appear as whole words (one at most: the API matches only q
 * by words). */
function parseQuery(text) {
  const out = {};
  const words = [];
  const texts = [];
  const lists = { q_not: [], q_regex: [] };
  let word = null;
  let found = false;
  for (const m of text.matchAll(CLAUSE)) {
    const c = clause(m);
    found ||= !!c;
    if (!c) words.push(m[0]);
    else if (c[0] === 'q') texts.push(c[1]);
    else if (c[0] === 'q_word') { if (word === null) word = c[1]; else texts.push(c[1]); }
    else if (lists[c[0]]) lists[c[0]].push(c[1]);
    else out[c[0]] = c[1];
  }
  // Without filters the text is searched as typed, spaces included.
  const q = found ? words.join(' ') : text.trim();
  if (q) texts.unshift(q);
  if (word !== null) {
    out.q = word;
    out.q_match = 'word';
    if (texts.length) out.q_all = joinList(texts);
  } else {
    if (texts.length) out.q = texts[0];
    if (texts.length > 1) out.q_all = joinList(texts.slice(1));
  }
  for (const k in lists) if (lists[k].length) out[k] = joinList(lists[k]);
  return out;
}
/** The filters of an address as search box text; parseQuery reads it back. */
function queryText(params) {
  const quote = (v) => '"' + v.replaceAll('"', '\\"') + '"';
  const words = wordSearch(params);
  return FILTER_KEYS.filter((k) => params.get(k) && !(k === 'q_match' && words)).map((k) => {
    const v = params.get(k);
    if (k === 'q' && words) return 'word:' + quote(v);
    if (k === 'q') return [...v.matchAll(CLAUSE)].some(clause) ? 'text:' + quote(v) : v;
    if (LIST_KEYS.includes(k)) return splitList(v).map((x) => ({ q_all: 'text:', q_not: 'not:', q_regex: 'regex:' }[k] + quote(x))).join(' ');
    return (Object.keys(BOUNDS).find((b) => BOUNDS[b] === k) || (k === 'session_id' ? 'session' : k) + ':') + (/[\s"]/.test(v) ? quote(v) : v);
  }).join(' ');
}

/** The search box: shows the value under the cursor, and takes a query while focused. */
const bar = {
  text: '',
  show(text) {
    this.text = text.slice(0, 2000).replace(/\s+/g, ' ');
    const el = $('#search');
    if (document.activeElement !== el) el.value = this.text;
  },
  start() {
    const el = $('#search');
    el.placeholder = 'Search text, paste a trace ID, or filter: model:gpt-5 status:error not:"test" regex:"order \\d+" word:timeout';
    el.addEventListener('focus', () => { el.value = queryText(parseHash().params); el.select(); });
    el.addEventListener('blur', () => { el.value = this.text; });
    el.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' && !e.isComposing) {
        const id = /^(?:trace:)?([0-9a-f]{32})$/i.exec(el.value.trim());
        if (id) location.hash = overlayHref('trace', id[1].toLowerCase());
        else this.run(parseQuery(el.value));
      }
      else if (e.key !== 'Escape') return;
      el.blur();
      if (G) G.focus();
    });
  },
  /** Text can be searched in lists only: from any other view it goes to Traces. */
  run(found) {
    const { params } = parseHash();
    for (const k of [...FILTER_KEYS, ...OVERLAY_KEYS]) params.delete(k);
    for (const k in found) params.set(k, found[k]);
    if (current.filters && (current.search || !TEXT_KEYS.some((k) => found[k]))) { setParams(params); return; }
    params.delete('metric');
    location.hash = hashOf(['traces'], params);
  },
};

/** Shows the view with one more filter; a text condition is added to those there. */
function addFilter(key, value) {
  const { parts, params } = parseHash();
  for (const k of OVERLAY_KEYS) params.delete(k);
  if (key === 'q_word') {
    // Whole words: the API matches q by words, so the new text becomes q and a text
    // already there moves to q_all (which always matches anywhere).
    if (wordSearch(params)) { say('Only one whole-word text at a time: remove the other one first.', 6000); return; }
    if (params.get('q')) params.set('q_all', joinList([params.get('q'), ...splitList(params.get('q_all'))]));
    params.set('q', value);
    params.set('q_match', 'word');
    key = 'q';
  } else {
    if (key === 'q') {
      if (params.get('q')) key = 'q_all';
      else params.delete('q_match');
    }
    if (LIST_KEYS.includes(key)) params.set(key, joinList([...splitList(params.get(key)), value]));
    else params.set(key, ['model', 'provider', 'service', 'source', 'kind', 'name', 'agent', 'user'].includes(key) ? joinList([value]) : value);
  }
  const view = current && current.filters && (current.search || !TEXT_KEYS.includes(key)) ? parts : ['traces'];
  goTo(hashOf(view, params));
}
/** Takes one value out of a filter (one text of a list, or the whole filter). */
function dropFilter(params, key, value) {
  const p = new URLSearchParams(params);
  for (const k of OVERLAY_KEYS) p.delete(k);
  if (key === 'q' || LIST_KEYS.includes(key)) {
    // The texts that must appear are q and q_all: the first left is q.
    const all = key === 'q' || key === 'q_all';
    const list = all ? [p.get('q') || '', ...splitList(p.get('q_all'))].filter(Boolean) : splitList(p.get(key));
    // The q chip is q itself; a q_all chip with the same text is one of the others.
    const i = key === 'q_all' && p.get('q') ? list.indexOf(value, 1) : list.indexOf(value);
    if (i >= 0) list.splice(i, 1);
    // q matched as whole words: gone with it (the next text matches anywhere).
    if (all && i === 0) p.delete('q_match');
    if (all) {
      p.delete('q'); p.delete('q_all');
      if (list.length) p.set('q', list[0]);
      if (list.length > 1) p.set('q_all', joinList(list.slice(1)));
    } else if (list.length) p.set(key, joinList(list)); else p.delete(key);
  } else if (key === 'from') { p.delete('from'); p.delete('to'); } else p.delete(key);
  return p;
}

const dtInput = (ms) => { const d = new Date(ms - new Date(ms).getTimezoneOffset() * 60e3); return d.toISOString().slice(0, 16); };

/** A dialog to pick the start and end of the range, in local time. */
function rangeDialog(params) {
  const f = apiFilters(params);
  const from = h('input', { type: 'datetime-local', value: dtInput(Date.parse(f.from)), required: true });
  const to = h('input', { type: 'datetime-local', value: dtInput(f.to ? Date.parse(f.to) : Date.now()), required: true });
  const err = h('div', { class: 'r', role: 'alert' });
  const dlg = dialog('range', 'Time range', h('form', { onsubmit: (e) => {
    e.preventDefault();
    const a = new Date(from.value).getTime();
    const b = new Date(to.value).getTime();
    if (!(a < b)) { err.textContent = 'The start must be before the end.'; return; }
    const p = new URLSearchParams(params);
    for (const k of ['range', 'day', ...OVERLAY_KEYS]) p.delete(k);
    p.set('from', new Date(a).toISOString());
    p.set('to', new Date(b).toISOString());
    dlg.close();
    setParams(p);
  } }, h('label', {}, 'From ', from), h('label', {}, 'To ', to), h('p', { class: 'd', text: 'Local time. Spans that start in the range are shown.' }), err, h('button', { type: 'submit', text: 'Show' })));
  from.focus();
}

const FIELDS = [['q', 'Text contains'], ['q_not', 'Text does not contain'], ['q_regex', 'Text matches regex'], ['model', 'Model is'], ['provider', 'Provider is'],
  ['service', 'Service is'], ['source', 'Source is'], ['kind', 'Kind is'], ['name', 'Span name is'], ['agent', 'Agent is'], ['user', 'User is'], ['session_id', 'Session is'],
  ['min_cost', 'Cost at least (USD)'], ['max_cost', 'Cost at most (USD)'], ['min_tokens', 'Tokens at least'], ['max_tokens', 'Tokens at most']];

/** A dialog to add one filter: a field, a way to match and a value. Filters stack. */
function addFilterDialog(live) {
  const field = h('select', { 'aria-label': 'Field' }, FIELDS.filter(([k]) => !live || !TEXT_KEYS.includes(k)).map(([k, t]) => h('option', { value: k, text: t })));
  const value = h('input', { type: 'text', 'aria-label': 'Value', autocomplete: 'off', spellcheck: 'false', required: true });
  // "Text contains" can match whole words only: the server then reads its word index, which
  // is much faster over a long range.
  const whole = h('input', { type: 'checkbox', id: 'whole-word' });
  const wholeRow = h('label', { title: 'error finds error: and Error, but not errors or TypeError' }, whole, 'Whole word (uses the word index: fast over a long range)');
  const sync = () => { wholeRow.hidden = field.value !== 'q'; };
  field.addEventListener('change', sync);
  sync();
  const dlg = dialog('add-filter', 'Add filter', h('form', { onsubmit: (e) => {
    e.preventDefault();
    const v = value.value.trim();
    if (!v) return;
    dlg.close();
    addFilter(field.value === 'q' && whole.checked ? 'q_word' : field.value, v);
  } }, h('label', {}, field), h('label', {}, value), wholeRow, h('p', { class: 'd', text: 'Text conditions read the content: contains and does not contain ignore case; a regex is matched against each stored message as JSON text, (?i) ignores case. Whole word matches words in this order, punctuation between them ignored. Filters add up.' }), h('button', { type: 'submit', text: 'Add' })));
  field.focus();
}

/** The line above a table: time range, status, active filters, adding one. */
function filterLine(params, { live, extra } = {}) {
  const group = (label, key, now, list) => h('span', { role: 'group', 'aria-label': label }, label, list.map(([v, text, title]) => btn(text, () => {
    const p = new URLSearchParams(params);
    if (key === 'range') for (const k of ['day', 'from', 'to']) p.delete(k);
    // The default range is written out too: a view opened later must not take another one.
    if (!v) p.delete(key); else p.set(key, v);
    setParams(p);
  }, { 'aria-pressed': String(v === now), title })));
  const custom = params.get('from') || params.get('to');
  const range = params.get('day') || custom ? null : ranges[params.get('range')] ? params.get('range') : '7d';
  const st = params.get('status') || '';
  const chip = (k, label, value) => {
    const text = label + ': ' + value;
    return h('span', { class: 'chip', title: text }, text.length > 80 ? text.slice(0, 80) + '…' : text,
      btn('×', () => {
        const p = dropFilter(params, k, value);
        // Without its custom range the view goes back to the default, written out so that it is kept.
        if (k === 'from') p.set('range', '7d');
        setParams(p);
      }, { 'aria-label': 'Remove filter ' + text }));
  };
  const chips = [];
  for (const k of [...FILTER_KEYS, 'day']) {
    if (!params.get(k) || (k === 'status' && st === 'error')) continue;
    // How q matches shows on its chip.
    if (k === 'q_match') { if (!params.get('q')) chips.push(chip(k, FILTER_LABEL[k], params.get(k))); continue; }
    if (LIST_KEYS.includes(k)) for (const v of splitList(params.get(k))) chips.push(chip(k, FILTER_LABEL[k], v));
    else chips.push(chip(k, k === 'q' && wordSearch(params) ? 'Whole word' : FILTER_LABEL[k] || 'Day (UTC)', k === 'q' ? params.get(k) : params.get(k).replaceAll('\\,', ',')));
  }
  if (custom) {
    const f = apiFilters(params);
    chips.push(chip('from', 'Range', fmtFull(f.from) + ' to ' + (f.to ? fmtFull(f.to) : 'now')));
  }
  const count = h('span', { class: 'end count', role: 'status' });
  return { count, el: h('div', { class: 'line' },
    live ? null : group('Last', 'range', range, Object.keys(ranges).map((r) => [r, r, 'Last ' + ({ '1h': 'hour', '24h': '24 hours' }[r] || r.replace('d', ' days'))])),
    live ? null : btn('Custom…', () => rangeDialog(params), { 'aria-pressed': String(!!custom), title: 'Pick a start and an end' }),
    group('Status', 'status', st, [['', 'any'], ['error', 'error']]), chips,
    btn('+ Add filter', () => addFilterDialog(live), { class: 'add' }),
    h('span', { class: 'hint' }, h('kbd', { text: MOD }), ' + click a value to filter'), extra, count) };
}

/** Address of a list with one more filter; keeps the filters of the list or usage shown. */
function filterHref(view, key, value, day) {
  const { parts, params } = parseHash();
  const p = new URLSearchParams();
  const keep = ['', 'dashboard', view].includes(parts[0]) ? FILTER_KEYS : [];
  for (const k of [...keep, 'range', 'day', 'from', 'to']) if (params.get(k)) p.set(k, params.get(k));
  // A comma parts values: one inside a value gets a backslash.
  if (value) p.set(key, value.replaceAll(',', '\\,'));
  if (day) p.set('day', day);
  return hashOf([view], p);
}

/** A cell of values that filter with Ctrl or Cmd and a click (key f for the keyboard). */
const filterCell = (get) => (r, td) => {
  get(r).forEach(([key, v], i) => td.append(i ? ', ' : '', h('span', { 'data-k': key, 'data-v': v, title: MOD + ' + click to filter by ' + FILTER_LABEL[key].toLowerCase() + ' ' + v, text: v })));
};
const pairs = (key, list) => (list || []).filter(Boolean).map((v) => [key, v]);

function dialog(id, title, ...kids) {
  const dlg = h('dialog', { id, 'aria-labelledby': id + '-h' }, h('h2', { id: id + '-h', text: title }), kids);
  dlg.append(h('div', { class: 'btns' }, btn('Close', () => dlg.close())));
  dlg.addEventListener('close', () => { dlg.remove(); if (G) G.focus(); });
  document.body.append(dlg);
  dlg.showModal();
  return dlg;
}

/** The filters of the selected row, one button each. */
function filterMenu(choices) {
  if (!choices.length) return;
  const dlg = dialog('filter-menu', 'Filter by', h('div', { class: 'pick' }, choices.map(([key, v]) => h('button', {
    type: 'button', onclick: () => { dlg.close(); addFilter(key, v); },
  }, h('span', { class: 'd', text: FILTER_LABEL[key] + ' ' }), v))));
}

const errorBox = (e, again = reload) => h('div', { class: 'err', role: 'alert' }, e.message || String(e), btn('Try again', again));
const boot = (text) => h('p', { class: 'boot', text });

/* ---------------------------------------------------------- shared columns */

function priceCoverage(r) {
  const flags = r.flags || r.sp?.flags || [];
  if (flags.includes('missing_usage')) return 'No token usage reported';
  if (flags.includes('no_price')) return 'No matching rate';
  if (r.usage && r.unpriced_count && r.unpriced_count === r.cost_call_count)
    return tokens(r.usage) ? 'No matching rates' : 'No token usage reported';
  if (r.cost_usd === null) return 'Missing usage or price';
  if ((r.pricing_incomplete && !r.unpriced_count) || (r.cost_call_count === 0 && tokens(r.usage) && !r.cost_usd)) return 'Price coverage unavailable';
  if (!r.unpriced_count) return '';
  const known = r.cost_call_count - r.unpriced_count;
  return known ? fmtInt(known) + ' of ' + fmtInt(r.cost_call_count) + ' calls priced' : 'Missing usage or price';
}

function costText(r, full = false) {
  const coverage = priceCoverage(r);
  const value = full ? exactUsd(r.cost_usd) : fmtUsd(r.cost_usd);
  if (!coverage) return value;
  if (r.cost_usd || r.unpriced_count < r.cost_call_count) return full ? value + ' known / ' + coverage : value + '*';
  return full ? coverage : 'unknown';
}

const C = {
  status: (full) => ({ label: 'Status', w: 90, at: 600, cls: (r) => (r.status === 'error' && !r.recovered ? 'r' : 'd'), text: statusText, full }),
  when: (label = 'Started') => ({ label, w: 98, text: (r) => fmtWhen(r.start_time), full: (r) => fmtFull(r.start_time) }),
  int: (label, v, at, w = 64) => ({ label, w, at, n: 1, v, text: (r) => (v(r) < 1e6 ? fmtInt : fmtCompact)(v(r)), full: (r) => fmtInt(v(r)) }),
  dur: (at) => ({ label: 'Duration', w: 84, at, n: 1, v: (r) => r.duration_ms, fmt: fmtDur, text: (r) => (r.duration_ms === null ? 'no end' : fmtDur(r.duration_ms)) }),
  tokens: (at) => ({ label: 'Tokens', w: 72, at, n: 1, v: (r) => tokens(r.usage), fmt: fmtCompact, text: (r) => (tokens(r.usage) ? fmtCompact(tokens(r.usage)) : ''), full: (r) => exactTokens(r.usage) }),
  cost: (bars) => ({ label: 'Cost', w: 84, n: 1, sum: 1, bar: bars, v: (r) => r.cost_usd || 0, fmt: fmtUsd, text: (r) => costText(r), full: (r) => costText(r, true) }),
};
function statusText(r) { return r.recovered ? 'recovered' : r.status === 'error' ? 'error' : 'ok'; }
const failed = (r) => (r.error_count ? (r.recovered ? 'Recovered after ' : '') + fmtInt(r.error_count) + (r.error_count > 1 ? ' failed spans' : ' failed span') : 'ok');
/** "error " before a name where the status column has no room (phone). */
const errorMark = (r, w = 0) => (r.status === 'error' && w < 600 ? h('span', { class: r.recovered ? 'd' : 'r', text: statusText(r) + ' ' }) : '');

/* --------------------------------------------------------- traces, sessions */

/** The row to go back to ({ id, at: its place }), by the address of its list. */
const lastRow = new Map();

/** Lists by their address while the reader looks elsewhere: going back shows the same rows,
 * sort, checked rows and scroll for up to a minute from the original fetch. */
const kept = new Map();
let previewPrompts = true;
try { previewPrompts = localStorage.getItem('qulight.hidePrompts') !== '1'; } catch { /* storage may be off */ }
const KEEP_MS = 60e3;

function firstTrace(kind) {
  const endpoint = location.origin + '/v1/traces';
  const keyed = !!auth.key;
  const command = () => {
    const id = (n) => Array.from(crypto.getRandomValues(new Uint8Array(n)), (b) => b.toString(16).padStart(2, '0')).join('');
    const now = Date.now();
    const span = { traceId: id(16), spanId: id(8), name: 'Hello from Qulight', kind: 1,
      startTimeUnixNano: String(now - 20) + '000000', endTimeUnixNano: String(now) + '000000',
      attributes: [{ key: 'session.id', value: { stringValue: 'first-session' } }] };
    const body = JSON.stringify({ resourceSpans: [{ scopeSpans: [{ spans: [span] }] }] });
    return 'curl -fsS -H "Content-Type: application/json" ' +
      (keyed ? '-H "Authorization: Bearer ${QULIGHT_KEY:?Set QULIGHT_KEY to an ingest key}" ' : '') +
      "--data '" + body + "' '" + endpoint.replaceAll("'", '%27') + "'";
  };
  return h('div', { class: 'note first-trace' },
    h('h2', { text: 'No ' + kind + ' in this range' }),
    h('p', { text: 'Try a wider time range or send a sample trace. No model call is required.' }),
    h('code', { text: endpoint }),
    h('p', { text: 'Choose Bash or PowerShell.' + (keyed ? ' Set QULIGHT_KEY to an ingest key for the project shown below. Your browser key is never copied.' : '') }),
    btn('Copy curl example', () => copy(command(), 'Example')),
    btn('Copy PowerShell', () => {
      const body = command().split("'")[1];
      const headers = keyed ? ' -Headers @{Authorization="Bearer $env:QULIGHT_KEY"}' : '';
      copy("Invoke-RestMethod -Method Post -ContentType application/json -Uri '" + endpoint.replaceAll("'", '%27') + "'" + headers + " -Body '" + body + "'", 'Example');
    }),
    h('p', { text: 'Still empty? Run qulight doctor in a terminal. Check the project, service, UTC time range and exporter logs. A sample tests the receiver only.' }),
    kind === 'sessions' ? h('a', { href: '#/traces', text: 'View traces' }) : h('span', { text: 'Checking for your first trace automatically.' }));
}
const searching = (params) => TEXT_KEYS.some((k) => params.get(k));
/** When usage can estimate the number of traces during pagination: not with text conditions,
 * with traces without errors, or with bounds on a trace's cost or tokens (usage applies
 * those to single spans). */
const countable = (params) => !searching(params) && params.get('status') !== 'ok' && !['min_cost', 'max_cost', 'min_tokens', 'max_tokens'].some((k) => params.get(k));

function listView(kind, params) {
  const isTraces = kind === 'traces';
  const ac = new AbortController();
  const actions = h('span', { class: 'act sel', hidden: true });
  const line = filterLine(params, { extra: actions });
  const idOf = (r) => (isTraces ? r.trace_id : r.session_id);
  const href = (r) => overlayHref(isTraces ? 'trace' : 'session', idOf(r));
  const title = (r) => {
    if (!isTraces) return named(r.session_id);
    const agent = r.agents?.[0];
    const label = agent && agent !== r.name ? agent + ' / ' + named(r.name) : named(r.name);
    return previewPrompts && r.prompt_preview ? label + ' · ' + r.prompt_preview : label;
  };
  const name = {
    label: isTraces ? 'Trace' : 'Session', full: title,
    cell: (r, td) => td.append(h('a', { href: href(r), tabindex: '-1' }, errorMark(r, grid.width), title(r))),
    filter: (r) => (isTraces ? ['name', r.name] : ['session_id', r.session_id]),
  };
  const model = (r) => pairs('model', r.models);
  const source = (r) => pairs('source', r.sources);
  const grid = new Grid({
    label: isTraces ? 'Traces' : 'Sessions', keys: 'f s Space', cls: 'fill', start: name, more: true,
    check: true, key: idOf, name: title, clickOpens: true, rowMode: true, sortable: true, filter: addFilter,
    cols: [
      { ...C.status(failed), filter: (r) => ['status', r.status === 'error' ? 'error' : 'ok'] }, C.when(), name,
      { label: 'Model', w: '24%', at: 760, full: (r) => r.models.join(', '), cell: filterCell(model) },
      { label: 'Source', w: 130, at: 1100, full: (r) => r.sources.join(', '), cell: filterCell(source) },
      !isTraces && C.int('Traces', (r) => r.trace_count, 760),
      C.int('Spans', (r) => r.span_count, 700), C.dur(480), C.tokens(640), C.cost(1),
    ].filter(Boolean),
    open: (r) => { location.hash = href(r); },
    onCheck: () => showActions(),
  });
  // What the checked rows can do: be exported (as one file) or copied.
  const showActions = () => {
    const ids = [...grid.checked];
    actions.hidden = !ids.length;
    const exp = (format, ext, text) => btn(text, () => {
      if (ids.length > 500) { say('An export takes at most 500 ' + kind + ': check fewer rows.', 6000); return; }
      download('export', { [isTraces ? 'trace_id' : 'session_id']: joinList(ids), format }, kind + '-' + ids.length + ext);
    }, { title: 'Download every span of the ' + kind + ' checked, with its content' });
    actions.replaceChildren(h('b', { text: fmtInt(ids.length) + ' selected' }), exp('jsonl', '.jsonl', 'Export JSONL'), exp('otlp', '.json', 'Export OTLP'),
      btn('Copy', () => copy(grid.tsv(), 'Rows'), { title: 'Copy the rows as tab-separated text (Ctrl+C)' }), btn('Clear', () => grid.toggle(0, grid.rows.length - 1, false)),
      btn('Delete', () => deleteChecked(kind, ids, () => { kept.clear(); reload(); }), { title: 'Delete the ' + kind + ' checked, after a question that shows the count' }));
  };
  const note = h('div');
  grid.el.append(note);
  // How the server found the rows of a text search (search_path of the answer).
  const how = h('span', { class: 'd how' });
  line.count.after(how);
  const showHow = (path) => {
    how.textContent = { word_index: 'Word index used', read: 'Content read' }[path] || '';
    how.title = { word_index: 'Whole-word search: the server read only the days whose word index has the words', read: 'The server read the content to search it (no word index used)' }[path] || '';
  };
  const key = baseKey();
  let fetchedAt = 0;
  let retryTimer;
  const refresh = btn('Refresh', () => reload(), { title: 'Fetch the latest ' + kind });
  line.count.before(refresh);
  if (isTraces) line.count.before(btn(previewPrompts ? 'Hide prompts' : 'Show prompts', () => {
    previewPrompts = !previewPrompts;
    try { localStorage.setItem('qulight.hidePrompts', previewPrompts ? '0' : '1'); } catch { /* session only */ }
    kept.clear();
    reload();
  }, { title: 'Show up to 100 characters of captured user input in each trace row' }));
  const updated = (at) => {
    fetchedAt = at;
    refresh.title = 'Last fetched ' + fmtFull(new Date(at).toISOString()) + '. Fetch the latest ' + kind;
  };
  const el = h('div', { class: 'fill page' }, h('h1', { class: 'sr', text: isTraces ? 'Traces' : 'Sessions' }), line.el, grid.el);

  // Pages: a small first page for a fast first paint, then bigger ones as the reader
  // scrolls near the end. Each page is a cursor, so new data does not shift them.
  let cursor = null;
  let loading = false;
  let stopped = false;
  let pages = 0;
  let total = null;
  let searchPath = null;
  let back = lastRow.get(key);
  const filters = apiFilters(params);
  const noun = (n) => fmtInt(n) + ' ' + (n === 1 ? kind.slice(0, -1) : kind);
  // Before all pages arrive, usage supplies a count excluding setup probes unless a service is selected.
  const showCount = () => {
    const n = grid.rows.length;
    if (!grid.more) line.count.textContent = noun(n);
    else if (total != null) line.count.textContent = noun(total) + (params.get('service') ? '' : ' excluding setup checks');
    else line.count.textContent = searching(params) ? noun(n) + ' found so far' : 'More than ' + noun(n);
  };
  async function count() {
    if (!isTraces || !countable(params) || total != null) return;
    try {
      const u = await api('usage', filters, { signal: ac.signal });
      total = u.total.trace_count ?? null;
      line.count.title = 'Traces with a span in this range';
      showCount();
    } catch { /* the rows loaded say enough */ }
  }
  /** After a page: the row to go back to, and the count. */
  function placed(first) {
    // Back from a row: pages are loaded until it is there, unless the reader moves on.
    const at = back ? grid.rows.findIndex((r) => idOf(r) === back.id) : -1;
    const still = first || (grid.sel === 0 && !grid.el.scrollTop);
    // Drawn first: the table can only scroll to a row once it is that tall.
    grid.paint();
    if (grid.rows.length && still && (at >= 0 || first)) grid.select(Math.max(0, at), grid.col, { scroll: at > 0, quiet: at < 0 });
    if (at >= 0 || !still || !grid.more || grid.rows.length > back?.at + 500) back = null;
    showCount();
  }
  // Another page now: while going back to a row, or while the rows do not fill the screen
  // twice. Scrolling near the end asks for the rest (grid.onEnd).
  const needs = () => !!back || grid.el.scrollHeight <= grid.el.clientHeight * 2;
  async function more() {
    if (loading || stopped || !grid.more) return;
    loading = true;
    note.replaceChildren(boot(searching(params) ? 'Searching content' : 'Loading'));
    try {
      const t0 = performance.now();
      const peek = isTraces && previewPrompts;
      const page = await api(kind, { ...filters, ...(peek ? {preview: 'prompt'} : {}), limit: peek ? 50 : pages || back?.at > 99 ? 500 : 100, cursor }, { signal: ac.signal });
      if (ac.signal.aborted) return;
      const t1 = performance.now();
      if (!pages) updated(Date.now());
      cursor = page.next_cursor;
      grid.more = !!cursor;
      searchPath = page.search_path;
      showHow(searchPath);
      grid.append(page.data);
      placed(!pages);
      if (!pages && grid.more) count();
      window.__pl.lists.push({ kind, page: ++pages, rows: page.data.length, total: grid.rows.length, fetch_ms: t1 - t0, render_ms: performance.now() - t1 });
      // A text search that ran out of time (or a word-index search at a day edge) returns
      // what it found so far: it goes on from the day it stopped at, but only while the
      // screen needs rows, never through the whole range at once.
      note.replaceChildren(page.partial && cursor && needs() ? boot('Searching older days') : '');
      if (pages === 1 && grid.rows.length) performance.mark('pl:list-rows');
      if (!grid.rows.length && !page.partial) {
        const filtered = FILTER_KEYS.some((k) => params.has(k)) || ['day', 'from', 'to'].some((k) => params.has(k));
        if (filtered) {
          note.replaceChildren(h('div', { class: 'note' }, h('h2', { text: 'No ' + kind + ' match' }),
            h('p', { text: 'Try a wider time range or fewer filters.' }), btn('Clear filters', () => setParams(new URLSearchParams('range=7d')))));
        } else {
          note.replaceChildren(firstTrace(kind));
          if (isTraces) retryTimer = setTimeout(checkEmpty, 5000);
        }
      }
    } catch (e) {
      if (e.name === 'AbortError') return;
      stopped = true;
      note.replaceChildren(errorBox(e, () => { stopped = false; more(); }));
    } finally {
      loading = false;
    }
    if (needs()) more();
  }
  async function checkEmpty() {
    if (ac.signal.aborted || grid.rows.length) return;
    if (!document.hidden && !document.querySelector('dialog[open]') && !overlay) {
      try {
        const first = await api(kind, { ...apiFilters(params), limit: 1 }, { signal: ac.signal });
        if (first.data.length && !ac.signal.aborted) { reload(); return; }
      } catch { /* Retry later. The user can also refresh manually. */ }
    }
    if (!ac.signal.aborted) retryTimer = setTimeout(checkEmpty, 15000);
  }
  grid.onEnd = more;
  // A list seen before goes on where it was, without loading again.
  const old = kept.get(key);
  kept.delete(key);
  if (old && Date.now() - old.at < KEEP_MS) {
    updated(old.at);
    ({ cursor, pages, total, searchPath } = old);
    showHow(searchPath);
    grid.more = !!cursor;
    const sorted = old.sort && grid.all.find((c) => c.label === old.sort.label);
    if (sorted) grid.sort = { c: sorted, dir: old.sort.dir };
    grid.checked = old.checked;
    grid.append(old.rows);
    if (grid.checked.size) showActions();
    // The same rows: the cursor and the scroll go back as they were (the cursor row may be
    // out of view).
    back = null;
    requestAnimationFrame(() => {
      grid.el.scrollTop = old.top;
      grid.paint();
      if (grid.rows.length) grid.select(Math.max(0, old.sel), undefined, { quiet: !old.live });
      showCount();
      // A page on its way when the list closed is asked for again from the same cursor.
      if (old.loading || needs()) more();
    });
  } else more();
  return {
    el,
    grid,
    filters: true,
    search: true,
    title: isTraces ? 'Traces' : 'Sessions',
    destroy: () => {
      if (grid.current()) lastRow.set(key, { id: idOf(grid.current()), at: grid.sel });
      ac.abort();
      clearTimeout(retryTimer);
      if (grid.rows.length && !stopped) {
        kept.set(key, { rows: grid.rows, cursor, loading, pages, total, searchPath, at: fetchedAt, top: grid.el.scrollTop, sel: grid.sel, live: grid.live,
          sort: grid.sort && { label: grid.sort.c.label, dir: grid.sort.dir }, checked: grid.checked });
        if (kept.size > 4) kept.delete(kept.keys().next().value);
      }
      grid.destroy();
    },
    filter: () => { const r = grid.current(); if (r) filterMenu([...model(r), ...source(r)]); },
  };
}

VIEWS.traces = (parts, params) => listView('traces', params);
VIEWS.sessions = (parts, params) => listView('sessions', params);

/* ---------------------------------------------------------------- messages */

/** Text of a message's text parts. */
function messageText(m) {
  if (!m || !m.parts) return typeof m?.value === 'string' ? m.value : '';
  return m.parts.filter((p) => p.type === 'text').map((p) => p.text).join('\n');
}

function pretty(v) {
  if (typeof v !== 'string') return JSON.stringify(v, null, 2);
  if (/^\s*[{[]/.test(v)) try { return JSON.stringify(JSON.parse(v), null, 2); } catch { /* not JSON */ }
  return v;
}

const CLIP = 1600;
function textBlock(text) {
  const b = h('div', { class: 'text', text: text.slice(0, CLIP) });
  if (text.length > CLIP) {
    const more = btn('Show all (' + fmtInt(text.length) + ' characters)', () => { b.textContent = text; });
    b.append('…\n', more);
  }
  return b;
}

/** The start of the first value that has one, on one line. */
function preview(values) {
  const v = values.find((x) => x != null) ?? '';
  return (typeof v === 'string' ? v : JSON.stringify(v)).slice(0, 300).replace(/\s+/g, ' ');
}

/** A closed block that makes its content when it is opened. */
function fold(title, note, values, opts = {}) {
  const d = h('details', { open: opts.open && values.some((v) => v !== undefined) }, h('summary', {}, title + ' ', h('span', { class: opts.error ? 'r' : 'd', text: note + (opts.error ? ', failed' : '') }), opts.error || opts.open || !values.length ? null : h('span', { class: 'd mono', text: ' ' + preview(values) })));
  const fill = () => {
    if (d.open && d.childNodes.length === 1) d.append(...values.filter((v) => v !== undefined).map((v) => h('pre', { text: pretty(v), tabindex: '0' })));
  };
  d.addEventListener('toggle', fill);
  fill();
  return d;
}

const systemBlock = (m) => fold('System prompt', fmtInt(messageText(m).length) + ' characters', [messageText(m)]);

/** Tool names by call id, so a tool result (which carries only the id) can be titled with the tool. */
function toolNames(content) {
  const names = new Map();
  for (const x of content || []) for (const p of x.parts || []) if (p.type === 'tool_call' && p.id && p.name) names.set(p.id, p.name);
  return names;
}
let namesOfView = new Map();

function partsBlock(m) {
  const out = [];
  let text = [];
  const flush = () => { if (text.length) out.push(textBlock(text.join('\n'))); text = []; };
  for (const p of m.parts || []) {
    if (p.type === 'text') { text.push(p.text || ''); continue; }
    flush();
    if (p.type === 'reasoning') out.push(h('div', { class: 'text d', text: p.text || '' }));
    else if (p.type === 'tool_call') out.push(fold(p.name || 'tool', 'call', [p.arguments]));
    else if (p.type === 'tool_result') out.push(fold(p.name || namesOfView.get(p.id) || 'tool', 'result', [p.response], { error: p.is_error }));
    else out.push(h('pre', { text: pretty(p) }));
  }
  flush();
  if (!m.parts && m.value !== undefined) out.push(textBlock(pretty(m.value)));
  return out;
}

const row = (who, cls, label, ...body) => h('div', { class: 'msg ' + cls, role: 'article', 'aria-label': label }, h('div', { text: who }), h('div', {}, body));
function messageEl(m, body = m.role === 'system' ? systemBlock(m) : partsBlock(m)) {
  const role = m.role || (m.type === 'system' ? 'system' : 'message');
  return row(m.name ? role + ' ' + m.name : role, role === 'user' ? 'user' : '', role + ' message', body);
}

/** The conversation of a trace or session view: its threads, in order. */
function conversation(view) {
  const c = view.content;
  namesOfView = toolNames(c);
  const el = h('div', { class: 'convo box fill', id: 'panel', role: 'tabpanel', tabindex: '0', 'aria-labelledby': 'tab-conversation' });
  const note = (title, text) => el.append(h('div', { class: 'note' }, h('h2', { text: title }), text));
  const system = c.find((x) => x.type === 'system');
  if (system) el.append(messageEl({ ...system, role: 'system' }));
  const threads = view.threads || [];
  threads.forEach((t, n) => {
    const part = h('div');
    if (threads.length > 1) note('Conversation ' + (n + 1) + ' of ' + threads.length);
    el.append(part);
    // Long threads are added in slices so the first messages show at once.
    let i = 0;
    const step = () => {
      part.append(...t.messages.slice(i, i += 80).map((m) => messageEl(c[m])));
      if (i < t.messages.length) requestAnimationFrame(step);
    };
    step();
  });
  // Tool calls that spans report but no message shows (coding agents that log tool use
  // apart from the conversation).
  const named = new Set();
  for (const t of threads) for (const i of t.messages) for (const p of c[i].parts || []) if (p.type === 'tool_call') named.add(p.name);
  const calls = view.spans.filter((sp) => sp.tool_call != null && (c[sp.tool_call].name ? !named.has(c[sp.tool_call].name) : !threads.length));
  if (!threads.length) note('No messages recorded', 'This source did not send message content' + (calls.length ? '. Tool calls it reported:' : '.'));
  else if (calls.length) note('Tool calls reported by spans');
  for (const sp of calls) {
    const call = c[sp.tool_call];
    el.append(row('tool', '', 'tool call', fold(call.name || sp.name, fmtWhen(sp.start_time) + ', ' + fmtDur(sp.duration_ms), [call.arguments, call.result], { error: call.success === false || sp.status === 'error' })));
  }
  /** j and k: the next or previous message, marked by its number. */
  let at = el.querySelector('.msg');
  const jump = (d) => {
    const list = [...el.querySelectorAll('.msg')];
    const to = list[list.indexOf(at) + d] || at;
    if (!to) return;
    at.classList.remove('cur');
    at = to;
    at.classList.add('cur');
    if (d) at.scrollIntoView({ block: 'nearest' });
    const n = list.indexOf(at) + 1;
    bar.show(at.lastChild.textContent);
    put('#row', 'Message ' + fmtInt(n) + ' of ' + fmtInt(list.length));
    put('#sum', '');
  };
  el.addEventListener('click', (e) => {
    const m = e.target.closest('.msg');
    if (m) { at.classList.remove('cur'); at = m; jump(0); }
  });
  return { el, jump };
}

/* ------------------------------------------------------------------- spans */

function buildTree(spans) {
  const byId = new Map();
  const nodes = spans.map((sp, i) => {
    const bill = sp.usage && sp.usage.role === 'billable';
    const n = {
      sp, i, kids: [], depth: 0, s: Number(sp.start_unix_nano) / 1e6, e: Number(sp.end_unix_nano ?? sp.start_unix_nano) / 1e6,
      status: sp.status, start_time: sp.start_time, duration_ms: sp.duration_ms, usage: bill ? sp.usage : null, cost_usd: bill ? sp.cost_usd : 0,
    };
    byId.set(sp.trace_id + sp.span_id, n);
    return n;
  });
  const roots = [];
  for (const n of nodes) {
    const p = n.sp.parent_span_id && byId.get(n.sp.trace_id + n.sp.parent_span_id);
    if (p && p !== n) { p.kids.push(n); n.up = p; } else roots.push(n);
  }
  const byStart = (a, b) => a.s - b.s || a.i - b.i;
  for (const n of nodes) n.kids.sort(byStart);
  // Spans that are each other's parents hang from no root: cut each such ring at one span.
  const seen = new Set(flatten(roots));
  for (const n of seen.size < nodes.length ? nodes : []) {
    if (seen.has(n)) continue;
    const ring = new Set();
    let cut = n;
    for (; !ring.has(cut); cut = cut.up) ring.add(cut);
    cut.up.kids.splice(cut.up.kids.indexOf(cut), 1);
    cut.up = null;
    roots.push(cut);
    for (const k of flatten([cut])) seen.add(k);
  }
  roots.sort(byStart);
  const t0 = nodes.reduce((a, n) => Math.min(a, n.s), Infinity);
  return { roots, t0, t1: nodes.reduce((a, n) => Math.max(a, n.e), t0 + 1) };
}

/** The spans in the order of the tree. A list and no recursion: a trace can be 10,000 deep. */
function flatten(roots, closed = new Set()) {
  const out = [];
  const todo = roots.slice().reverse();
  while (todo.length) {
    const n = todo.pop();
    n.depth = n.up ? n.up.depth + 1 : 0;
    out.push(n);
    if (!closed.has(n)) for (let i = n.kids.length; i--;) todo.push(n.kids[i]);
  }
  return out;
}

/** A round step for a time axis, at least `raw` ms. */
function niceStep(raw) {
  if (raw >= 5000) for (const s of [5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200, 21600, 43200]) if (s * 1000 >= raw) return s * 1000;
  const p = raw >= 5000 ? 86400e3 : 10 ** Math.floor(Math.log10(raw));
  return Math.ceil(raw / p) * p;
}

// What the times of a span say about the times it was sent with.
function timeNote(sp) {
  const f = sp.flags || [];
  if (f.includes('no_start_time')) return ' (no start time sent: time received)';
  if (f.includes('start_clamped')) return ' (sent with a start more than a day ahead: moved to the time received)';
  return '';
}

function rateText(cost) {
  if (!cost) return '';
  if (cost.source === 'reported') return 'Reported by ' + cost.from;
  const r = cost.usd_per_million;
  if (!r) return cost.from ? 'Computed from ' + cost.from : '';
  const rates = [['input', 'input'], ['output', 'output'], ['cache_read', 'cache read'],
    ['cache_write', 'cache write'], ['cache_write_long', 'long cache write']]
    .filter(([key]) => r[key] != null).map(([key, label]) => '$' + r[key] + ' ' + label);
  return [r.table + ' table', r.provider, cost.from, r.checked && 'checked ' + r.checked,
    rates.join(', ') + ' per million tokens'].filter(Boolean).join(' / ');
}

function spanDetail(view, sp) {
  const c = view.content;
  const u = sp.usage || {};
  const meta = sp.metadata || {};
  const attr = meta.attributes || {};
  const retries = (meta.events || []).filter((e) => e.name === 'gen_ai.client.retry');
  const facts = [
    ['Kind', sp.kind], ['Status', sp.status === 'error' ? h('span', { class: 'r', text: ['error', sp.metadata?.status_message].filter(Boolean).join(': ') }) : sp.status === 'unset' ? 'Not reported' : 'ok'],
    ['Model', sp.model], ['Provider', sp.provider], ['Started', fmtFull(sp.start_time) + timeNote(sp)], ['Duration', sp.duration_ms == null ? 'no end time sent' : fmtDur(sp.duration_ms)],
    ['Tokens', (sp.flags || []).includes('missing_usage') ? 'Not reported' : tokens(u) ? exactTokens(u) + (u.role !== 'billable' ? ', ' + u.role + ', not counted twice' : '') : ''],
    [meta.cost?.source === 'computed' ? 'Estimated cost' : 'Cost', (sp.flags || []).includes('missing_usage') ? 'Unknown (no token counts reported)' : sp.cost_usd === null ? 'No matching rate' : sp.cost_usd || meta.cost ? exactUsd(sp.cost_usd) : ''],
    ['Pricing', rateText(meta.cost)], ['Service', sp.service], ['Source', sp.source], ['Agent', meta.agent?.name],
    ['Server', meta.server_address], ['Client SDK', attr['qulight.client.sdk']], ['Route', attr['http.route']],
    ['Reasoning effort', attr['gen_ai.request.reasoning_effort']], ['Tool choice', attr['gen_ai.request.tool_choice']],
    ['Request / response ID', attr['gen_ai.response.id'] || meta.correlation?.request_id], ['Finish', Array.isArray(meta.finish_reasons) && meta.finish_reasons.join(', ')],
    ['Error type', meta.error_type], ['Error code', attr['qulight.error.code']], ['Error detail', attr['qulight.error.summary']],
    ['Scheduled retry waits', retries.map((e) => e.attributes?.['retry.delay_ms']).filter(Number.isFinite).map((ms) => ms + ' ms').join(', ')],
    ['Session', sp.session_id && h('a', { href: overlayHref('session', sp.session_id), text: sp.session_id })], ['Span id', sp.span_id],
  ];
  // Each fact has its own copy button.
  const fact = ([k, v]) => {
    const td = h('td', {}, v);
    return h('tr', {}, h('th', { scope: 'row', text: k }), td, h('td', { class: 'cpc' }, btn('⧉', () => copy(td.textContent, k), { class: 'cp', 'aria-label': 'Copy ' + k, title: 'Copy ' + k })));
  };
  const out = [h('h2', { text: named(sp.name) }), h('table', {}, h('tbody', {}, facts.filter((f) => f[1]).map(fact)))];
  const section = (title, ...nodes) => out.push(h('h3', { text: title }), ...nodes);
  if (sp.system != null) section('System', systemBlock(c[sp.system]));
  if (sp.tool_definitions) section('Tools offered', h('div', {}, sp.tool_definitions.map((i) => fold(c[i].name || 'tool', c[i].description || 'definition', [c[i].parameters]))));
  if (sp.input) {
    const last = sp.input.slice(-6);
    section('Input' + (sp.input.length > 6 ? ' (last 6 of ' + sp.input.length + ' messages)' : ''), ...last.map((i) => messageEl(c[i])));
  }
  if (sp.output) section('Output', ...sp.output.map((i) => messageEl(c[i])));
  if (sp.tool_call != null) {
    const t = c[sp.tool_call];
    section('Tool call', fold(t.name || 'tool', 'call', [t.arguments], { open: true }));
    if (t.result !== undefined) out.push(fold(t.name || 'tool', 'result', [t.result], { open: true, error: t.success === false }));
  }
  if (sp.input_value != null) section('Input', textBlock(pretty(c[sp.input_value].value ?? c[sp.input_value])));
  if (sp.output_value != null) section('Output', textBlock(pretty(c[sp.output_value].value ?? c[sp.output_value])));
  section('More', fold('Metadata', '', [sp.metadata]));
  return out;
}

function spanSheet(view, params, onPick) {
  const { roots, t0, t1 } = buildTree(view.spans);
  const total = t1 - t0;
  const closed = new Set();
  const step = niceStep(total / 4);
  const axis = h('div', { 'aria-hidden': 'true' });
  for (let t = 0; t < total * 0.85; t += step) {
    const x = h('span', { text: t ? fmtDur(t).replace(/\.0+ s|(?<=m) 0s|(?<=h) 0m|(?<=d) 0h/, (x) => (x.endsWith(' s') ? ' s' : '')) : '0' });
    x.style.left = (t / total) * 100 + '%';
    axis.append(x);
  }
  const side = h('aside', { class: 'side', 'aria-label': 'Span details', tabindex: '0' });
  const toggle = (n) => {
    if (!closed.delete(n)) closed.add(n);
    const sel = grid.current();
    grid.set(flatten(roots, closed));
    const i = grid.rows.indexOf(sel);
    grid.select(i < 0 ? grid.rows.indexOf(n) : i, undefined, { quiet: !grid.live });
  };
  const rows = flatten(roots, closed);
  // Deep trees step in less, so that the names keep their room.
  const indent = Math.max(4, Math.min(14, 84 / rows.reduce((a, n) => Math.max(a, n.depth), 1)));
  const name = {
    label: 'Span', text: (n) => named(n.sp.name),
    cell: (n, td) => {
      td.style.paddingLeft = 8 + Math.min(n.depth * indent, 84) + 'px';
      const shut = closed.has(n);
      if (n.kids.length) td.append(btn(shut ? '▸' : '▾', () => toggle(n), { class: 'tw', tabindex: '-1', 'aria-label': (shut ? 'Expand ' : 'Collapse ') + n.sp.name }));
      else td.style.paddingLeft = parseFloat(td.style.paddingLeft) + 18 + 'px';
      td.append(errorMark(n), named(n.sp.name));
    },
  };
  // One pass over rows the timeline already needs. Reveal collapsed ancestors on demand.
  let longest, missing;
  const errors = [];
  for (const n of rows) {
    if (n.status === 'error') errors.push(n);
    if (n.duration_ms != null && (!longest || n.duration_ms > longest.duration_ms)) longest = n;
    if (!n.up && n.sp.parent_span_id) missing ||= n;
  }
  function jump(n) {
    let changed = false;
    for (let p = n.up; p; p = p.up) if (closed.delete(p)) changed = true;
    if (changed) grid.set(flatten(roots, closed));
    grid.select(grid.rows.indexOf(n), 0, { scroll: true });
    grid.focus();
  }
  let errorAt = -1;
  const jumps = h('div', { class: 'line' });
  if (errors.length) {
    jumps.append(btn('First error', () => { errorAt = 0; jump(errors[0]); }));
    if (errors.length > 1) jumps.append(btn('Next error', () => {
      const at = errors.indexOf(grid.current());
      errorAt = ((at < 0 ? errorAt : at) + 1) % errors.length;
      jump(errors[errorAt]);
    }));
  }
  if (longest && rows.length > 1) jumps.append(btn('Longest span', () => jump(longest), { title: 'Includes time in child spans' }));
  if (missing) jumps.append(btn('Missing parent', () => jump(missing)));
  if (!jumps.childElementCount) jumps.hidden = true;
  const grid = new Grid({
    label: 'Spans', unit: 'Span', tree: true, cls: 'fill', rows,
    attrs: (n) => ({ 'aria-level': n.depth + 1, 'aria-expanded': n.kids.length ? String(!closed.has(n)) : null }),
    cols: [
      name, { label: 'Kind', w: 72, at: 560, cls: 'd', text: (n) => n.sp.kind },
      { label: 'Model', w: 170, at: 1000, text: (n) => n.sp.model || '' },
      { label: 'Start', w: 76, at: 700, n: 1, text: (n) => '+' + fmtDur(n.s - t0), full: (n) => fmtFull(n.start_time) },
      C.dur(),
      { label: 'Timeline', head: [h('span', { class: 'sr', text: 'Timeline' }), axis], w: '30%', cls: 'tl', text: (n) => fmtDur(n.s - t0) + ' to ' + fmtDur(n.e - t0),
        cell: (n, td) => {
          const i = h('i', { class: n.status === 'error' ? 'error' : { llm: 'llm', agent: 'agent', chain: 'agent' }[n.sp.kind] });
          const left = Math.min(((n.s - t0) / total) * 100, 99.5);
          i.style.left = left + '%';
          i.style.width = Math.min(((n.e - n.s) / total) * 100, 100 - left) + '%';
          td.append(i);
        } },
      C.tokens(860), { ...C.cost(), w: 72, at: 480 },
    ],
    onSelect: (n) => {
      side.replaceChildren(...(jumps.hidden ? [] : [jumps]), ...spanDetail(view, n.sp));
      if (n.sp.parent_span_id && !n.up) side.prepend(h('p', { class: 'r', text: 'Parent span missing from this view.' }));
      side.scrollTop = 0;
      onPick(n.sp);
    },
    open: () => side.focus(),
  });
  grid.table.style.setProperty('--w', (step / total) * 100 + '%');
  const want = params.get('span');
  return {
    el: h('div', { class: 'split fill', id: 'panel', role: 'tabpanel', 'aria-labelledby': 'tab-spans' }, grid.el, side),
    grid,
    at: Math.max(0, want ? grid.rows.findIndex((n) => n.sp.span_id === want) : 0),
    /** h: closes an open span, or goes to its parent. l: opens a closed one. */
    side: (d) => {
      const n = grid.current();
      if (!n || grid.col) return false;
      if (n.kids.length && closed.has(n) === d > 0) toggle(n);
      else if (d < 0 && n.up) grid.select(grid.rows.indexOf(n.up), 0, { scroll: true });
      else return false;
      return true;
    },
  };
}

/* --------------------------------------------------------- trace and session */

/** A trace or session, shown in the overlay. ctx.back (set by the overlay) closes it. */
function detailView(kind, id) {
  const isTrace = kind === 'trace';
  const ac = new AbortController();
  const el = h('div', { class: 'fill page' }, boot('Loading'));
  const ctx = { el, title: (isTrace ? 'Trace ' : 'Session ') + shortId(id) };
  let inner = null;
  const path = (isTrace ? 'traces/' : 'sessions/') + encodeURIComponent(id);
  const stop = () => { if (inner && inner.grid) inner.grid.destroy(); };
  ctx.destroy = () => { ac.abort(); stop(); if (ctx.sum) ctx.sum.destroy(); };
  // Without an id the path would be the one of the list.
  // The progress of a session read in parts goes in this overlay, not the list under it. Its
  // first part is shown at once; the whole session replaces it when every part is in.
  const loadingMore = h('span', { class: 'd', role: 'status' });
  let shown = null;
  const progress = (text, part) => {
    const b = el.querySelector('.boot');
    if (b) b.textContent = text;
    loadingMore.textContent = text;
    if (part && !shown) render(part, false);
  };
  (id ? cachedView(path, ac.signal, progress) : Promise.reject(new ApiError(404))).then((view) => render(view, true)).catch((e) => {
    if (e.name === 'AbortError') return;
    if (shown) { loadingMore.textContent = 'The rest of the session did not load: ' + e.message; return; }
    const what = isTrace ? 'Trace' : 'Session';
    // Too large even in pages (one trace over the bound): it can still be downloaded.
    const big = () => h('div', { class: 'note' }, h('h2', { text: what + ' too large to show here' }), h('p', { text: 'It has more content than one view holds. Download it to read it all.' }),
      btn('Download JSONL', () => download('export', isTrace ? { trace_id: id } : { session_id: id }, kind + '-' + id.slice(0, 12) + '.jsonl')));
    el.replaceChildren(e.status === 404 ? h('div', { class: 'note' }, h('h2', { text: what + ' not found' }), h('p', { class: 'mono', text: id })) : e.status === 413 ? big() : errorBox(e));
  });
  return ctx;

  /** Draws the view; again (the whole session after its first part) keeps the tab, the
   * cursor row, the scroll and the focus where they were. */
  function render(view, whole) {
    const again = shown && inner ? { sel: inner.grid ? inner.grid.sel : -1, live: !!(inner.grid && inner.grid.live), top: (inner.grid ? inner.grid.el : inner.el).scrollTop, focus: el.contains(document.activeElement) } : null;
    shown = view;
    if (ctx.sum) ctx.sum.destroy();
    const sum = isTrace ? view.trace : view.session;
    const tabs = isTrace
      ? [['spans', 'Spans'], ['conversation', 'Conversation']]
      : [['turns', 'Turns'], ['conversation', 'Conversation'], ['spans', 'Spans']];
    const tab = () => { const t = parseHash().params.get('tab'); return tabs.some((x) => x[0] === t) ? t : tabs[0][0]; };
    const pick = (t) => {
      const { params: p } = parseHash();
      if (t === tabs[0][0]) p.delete('tab'); else p.set('tab', t);
      p.delete('span');
      setParams(p, true);
    };
    const file = kind + '-' + id.slice(0, 12);
    const line = h('div', { class: 'line head' },
      h('span', {}, isTrace && sum.session_id ? [h('a', { href: overlayHref('session', sum.session_id), text: 'Session ' + shortId(sum.session_id) }), ' › '] : [],
        h('h1', { text: isTrace ? named(sum.name) : 'Session' })),
      h('span', { class: 'mono d', text: id }),
      h('span', { class: 'act end' }, btn('Copy id', () => copy(id, 'Id')),
        btn('Markdown', () => download(path, { format: 'markdown' }, file + '.md'), { title: 'Download a readable transcript' }),
        btn('JSONL', () => download('export', isTrace ? { trace_id: id } : { session_id: id }, file + '.jsonl'), { title: 'Download every span with its content' })),
      whole ? null : loadingMore);
    // The totals of the trace or session, as a sheet of one row.
    const totals = ctx.sum = new Grid({
      label: 'Totals', cls: 'totals', flat: true, wide: true, rows: [sum], filter: addFilter, copyCells: true,
      cols: [
        C.status(failed), C.when(), C.dur(), C.cost(), C.tokens(),
        !isTrace && C.int('Turns', () => turnGroups(view).length), !isTrace && C.int('Traces', (r) => r.trace_count),
        C.int('Spans', (r) => r.span_count), C.int('Calls', (r) => r.llm_call_count), C.int('Failed spans', (r) => r.error_count),
        { label: 'Model', full: (r) => r.models.join(', '), cell: filterCell((r) => pairs('model', r.models)) },
      ].filter(Boolean).map((c) => ({ ...c, at: 0 })),
    });
    const tabBar = h('div', { class: 'line', role: 'tablist', 'aria-label': 'Parts of this ' + kind }, tabs.map(([t, label], n) => btn(label, () => pick(t), { role: 'tab', id: 'tab-' + t, 'aria-controls': 'panel', title: label + ' (' + (n + 1) + ')' })));
    let shownTab = null;
    const show = (keep) => {
      stop();
      const t = shownTab = tab();
      const onTab = document.activeElement && document.activeElement.role === 'tab';
      for (const b of tabBar.children) {
        const on = b.id === 'tab-' + t;
        b.setAttribute('aria-selected', String(on));
        b.tabIndex = on ? 0 : -1;
        if (on && onTab) b.focus();
      }
      if (t === 'conversation') inner = conversation(view);
      else if (t === 'turns') inner = turnSheet(view);
      else {
        inner = spanSheet(view, parseHash().params, (sp) => {
          const { params: p } = parseHash();
          if (p.get('span') === sp.span_id) return;
          p.set('span', sp.span_id);
          history.replaceState(null, '', hashOf(parseHash().parts, p));
        });
      }
      el.replaceChildren(line, totals.el, tabBar, inner.el);
      chain([totals, inner.grid].filter(Boolean));
      G = null;
      bar.show('');
      totals.paint();
      if (inner.grid) {
        inner.grid.paint();
        if (keep && keep.sel >= 0) inner.grid.select(keep.sel, undefined, { quiet: !keep.live });
        else inner.grid.select(inner.at || 0, undefined, { scroll: !!inner.at, quiet: !inner.at });
      } else inner.jump(0);
      if (keep) (inner.grid ? inner.grid.el : inner.el).scrollTop = keep.top;
      ctx.jump = inner.jump;
      ctx.side = inner.side;
      ctx.sideOf = inner.grid;
      if (!onTab && (!keep || keep.focus)) (inner.grid ? inner.grid : inner.el).focus({ preventScroll: true });
      performance.mark('pl:detail-shown');
    };
    show(again);
    ctx.update = () => { if (tab() !== shownTab) show(); };
    ctx.tab = (n) => tabs[n] && pick(tabs[n][0]);
    ctx.tabBy = (d) => ctx.tab((tabs.findIndex((x) => x[0] === tab()) + d + tabs.length) % tabs.length);
  }
}

/* ----------------------------------------------------------- session turns */

/**
 * Groups a session's traces into turns. Coding agents often split one turn over several
 * trace ids: spans in one trace, log events (prompt, model calls, cost) in traces made up
 * from the session and prompt or turn id. Traces whose spans carry the same prompt id
 * (Claude Code, Gemini CLI) or turn id (Codex) are one turn; a trace made only of log
 * events without either id joins the turn that runs at its time. Returns
 * [{ traces, spans }] in time order.
 */
function turnGroups(view) {
  const byTrace = new Map();
  for (const sp of view.spans) {
    if (!byTrace.has(sp.trace_id)) byTrace.set(sp.trace_id, []);
    byTrace.get(sp.trace_id).push(sp);
  }
  const ns = (x) => Number(x);
  const keyOf = (spans) => {
    for (const sp of spans) {
      const c = sp.metadata && sp.metadata.correlation;
      if (c && c.prompt_id) return 'p:' + c.prompt_id;
    }
    for (const sp of spans) {
      const c = sp.metadata && sp.metadata.correlation;
      if (c && c.turn_id) return 't:' + c.turn_id;
    }
    return null;
  };
  const fromLog = (sp) => (sp.flags || []).includes('from_log');
  const groups = new Map();
  const loose = [];
  for (const t of view.traces) {
    const spans = byTrace.get(t.trace_id) || [];
    const k = keyOf(spans);
    if (k == null) {
      if (spans.length && spans.every(fromLog)) loose.push(...spans);
      else groups.set('tr:' + t.trace_id, { traces: [t], spans: spans.slice() });
      continue;
    }
    const g = groups.get(k);
    if (g) { g.traces.push(t); g.spans.push(...spans); } else groups.set(k, { traces: [t], spans: spans.slice() });
  }
  const list = [...groups.values()];
  const start = (g) => Math.min(...g.spans.map((sp) => ns(sp.start_unix_nano)));
  for (const g of list) g.start = g.spans.length ? start(g) : Date.parse(g.traces[0].start_time) * 1e6;
  list.sort((a, b) => a.start - b.start);
  // Log events with neither id go to the last turn that started by the time they ended
  // (a prompt event ends as its turn starts), or the first turn.
  if (list.length) {
    for (const sp of loose) {
      const end = ns(sp.end_unix_nano ?? sp.start_unix_nano);
      let at = 0;
      for (let i = 0; i < list.length; i++) if (list[i].start <= end) at = i;
      list[at].spans.push(sp);
      list[at].loose = true;
    }
  } else if (loose.length) {
    for (const t of view.traces) list.push({ traces: [t], spans: byTrace.get(t.trace_id) || [], start: Date.parse(t.start_time) * 1e6 });
  }
  for (const g of list) g.spans.sort((a, b) => ns(a.start_unix_nano) - ns(b.start_unix_nano));
  return list;
}

/** A turn's totals: its trace's, or added up from its billable spans when it is joined. */
function turnSummary(g) {
  const ts = g.traces;
  if (ts.length === 1 && !g.loose) return ts[0];
  const main = ts.find((t) => /turn|interaction|agent/.test(t.name || '')) || ts[0];
  let t0 = Infinity; let t1 = -Infinity;
  const sum = { trace_id: main.trace_id, name: main.name, cost_usd: 0, cost_call_count: 0, unpriced_count: 0, llm_call_count: 0, error_count: 0, usage: { input_tokens: 0, output_tokens: 0 } };
  for (const sp of g.spans) {
    t0 = Math.min(t0, Number(sp.start_unix_nano) / 1e6);
    t1 = Math.max(t1, Number(sp.end_unix_nano ?? sp.start_unix_nano) / 1e6);
    if (sp.status === 'error') sum.error_count++;
    if (sp.kind === 'llm') sum.llm_call_count++;
    const u = sp.usage;
    if (!u || u.role !== 'billable') continue;
    sum.cost_usd += sp.cost_usd || 0;
    if (sp.cost_usd === null || sp.cost_usd || tokens(u) || u.cache_read_tokens || u.cache_write_tokens || u.reasoning_tokens) sum.cost_call_count++;
    if (sp.cost_usd === null) sum.unpriced_count++;
    sum.usage.input_tokens += u.input_tokens || 0;
    sum.usage.output_tokens += u.output_tokens || 0;
  }
  sum.start_time = new Date(t0).toISOString();
  sum.duration_ms = t1 - t0;
  sum.status = sum.error_count ? 'error' : 'ok';
  return sum;
}

/** One entry per turn: what the user asked, what came back, the tools used. */
function turnsOf(view) {
  const c = view.content;
  return turnGroups(view).map((g) => {
    const t = turnSummary(g);
    const spans = g.spans;
    let prompt = '';
    for (const sp of spans) {
      if (sp.input) {
        const users = sp.input.map((i) => c[i]).filter((m) => m && m.role === 'user' && messageText(m));
        if (users.length) { prompt = messageText(users[users.length - 1]); break; }
      }
      const a = sp.metadata && sp.metadata.attributes;
      if (a && typeof a.prompt === 'string') { prompt = a.prompt; break; }
      if (sp.input_value != null && /prompt|user/i.test(sp.name)) { prompt = pretty(c[sp.input_value].value ?? ''); break; }
    }
    let reply = '';
    for (let i = spans.length - 1; i >= 0 && !reply; i--) {
      const sp = spans[i];
      if (sp.output) {
        const outs = sp.output.map((j) => c[j]).filter((m) => m && messageText(m));
        if (outs.length) reply = messageText(outs[outs.length - 1]);
      }
    }
    // A tool run can show as a span and as a log event of the same call: count call ids once.
    const tools = new Map();
    const seen = new Set();
    for (const sp of spans) {
      let name = null;
      if (sp.tool_call != null) name = c[sp.tool_call].name;
      else if (sp.kind === 'tool') name = sp.name;
      if (!name) continue;
      const a = (sp.metadata && sp.metadata.attributes) || {};
      const id = a.call_id || a['gen_ai.tool.call.id'] || a.tool_use_id;
      if (id) { if (seen.has(id)) continue; seen.add(id); }
      tools.set(name, (tools.get(name) || 0) + 1);
    }
    return { t, prompt, reply, tools, traces: new Set(spans.map((sp) => sp.trace_id)).size };
  });
}

/** The turns of a session as a sheet, with totals. */
function turnSheet(view) {
  const rows = turnsOf(view).map((x) => ({ ...x, ...x.t }));
  const add = (get) => rows.reduce((a, r) => a + (get(r) || 0), 0);
  if (rows.length) {
    const shared = add((r) => r.traces) > view.traces.length;
    const about = [rows.length > 1 && 'Duration adds up the turns, without the time between them.', shared && 'A trace that is part of several turns counts once.'].filter(Boolean).join(' ');
    rows.push({ tot: true, prompt: 'Total' + (about && '. ' + about), about, tools: new Map(), traces: view.traces.length, llm_call_count: add((r) => r.llm_call_count), duration_ms: add((r) => r.duration_ms), cost_usd: add((r) => r.cost_usd), cost_call_count: add((r) => r.cost_call_count || 0), unpriced_count: add((r) => r.unpriced_count || 0),
      usage: { input_tokens: add((r) => r.usage.input_tokens), output_tokens: add((r) => r.usage.output_tokens) } });
  }
  const tools = (r) => [...r.tools].sort((a, b) => b[1] - a[1]).map(([k, n]) => (n > 1 ? k + ' ×' + n : k)).join(', ');
  // Codex sends "[REDACTED]" for the prompt unless it is told to log prompts.
  const hidden = (r) => !r.prompt || r.prompt === '[REDACTED]';
  const text = (r) => (!hidden(r) ? r.prompt : r.prompt ? 'Prompt hidden by the source (Codex: set log_user_prompt = true)' : 'Prompt not recorded (' + (r.name || 'turn') + ')');
  const href = (r) => overlayHref('trace', r.trace_id);
  const prompt = {
    label: 'Prompt and reply', cls: 'w', text,
    cell: (r, td) => {
      if (r.tot) { td.append('Total', h('span', { class: 'd', text: r.about })); return; }
      td.append(h('a', { class: hidden(r) ? 'd' : null, href: href(r), tabindex: '-1' }, errorMark(r), text(r).slice(0, 2000)));
      if (r.reply) td.append(h('div', { class: 'd', text: r.reply.slice(0, 2000) }));
    },
  };
  const grid = new Grid({
    label: 'Turns', unit: 'Turn', flat: true, tall: true, cls: 'fill', rows, start: prompt, clickOpens: true, sortable: true,
    cols: [
      { ...C.when(), at: 480 }, prompt,
      { label: 'Tools', w: 190, at: 860, cls: 'w d', text: tools },
      C.int('Traces', (r) => r.traces, 1000), C.int('Calls', (r) => r.llm_call_count, 700), C.tokens(560), C.dur(480), C.cost(1),
    ],
    open: (r) => { if (!r.tot) location.hash = href(r); },
  });
  return { el: h('div', { class: 'fill page', id: 'panel', role: 'tabpanel', 'aria-labelledby': 'tab-turns' }, grid.el), grid };
}

/* ------------------------------------------------------------------- usage */

/** Adds up usage groups that share one of their two keys. */
function sumBy(groups, field) {
  const m = new Map();
  for (const g of groups) {
    const k = g[field];
    const t = m.get(k) || { key: k, cost_usd: 0, cost_call_count: 0, unpriced_count: 0, llm_call_count: 0, span_count: 0, usage: { input_tokens: 0, output_tokens: 0, cache_read_tokens: 0 } };
    t.cost_usd += g.cost_usd;
    t.cost_call_count += g.cost_call_count || 0;
    t.unpriced_count += g.unpriced_count || 0;
    t.pricing_incomplete ||= g.pricing_incomplete;
    t.llm_call_count += g.llm_call_count;
    t.span_count += g.span_count || 0;
    for (const f in t.usage) t.usage[f] += g.usage[f];
    m.set(k, t);
  }
  return [...m.values()];
}

const MEASURES = {
  __proto__: null,
  cost: { label: 'Cost', v: (g) => g.cost_usd, fmt: fmtUsd, full: exactUsd, short: (x) => (x < 0.005 ? '<.01' : x < 1000 ? x.toFixed(2) : fmtCompact(x)) },
  tokens: { label: 'Tokens', v: (g) => tokens(g.usage), fmt: fmtCompact, full: fmtInt, short: fmtCompact },
  calls: { label: 'Calls', v: (g) => g.llm_call_count, fmt: fmtInt, full: fmtInt, short: fmtCompact },
  spans: { label: 'Spans', v: (g) => g.span_count || 0, fmt: fmtInt, full: fmtInt, short: fmtCompact },
};
const PIVOT_ROWS = 10;

/** One row per model, one column per day, the bigger the value the stronger the blue. */
function pivotSheet(data, ranked, m) {
  // Every day of the range gets a column, so gaps show as gaps.
  const byDay = new Map();
  for (const g of data.groups) byDay.set(g.key, (byDay.get(g.key) || []).concat(g));
  const last = [...byDay.keys()].sort().pop();
  const end = Math.min(Date.parse(data.to) || Date.now(), last ? Date.parse(last + 'T00:00:00Z') + 86400e3 : Date.now());
  const days = [];
  for (let d = Date.parse(data.from.slice(0, 10) + 'T00:00:00Z'); d < end; d += 86400e3) days.push(new Date(d).toISOString().slice(0, 10));
  const rows = ranked.filter((g) => m.v(g) > 0).map((g) => ({ key: g.key, name: g.key, by: {}, total: 0 }));
  const rest = rows.splice(rows.length > PIVOT_ROWS + 1 ? PIVOT_ROWS : rows.length);
  const other = { name: rest.length ? rest.length + ' more models' : 'No model', by: {}, total: 0 };
  const tot = { name: 'Total', tot: true, by: {}, total: 0 };
  let max = 0;
  for (const [day, groups] of byDay) {
    for (const g of groups) {
      for (const r of [rows.find((x) => x.key === g.key2) || other, tot]) {
        r.by[day] = (r.by[day] || 0) + m.v(g);
        r.total += m.v(g);
        if (!r.tot) max = Math.max(max, r.by[day]);
      }
    }
  }
  if (other.total) rows.push(other);
  rows.push(tot);
  const dayCol = (day) => ({
    label: dtDay.format(new Date(day + 'T12:00:00')), day, w: 62, n: 1, v: (r) => r.by[day] || 0, fmt: m.fmt, text: (r) => (r.by[day] ? m.short(r.by[day]) : ''),
    full: (r) => m.full(r.by[day]) + '  ' + r.name + ', ' + day + ' (UTC)',
    cell: (r, td) => {
      const v = r.by[day];
      if (!v) return;
      // The value drills down: the traces of that model (or all) on that day.
      td.append(h('a', { href: filterHref('traces', 'model', r.key, day), tabindex: '-1', text: m.short(v) }));
      if (r.tot) return;
      td.classList.add('heat');
      // By square root, so small days still show next to a very big one.
      td.style.setProperty('--w', 4 + Math.sqrt(v / max) * 48 + '%');
    },
  });
  return new Grid({
    label: m.label + ' per day, by model', cls: 'pivot', flat: true, wide: true, rows, links: true, sortable: true, filter: addFilter,
    cols: [
      { label: 'Model', w: innerWidth < 600 ? 130 : 200, text: (r) => r.name, href: (r) => r.key && filterHref('traces', 'model', r.key), filter: (r) => ['model', r.key] }, ...days.map(dayCol),
      { label: 'Total', w: 84, n: 1, sum: 1, v: (r) => r.total, fmt: m.fmt, text: (r) => m.fmt(r.total), full: (r) => m.full(r.total), href: (r) => r.key && filterHref('traces', 'model', r.key) },
    ],
    open: (r, c) => { if (r.key || c.day) location.hash = filterHref('traces', 'model', r.key, c.day); },
  });
}

function dashboardView(parts, params) {
  // Usage totals have no text search.
  for (const k of [...TEXT_KEYS, 'q_match']) params.delete(k);
  const ac = new AbortController();
  const { el: line, count } = filterLine(params);
  const el = h('div', { class: 'usage fill', tabindex: '-1' }, h('h1', { class: 'sr', text: 'Dashboard' }), line, boot('Loading'));
  const f = apiFilters(params);

  const grids = [];
  const t0 = performance.now();
  // Two queries: per day and model for the pivot and the model sheet, per service and
  // source for the other two (each added up from the pairs).
  Promise.all(['day,model', 'service,source'].map((group_by) => api('usage', { ...f, group_by }, { signal: ac.signal }))).then(([days, pairsOf]) => {
    const took = performance.now() - t0;
    const total = days.total;
    const coverage = priceCoverage(total);
    const noPrice = coverage && !total.cost_usd && !(total.cost_call_count > total.unpriced_count);
    const key = MEASURES[params.get('metric')] ? params.get('metric') : noPrice ? 'tokens' : 'cost';
    const m = noPrice && key === 'cost' ? MEASURES.tokens : MEASURES[key];
    if (coverage) line.append(h('span', { class: 'coverage', text: noPrice ? coverage : 'Known cost / ' + coverage }));
    const order = (rows) => rows.sort((a, b) => m.v(b) - m.v(a));
    const models = order(sumBy(days.groups, 'key2').filter((g) => g.key));
    const all = m.v(total) || 1;
    const kpi = (label, v, f1 = fmtCompact, f2 = fmtInt) => ({ label, w: 110, n: 1, text: () => f1(v), full: () => f2(v) });
    const sheet = (title, filter, rows) => {
      const grid = new Grid({
        label: title, flat: true, rows: rows.slice(0, 100), links: true, sortable: true, filter: addFilter,
        cols: [
          { label: title.slice(3).replace(/^./, (x) => x.toUpperCase()), text: (r) => r.key || '(none)', href: (r) => r.key && filterHref('traces', filter, r.key), filter: (r) => [filter, r.key] },
          C.cost(), { label: 'Share', w: '24%', at: 420, n: 1, bar: 1, v: m.v, fmt: m.fmt, text: (r) => ((m.v(r) / all) * 100).toFixed(1) + '%', full: (r) => ((m.v(r) / all) * 100).toFixed(2) + '% of ' + m.label.toLowerCase() },
          // The counts drill down too: the traces behind them.
          { ...C.int('Spans', (r) => r.span_count, 600), href: (r) => r.key && filterHref('traces', filter, r.key) }, { ...C.int('Calls', (r) => r.llm_call_count), href: (r) => r.key && filterHref('traces', filter, r.key) }, ...[['In', 'input_tokens'], ['Out', 'output_tokens']].map(([label, k]) => ({ ...C.int(label, (r) => r.usage[k], 520), fmt: fmtCompact, text: (r) => fmtCompact(r.usage[k]), full: (r) => fmtInt(r.usage[k]) })),
        ],
        open: (r) => { if (r.key) location.hash = filterHref('traces', filter, r.key); },
      });
      grids.push(grid);
      return [h('div', { class: 'line' }, h('h2', { text: title + (rows.length > 100 ? ' (first 100 of ' + rows.length + ')' : '') })), grid.el];
    };
    grids.push(new Grid({
      label: 'Totals', cls: 'kpi', flat: true, links: true, rows: [total], cols: [
        kpi(coverage ? 'Known cost' : 'Cost', total, (r) => noPrice ? 'No price' : fmtUsd(r.cost_usd), (r) => costText(r, true)), kpi('Spans', total.span_count), kpi('Model calls', total.llm_call_count), kpi('Input tokens', total.usage.input_tokens),
        kpi('Output tokens', total.usage.output_tokens), kpi('Cache read', total.usage.cache_read_tokens), kpi('Failed spans', total.error_count, fmtInt),
      ],
    }), pivotSheet(days, models, m));
    const measure = h('span', { role: 'group', 'aria-label': 'Measure' }, Object.entries(MEASURES).map(([v, x]) => btn(x.label, () => {
      const p = new URLSearchParams(params);
      if (v === 'cost' && !noPrice) p.delete('metric'); else p.set('metric', v);
      setParams(p, true);
    }, { disabled: v === 'cost' && !!noPrice, 'aria-pressed': String(v === key) })));
    el.replaceChildren(el.firstChild, line, grids[0].el, h('div', { class: 'line' }, h('h2', { text: 'Per day (UTC), by model' }), measure), grids[1].el,
      ...sheet('By model', 'model', models),
      h('div', { class: 'pair' }, h('div', {}, sheet('By service', 'service', order(sumBy(pairsOf.groups, 'key')))), h('div', {}, sheet('By source', 'source', order(sumBy(pairsOf.groups, 'key2'))))));
    chain(grids);
    for (const g of grids) g.width = g.el.clientWidth;
    for (const g of grids) g.paint();
    grids[0].select(0, 0, { quiet: true });
    grids[1].el.scrollLeft = 1e6;
    grids[0].focus();
    count.textContent = 'Added up in ' + fmtDur(took);
    performance.mark('pl:usage-shown');
  }).catch((e) => {
    if (e.name !== 'AbortError') el.replaceChildren(el.firstChild, line, errorBox(e));
  });
  return { el, title: 'Dashboard', filters: true, destroy: () => { ac.abort(); grids.forEach((g) => g.destroy()); } };
}
VIEWS.dashboard = dashboardView;

/* ----------------------------------------------------------------- storage */

const units = ['bytes', 'KiB', 'MiB', 'GiB', 'TiB'];
/** Bytes as a short size: 512 bytes, 3.4 MiB. */
function fmtBytes(n) {
  if (n == null) return '';
  let i = 0;
  let x = n;
  while (x >= 1024 && i < units.length - 1) { x /= 1024; i++; }
  return (i ? x.toFixed(x < 10 ? 1 : 0) : String(x)) + ' ' + units[i];
}
const exactBytes = (n) => (n == null ? '' : fmtInt(n) + ' bytes');
const share = (used, cap) => (cap ? Math.min(999, (used / cap) * 100) : null);

const retentionText = (days) => days ? days + (days === 1 ? ' day' : ' days') : 'No age limit';

function retentionConfig(name, days) {
  if (name !== '' && !projectName.test(name)) return '';
  if (!/^\d+$/.test(days) || Number(days) > 4294967295) return '';
  return (name ? 'project_retention_days.' + name : 'retention_days') + ' = ' + Number(days);
}

function retentionDialog(v) {
  const scopes = (v.projects || []).filter((p) => p.project && projectName.test(p.project));
  if (v.store_local_bytes != null) {
    scopes.unshift({ project: '', retention_days: v.default_retention_days });
  }
  if (!scopes.length) return dialog('retention-empty', 'Retention', h('p', { text: 'No project details available. Refresh Storage and try again.' }));
  const scope = h('select', { 'aria-label': 'Apply to' }, scopes.map((p) => h('option', { text: p.project || 'Server default', value: p.project })));
  const current = h('p', { class: 'd' });
  const days = h('input', { type: 'number', min: 0, max: 4294967295, step: 1, inputmode: 'numeric', 'aria-label': 'Days to keep' });
  const preview = h('div', {});
  const hint = h('p', {});
  const warning = h('p', { class: 'r', role: 'alert' });
  const update = () => {
    const line = retentionConfig(scope.value, days.value);
    preview.replaceChildren(line ? command(line) : 'Enter a whole number of days, starting at 0.');
    const old = scopes[scope.selectedIndex].retention_days;
    warning.hidden = !line || !Number(days.value) || (old > 0 && Number(days.value) >= old);
    warning.textContent = warning.hidden ? '' : 'Applying this shorter limit can permanently delete whole UTC days, including data in remote storage.';
  };
  scope.onchange = () => {
    const p = scopes[scope.selectedIndex];
    current.textContent = 'Current setting · ' + retentionText(p.retention_days);
    days.value = p.retention_days;
    hint.textContent = p.project
      ? 'If the project already has a setting, edit its entry in project_retention_days. Keep the other projects.'
      : 'Projects with their own setting keep it.';
    update();
  };
  days.oninput = update;
  scope.onchange();
  dialog('retention', 'Retention settings', h('div', { class: 'setup' },
    h('label', {}, 'Apply to', scope), current,
    h('label', {}, 'Days to keep', days),
    h('p', { text: 'Use 0 for no age limit. Storage size caps still apply.' }),
    h('p', { text: 'Preview only. To apply, update the server’s qulight.toml before any table headings and restart Qulight.' }),
    preview, hint, warning));
}

/** Disk use against the size cap, per project, from GET /v1/storage. */
function storageView() {
  const ac = new AbortController();
  const el = h('div', { class: 'usage fill', tabindex: '-1' }, h('h1', { class: 'sr', text: 'Storage' }), boot('Loading'));
  const grids = [];
  api('/v1/storage', { include_empty: true }, { signal: ac.signal }).then((v) => {
    const cap = v.retention_max_bytes;
    const used = v.store_local_bytes ?? v.local_bytes;
    const pct = share(used, cap);
    const kpi = (label, val, text, full) => ({ label, w: 120, n: 1, text: () => text(val), full: () => full(val) });
    const capText = (c) => (c == null ? 'none' : fmtBytes(c));
    const capFull = (c) => (c == null ? 'no size cap' : exactBytes(c) + (v.retention_max_bytes_setting === 'auto' ? ' (auto, set at start)' : ''));
    grids.push(new Grid({
      label: 'Totals', cls: 'kpi', plain: true, flat: true, rows: [v], cols: [
        kpi(v.store_local_bytes == null ? 'Used (project)' : 'Used', used, fmtBytes, exactBytes),
        kpi('Size cap', cap, capText, capFull),
        kpi('Of the cap', pct, (x) => (x == null ? '' : x.toFixed(0) + '%'), (x) => (x == null ? 'no size cap' : x.toFixed(2) + '% of the size cap')),
        kpi('Remote', v.remote_bytes, fmtBytes, exactBytes),
        kpi('Days deleted for size', v.days_dropped_for_size, fmtInt, (x) => fmtInt(x) + ' days since start, ' + exactBytes(v.bytes_dropped_for_size)),
        kpi('Log', v.wal && v.wal.backlog_bytes, fmtBytes, (x) => exactBytes(x) + ' in the write-ahead log (not counted toward the cap)'),
      ],
    }));
    const projects = v.projects || [];
    const grid = new Grid({
      label: 'Projects', flat: true, rows: projects, cols: [
        { label: 'Project', text: (p) => p.project || String(p.project_id) },
        { label: 'Local', w: 90, n: 1, sum: 1, v: (p) => p.local_bytes, fmt: fmtBytes, text: (p) => fmtBytes(p.local_bytes), full: (p) => exactBytes(p.local_bytes) },
        { label: 'Size cap', w: 90, n: 1, text: (p) => capText(p.retention_max_bytes), full: (p) => (p.retention_max_bytes == null ? 'no cap of its own' : exactBytes(p.retention_max_bytes)) },
        { label: 'Of its cap', w: 80, n: 1, at: 520, bar: 1, v: (p) => share(p.local_bytes, p.retention_max_bytes) || 0, fmt: (x) => x.toFixed(0) + '%', text: (p) => (p.retention_max_bytes == null ? '' : share(p.local_bytes, p.retention_max_bytes).toFixed(0) + '%') },
        { label: 'Remote', w: 90, n: 1, at: 600, v: (p) => p.remote_bytes, fmt: fmtBytes, text: (p) => fmtBytes(p.remote_bytes), full: (p) => exactBytes(p.remote_bytes) },
        C.int('Days', (p) => p.days.length, 440, 56),
        { label: 'Retention', w: 104, text: (p) => retentionText(p.retention_days) },
        { label: 'Oldest day', w: 96, at: 760, text: (p) => fmtDayNumber(p.oldest_day), full: (p) => isoDay(p.oldest_day) },
        { label: 'Newest day', w: 96, at: 840, text: (p) => fmtDayNumber(p.newest_day), full: (p) => isoDay(p.newest_day) },
      ],
    });
    grids.push(grid);
    let note = cap == null
      ? 'No size cap: old days are deleted only by age (retention_days), if set.'
      : 'Past the size cap the oldest whole days are deleted, never the current UTC day. ' +
        (v.retention_max_bytes_setting === 'auto' ? 'The cap is auto: set at start from the free disk space.' : 'Set by retention_max_bytes.');
    const free = v.wal?.free_bytes;
    if (free != null) note += ' Free on disk: ' + fmtBytes(free) + '.';
    const oldest = projects.reduce((a, p) => Math.min(a, Date.parse(isoDay(p.oldest_day)) || Infinity), Infinity);
    const age = Math.floor((Date.now() - oldest) / 86400000) + 1;
    if (v.store_local_bytes != null && age >= 2 && used > 0 && !v.remote_bytes && !v.days_dropped && !projects.some(p => p.retention_days || p.retention_max_bytes)) {
      const room = Math.min(cap == null ? Infinity : cap - used, free ?? Infinity);
      const days = Math.floor(room / (used / age));
      if (days >= 0 && days < 3650) note += ' Roughly ' + days + ' days to ' + (room === free ? 'disk full' : 'the cap') + ' at the retained daily average (' + fmtBytes(used / age) + '/day).';
    }
    const danger = pct >= 90 || (free != null && free < 1073741824) || projects.some(p => share(p.local_bytes, p.retention_max_bytes) >= 90);
    el.replaceChildren(el.firstChild, grids[0].el, h('div', { class: 'line' }, h('span', { class: danger ? 'r' : 'd', text: (danger ? 'Storage pressure. ' : '') + note })),
      h('div', { class: 'line' }, h('h2', { text: 'By project' }),
        btn('Retention settings', () => retentionDialog(v), { 'aria-haspopup': 'dialog' }),
        v.store_local_bytes != null && h('span', { text: 'Server default · ' + retentionText(v.default_retention_days) })), grid.el);
    chain(grids);
    for (const g of grids) g.width = g.el.clientWidth;
    for (const g of grids) g.paint();
    grids[0].select(0, 0, { quiet: true });
    grids[0].focus();
  }).catch((e) => {
    if (e.name !== 'AbortError') el.replaceChildren(el.firstChild, errorBox(e));
  });
  return { el, title: 'Storage', destroy: () => { ac.abort(); grids.forEach((g) => g.destroy()); } };
}
VIEWS.storage = storageView;

/* -------------------------------------------------------------------- live */

const MAX_LIVE = 20000;
function liveView(parts, params) {
  const ac = new AbortController();
  let paused = false;
  let received = 0;
  let lost = 0;
  let buffer = [];
  const state = h('span', { class: 'live-state', role: 'status', text: 'Connecting' });
  const pause = btn('Pause', () => toggle(), { 'aria-pressed': 'false', title: 'Pause (p)' });
  const clear = btn('Clear', () => { grid.set([]); received = 0; lost = 0; buffer = []; update(); put('#row', ''); put('#sum', ''); bar.show(''); });
  const { el: line, count } = filterLine(params, { live: true, extra: [state, h('span', { class: 'act' }, pause, clear)] });
  count.removeAttribute('role');
  const href = (r) => overlayHref('trace', r.trace_id, { span: r.span_id });
  const name = { label: 'Span', text: (r) => named(r.name), cell: (r, td) => td.append(h('a', { href: href(r), tabindex: '-1' }, errorMark(r, grid.width), named(r.name))), filter: (r) => ['name', r.name] };
  const model = (r) => pairs('model', [r.model]);
  const source = (r) => pairs('source', [r.source]);
  const grid = new Grid({
    label: 'New spans, newest first', keys: 'f p', unit: 'Span', cls: 'fill', start: name, clickOpens: true, filter: addFilter,
    cols: [
      { ...C.status((r) => r.status), filter: (r) => ['status', r.status === 'error' ? 'error' : 'ok'] }, C.when(), name,
      { label: 'Kind', w: 80, at: 560, cls: 'd', text: (r) => r.kind, filter: (r) => ['kind', r.kind] },
      { label: 'Service', w: 130, at: 1000, text: (r) => r.service || '', filter: (r) => ['service', r.service] },
      { label: 'Model', w: 210, at: 760, full: (r) => r.model || '', cell: filterCell(model) },
      { label: 'Source', w: 130, at: 1150, full: (r) => r.source || '', cell: filterCell(source) },
      C.dur(480), { ...C.tokens(640), full: (r) => exactTokens(r.usage) }, C.cost(),
    ],
    open: (r) => { location.hash = href(r); },
  });
  const note = h('div', { class: 'note' }, h('h2', { text: 'Waiting for new spans' }),
    h('p', {}, 'New spans show here as soon as they are stored. Send OTLP to ', h('code', { text: location.origin + '/v1/traces' })));
  grid.el.append(note);
  const update = () => {
    note.hidden = grid.rows.length > 0;
    count.textContent = fmtInt(received) + (received === 1 ? ' span' : ' spans') + (lost ? ', ' + fmtInt(lost) + ' dropped' : '') + (buffer.length ? ', ' + fmtInt(buffer.length) + ' waiting' : '');
  };
  const flush = () => {
    if (!paused && buffer.length) {
      for (const r of grid.rows) r.fresh = false;
      for (const r of buffer) { r.fresh = true; r.usage = r; }
      grid.prepend(buffer.reverse(), MAX_LIVE);
      buffer = [];
      if (grid.sel < 0) grid.select(0);
    }
    update();
  };
  const toggle = () => {
    paused = !paused;
    pause.textContent = paused ? 'Resume' : 'Pause';
    pause.setAttribute('aria-pressed', String(paused));
    flush();
  };
  async function connect() {
    while (!ac.signal.aborted) {
      try {
        const r = await fetch('/api/v1/tail' + qs(apiFilters(params, false)), { headers: { ...headers(), accept: 'text/event-stream' }, signal: ac.signal });
        if (r.status === 401 || r.status === 403) { await askKey(r.status); continue; }
        if (!r.ok) {
          const b = await r.json().catch(() => ({}));
          throw new Error((b.error && b.error.message) || 'status ' + r.status);
        }
        state.textContent = 'Connected';
        const reader = r.body.pipeThrough(new TextDecoderStream()).getReader();
        let text = '';
        for (;;) {
          const { value, done } = await reader.read();
          if (done) break;
          text += value;
          const events = text.split('\n\n');
          text = events.pop();
          for (const evt of events) {
            let type = '';
            let data = '';
            for (const l of evt.split('\n')) {
              if (l.startsWith('event:')) type = l.slice(6).trim();
              else if (l.startsWith('data:')) data += l.slice(5).trim();
            }
            if (!data) continue;
            const v = JSON.parse(data);
            if (type === 'spans') { received += v.length; buffer = buffer.concat(v).slice(-MAX_LIVE); flush(); }
            else if (type === 'lost') { lost += v.spans; update(); }
          }
        }
        state.textContent = 'Reconnecting';
      } catch (e) {
        if (ac.signal.aborted) return;
        state.textContent = 'Disconnected, trying again: ' + e.message;
      }
      await new Promise((res) => setTimeout(res, 2000));
    }
  }
  connect();
  update();
  return {
    el: h('div', { class: 'fill page' }, h('h1', { class: 'sr', text: 'Live' }), line, grid.el),
    grid,
    filters: true,
    title: 'Live',
    destroy: () => { ac.abort(); grid.destroy(); },
    filter: () => { const r = grid.current(); if (r) filterMenu([...model(r), ...source(r)]); },
    pause: toggle,
  };
}
VIEWS.live = liveView;

/* ---------------------------------------------------------------- keyboard */

function helpDialog() {
  if ($('dialog[open]')) return;
  dialog('help', 'Keyboard', h('table', {}, h('tbody', {}, [
    ['j k ↓ ↑', 'Next and previous row or message'], ['h l ← →', 'Previous and next column; close and open a span'],
    ['Shift ↓ ↑', 'Select rows; the status bar adds them up'], ['Space', 'Check the row (or the selected rows) for export and copying'],
    ['PgDn PgUp Home End', 'A page down or up, first and last column (with Ctrl: first and last row)'],
    ['Ctrl C', 'Copy the cell, or the checked or selected rows for a spreadsheet'], ['s', 'Sort by the column of the cursor; again: the other way'],
    ['Enter', 'Open the row'], ['Esc', 'Close the trace, go back, or close this'], ['/', 'Search and filter: refund model:gpt-5 status:error not:test regex:"order \\d+" word:timeout (whole word)'],
    ['f', 'Filter by a model or source of the row'], [MOD + ' click', 'Filter by the value clicked'], ['1 2 3', 'Tabs of a trace or session'],
    ['g t', 'Go to traces'], ['g s', 'Go to sessions'], ['g u', 'Go to the dashboard'], ['g l', 'Go to live'], ['g d', 'Go to storage (disk use)'],
    ['p', 'Pause or resume live'], ['?', 'This list'],
  ].map(([k, v]) => h('tr', {}, h('th', { scope: 'row' }, k.split(' ').flatMap((x) => [h('kbd', { text: x }), ' '])), h('td', { text: v }))))));
}

let gPending = 0;
function onKey(e) {
  const t = e.target;
  if (e.defaultPrevented || e.altKey || $('dialog[open]') || /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName)) return;
  const v = (overlay && overlay.ctx) || current || {};
  const key = /^[JK]$/.test(e.key) ? e.key.toLowerCase() : e.key;
  // The details and the conversation scroll by themselves; letters still move the cursor.
  const scrolls = t.closest('.side, .convo');
  const move = (di, dj) => {
    if (scrolls && key.length > 1) return false;
    if (di && v.jump && t.tagName !== 'TABLE') v.jump(di);
    else if (dj && t.role === 'tab') v.tabBy(dj);
    else if (dj && v.side && !e.shiftKey && G === v.sideOf && v.side(dj)) return true;
    else if (G) G.move(di, dj, e.shiftKey);
    else return false;
    return true;
  };
  const edge = (d) => G && !scrolls && (e.ctrlKey || e.metaKey ? move(d * 1e9, 0) : move(0, d * 1e9));
  const page = G && !G.flat ? Math.max(1, Math.floor(G.el.clientHeight / ROW) - 2) : 5;
  // Enter, Space and f act on the row under the cursor: while the cursor is hidden (a list
  // just opened) they do nothing, as there is nothing on screen to act on.
  const keys = {
    j: () => move(1, 0), ArrowDown: () => move(1, 0), k: () => move(-1, 0), ArrowUp: () => move(-1, 0),
    h: () => move(0, -1), ArrowLeft: () => move(0, -1), l: () => move(0, 1), ArrowRight: () => move(0, 1),
    PageDown: () => move(page, 0), PageUp: () => move(-page, 0), Home: () => edge(-1), End: () => edge(1),
    Enter: () => G && G.live && !t.closest('a, button, summary') && !scrolls && (G.activate(), true),
    Escape: () => {
      if (scrolls && G && t.closest('.side')) G.focus();
      else if (G && G.anchor !== G.sel) G.select(G.sel);
      else if (v.back) v.back();
      return true;
    },
    '/': () => { $('#search').focus(); return true; },
    g: () => { gPending = Date.now(); return true; },
    p: () => v.pause && (v.pause(), true), f: () => v.filter && G && G.live && (v.filter(), true),
    s: () => G && G.sortable && (G.sortBy(G.col), true),
    ' ': () => G && G.live && G.check && !t.closest('a, button, summary') && (G.toggleHere(), true),
    '?': () => { helpDialog(); return true; },
  };
  for (const n of [1, 2, 3]) keys[n] = () => v.tab && (v.tab(n - 1), true);
  if ((e.ctrlKey || e.metaKey) && key !== 'Home' && key !== 'End') return;
  const to = Date.now() - gPending < 1200 && { t: 'traces', s: 'sessions', u: 'dashboard', l: 'live', d: 'storage' }[key];
  gPending = 0;
  if (to) { e.preventDefault(); goTo('#/' + to); } else if (Object.hasOwn(keys, key) && keys[key]()) e.preventDefault();
}

/* -------------------------------------------------------------------- boot */

if (typeof document === 'undefined') {
  // Loaded by the Node tests (crates/qulight-ui/tests/turns.test.mjs), not a browser.
  module.exports = { costText, priceCoverage, rateText, toolNames, turnGroups, turnsOf, parseQuery, queryText, safeCell, buildTree, flatten, fmtCompact, fmtUsd, exactUsd, fmtDur, splitList, joinList, dropFilter };
} else {
  window.__pl = { lists: [] };
  // Every step of the app is a new hash (a popstate comes with each one too: not heard, or
  // route would run twice).
  window.addEventListener('hashchange', route);
  window.addEventListener('storage', (e) => {
    if (auth.remembered && (e.key === KEY_STORE || e.key === null) && e.newValue !== auth.key) {
      history.replaceState(null, '', '#/traces');
      location.reload();
    }
  });
  window.addEventListener('pageshow', (e) => { if (e.persisted) location.reload(); });
  document.addEventListener('keydown', onKey);
  document.addEventListener('copy', (e) => {
    if (copying !== null) {
      e.clipboardData.setData('text/plain', copying);
      copying = null;
      e.preventDefault();
      return;
    }
    // A hidden cursor has no row to copy (checked rows still copy).
    if (!G || document.activeElement !== G.table || !getSelection().isCollapsed || (!G.live && !G.picked())) return;
    e.clipboardData.setData('text/plain', G.tsv());
    e.preventDefault();
    const [lo, hi] = G.range();
    const n = G.picked() ? G.picked().length : hi - lo + 1;
    say(n > 1 || G.picked() ? fmtInt(n) + ' rows copied' : 'Cell copied');
  });
  // The tab of the view that is open loads it again.
  for (const a of document.querySelectorAll('nav a, #brand')) a.addEventListener('click', (e) => { if (a.hash === location.hash) { e.preventDefault(); reload(); } });
  $('#help-btn').addEventListener('click', helpDialog);
  bar.start();
  showKeyButton();
  route();
  showProject();
}
