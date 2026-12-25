// The server copy's TERMINALS panel (always-on step 3): the terminals of the computers that are off,
// as they last saved them (the step 1 shelf refs: `shelfidx` / `shelf`), read only. Terminals run on
// the computers; nothing here starts one. Registered by code.js on a server-copy workbench.
//
//   registerSrvTerminals(wb, {copy}) → {dispose}
//     copy   openSrvCopy(…) (srvcopy.js): shelves(), shelfGet(machineId, tag), on('vault', fn)

import { h, VSCODE_TERM_THEME, termFont } from '../ui.js';
import { openTermView } from '../termview.js';
import { SRV_TERM_NOTE, shelfRowText, shelfBannerText } from './alwayson.js';

const CSS_ID = 'srvterm-css';
const CSS = `
.srvterm { display: flex; flex: 1; min-height: 0; min-width: 0; }
.srvterm-list { width: 240px; min-width: 160px; overflow: auto; border-right: 1px solid var(--wbc-border, #2b2b2b); padding: 4px 0; }
.srvterm-note { padding: 6px 10px; opacity: .8; font-size: 12px; }
.srvterm-pc { padding: 6px 10px 2px; font-size: 11px; text-transform: uppercase; opacity: .7; }
.srvterm-row { display: block; width: 100%; text-align: left; background: none; border: 0; color: inherit; padding: 4px 10px 4px 16px; cursor: pointer; font: inherit; }
.srvterm-row:hover, .srvterm-row.on { background: var(--wbc-list-hover, rgba(255,255,255,.06)); }
.srvterm-row small { display: block; opacity: .7; }
.srvterm-main { position: relative; flex: 1; min-width: 0; min-height: 0; display: flex; }
`;

function ensureCss() {
  if (typeof document === 'undefined' || document.getElementById(CSS_ID)) return;
  const el = document.createElement('style');
  el.id = CSS_ID;
  el.textContent = CSS;
  document.head.append(el);
}

const errText = (err) => (err && err.message ? err.message : String(err));

export function registerSrvTerminals(wb, { copy } = {}) {
  if (!wb || !wb.panel || !copy) return { dispose() {} };
  ensureCss();
  let view = null;
  wb.panel.register({
    id: 'srv.terminals',
    title: 'Terminals',
    order: 30,
    mount(container) {
      view = mountList(wb, container, copy);
      return view;
    },
  });
  return { dispose() { if (view) view.dispose(); } };
}

function mountList(wb, container, copy) {
  const list = h('div', { class: 'srvterm-list', role: 'list' });
  const main = h('div', { class: 'srvterm-main' });
  const root = h('div', { class: 'srvterm' }, list, main);
  container.append(root);
  const ctx = {
    look: 'vscode',
    termTheme: VSCODE_TERM_THEME,
    termFont: termFont(),
    get windowsPty() { return wb.app && wb.app.windowsPty; },
  };
  let shown = false;
  let disposed = false;
  let current = null; // {key, api, pane}
  let loading = null;
  let rows = [];

  function render(shelves, error) {
    const kids = [h('div', { class: 'srvterm-note' }, SRV_TERM_NOTE)];
    if (error) kids.push(h('div', { class: 'wbc-message' }, `The saved terminals could not be read: ${error}`));
    rows = [];
    for (const s of shelves) {
      if (s.machine.online || !s.terms.length) continue;
      kids.push(h('div', { class: 'srvterm-pc' }, s.machine.name));
      for (const t of s.terms) {
        const key = `${s.machine.id}\n${t.tag}`;
        const b = h('button', {
          type: 'button', class: ['srvterm-row', current && current.key === key && 'on'], role: 'listitem',
          onClick: () => openOne(s.machine, t, key),
        }, String(t.title || 'Terminal'), h('small', shelfRowText(s.machine.name, Number(t.at) || s.at)));
        rows.push(b);
        kids.push(b);
      }
    }
    if (!rows.length && !error) kids.push(h('div', { class: 'wbc-message dim' }, 'No terminals were saved.'));
    list.replaceChildren(...kids);
  }

  async function load() {
    if (loading || disposed) return loading;
    loading = (async () => {
      try { render(await copy.shelves(), ''); } catch (err) { render([], errText(err)); }
    })().finally(() => { loading = null; });
    return loading;
  }

  function closeCurrent() {
    if (!current) return;
    try { if (current.api) current.api.close(); } catch { /* ignore */ }
    current.pane.remove();
    current = null;
  }

  async function openOne(machine, t, key) {
    if (current && current.key === key) return;
    closeCurrent();
    const pane = h('div', { class: 'wbc-term-pane' });
    main.append(pane);
    const mine = { key, api: null, pane };
    current = mine;
    for (const r of rows) r.classList.remove('on');
    const msg = h('div', { class: 'wbc-message dim' }, 'Reading its last output…');
    pane.append(msg);
    let snap;
    try {
      snap = await copy.shelfGet(machine.id, t.tag);
    } catch (err) {
      if (current === mine) msg.textContent = `The last output of this terminal could not be read: ${errText(err)}`;
      return;
    }
    if (current !== mine || disposed) return;
    msg.remove();
    const s = snap && typeof snap === 'object' ? snap : {};
    const at = Number(s.at) || Number(t.at) || 0;
    try {
      mine.api = openTermView(ctx, {
        id: `srv:${key}`, title: String(s.title || t.title || 'Terminal'),
        embed: { host: pane, onClosed: () => { if (current === mine) { current = null; pane.remove(); } } },
        readOnly: { cols: Number(s.cols) || Number(t.cols) || 80, rows: Number(s.rows) || Number(t.rows) || 24, vt: typeof s.vt === 'string' ? s.vt : '', at, note: shelfBannerText(machine.name, at) },
      });
    } catch (err) {
      pane.append(h('div', { class: 'wbc-message' }, `This terminal could not be shown: ${errText(err)}`));
    }
    load();
  }

  const off = copy.on('vault', () => { if (shown) load(); });

  return {
    show() { shown = true; load(); },
    hide() { shown = false; },
    focus() {},
    dispose() {
      disposed = true;
      try { off(); } catch { /* ignore */ }
      closeCurrent();
      root.remove();
    },
  };
}
