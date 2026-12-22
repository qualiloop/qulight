// Qulight Observability docs search. Loads the prebuilt index (search-index.json, same
// folder) on first use and searches it in the page: no server, no other hosts.
'use strict';
(() => {
  const box = document.querySelector('.search');
  if (!box || !window.fetch) return;
  box.hidden = false;
  const input = box.querySelector('input');
  const list = box.querySelector('.results');
  const status = document.getElementById('search-status');
  const root = document.documentElement.dataset.root || '';
  let index = null;
  let loading = null;
  // Common words the index leaves out (the docs build fills in the list from site.rs).
  const STOP = new Set([] /* STOP_WORDS */);

  const load = () => {
    if (!loading) {
      loading = fetch(root + 'search-index.json')
        .then((r) => (r.ok ? r.json() : []))
        .then((data) => {
          index = data.map((e) => ({ ...e, hl: e.h.toLowerCase(), pl: e.p.toLowerCase(), words: e.w.split(' ') }));
        })
        .catch(() => { index = []; });
    }
    return loading;
  };

  // Every term must start a word of the section (or appear in its heading).
  const score = (e, terms) => {
    let total = 0;
    for (const t of terms) {
      let s = 0;
      if (e.hl.includes(t)) s += 10;
      if (e.pl.includes(t)) s += 3;
      for (const w of e.words) {
        if (w === t) { s += 3; break; }
        if (w.startsWith(t)) { s += 1; break; }
      }
      if (!s) return 0;
      total += s;
    }
    return total;
  };

  const el = (tag, cls, text) => {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text) n.textContent = text;
    return n;
  };

  const show = () => {
    const q = input.value.trim().toLowerCase();
    list.textContent = '';
    if (!q || !index) { list.hidden = true; status.textContent = ''; return; }
    const all = q.split(/[^\p{L}\p{N}_]+/u).filter((t) => t.length > 0);
    // A common word is not in the index; it is still used when the search has nothing
    // else (then only headings and page titles can match it).
    const rest = all.filter((t) => !STOP.has(t));
    const terms = rest.length ? rest : all;
    const hits = index
      .map((e) => [score(e, terms), e])
      .filter(([s]) => s > 0)
      .sort((a, b) => b[0] - a[0])
      .slice(0, 12);
    if (!hits.length) {
      list.append(el('li', 'none', 'No results'));
    }
    for (const [, e] of hits) {
      const li = el('li');
      const a = el('a');
      a.href = root + e.u;
      a.append(el('span', 'where', e.p), document.createTextNode(e.h), el('span', 'snip', e.s));
      li.append(a);
      list.append(li);
    }
    list.hidden = false;
    status.textContent = hits.length ? hits.length + ' results' : 'No results';
  };

  const links = () => [...list.querySelectorAll('a')];

  input.addEventListener('focus', load);
  input.addEventListener('input', () => { load().then(show); });
  input.addEventListener('keydown', (ev) => {
    if (ev.key === 'ArrowDown') { const l = links(); if (l.length) { ev.preventDefault(); l[0].focus(); } }
    else if (ev.key === 'Enter') { const l = links(); if (l.length) { ev.preventDefault(); l[0].click(); } }
    else if (ev.key === 'Escape') { input.value = ''; show(); }
  });
  list.addEventListener('keydown', (ev) => {
    const l = links();
    const i = l.indexOf(document.activeElement);
    if (ev.key === 'ArrowDown' && i < l.length - 1) { ev.preventDefault(); l[i + 1].focus(); }
    else if (ev.key === 'ArrowUp') { ev.preventDefault(); (i > 0 ? l[i - 1] : input).focus(); }
    else if (ev.key === 'Escape') { input.focus(); input.value = ''; show(); }
  });
  document.addEventListener('keydown', (ev) => {
    if (ev.key === '/' && !/^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement.tagName)) {
      ev.preventDefault();
      input.focus();
    }
  });
  document.addEventListener('click', (ev) => {
    if (!box.contains(ev.target)) list.hidden = true;
  });
})();
