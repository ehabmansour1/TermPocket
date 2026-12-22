// TermPocket Desktop — "Choose a PC" launcher (the window's start page).
//
// Lists the saved PCs (hosts_list), offers "This PC" when a local agent is installed (local_agent),
// adds / edits / removes PCs (host_save, host_delete; tokens go to the OS keychain on the Rust side)
// and connects: the chosen {id, name, url, token} is handed to the workbench through sessionStorage
// (js/desktop.js) and index.html takes over. Staged next to index.html, so it imports the web app's
// own modules. Remote and user strings are rendered with textContent only (h() children).

import { h, setChildren, relTime } from './js/ui.js';
import { icon } from './js/icons.js';
import { parseTokenInput } from './js/pair.js';
import {
  DESKTOP_APP, normalizeHostUrl, displayAddress, writeSession, clearSession, takeLauncherError, invoke,
} from './js/desktop.js';

const LOCAL_ID = 'local';
const PROBE_TIMEOUT = 4000;

const errEl = document.getElementById('lnError');
const localSection = document.getElementById('lnLocalSection');
const localList = document.getElementById('lnLocal');
const hostList = document.getElementById('lnHosts');
const formHost = document.getElementById('lnForm');
const addBtn = document.getElementById('lnAdd');

let hosts = [];
let busy = false;
let editing = null; // null · 'new' · host id

/* ----------------------------------------------------------------- helpers */

function showError(text) {
  errEl.hidden = !text;
  setChildren(errEl, text ? [icon('alert', { size: 16 }), h('span', null, text)] : []);
}

const errText = (err) => (err && err.message) || String(err || 'Unknown error');

/** lastUsed may come in ms or s since the epoch. */
function lastUsedText(ts) {
  if (!ts) return 'Never used';
  const ms = ts < 1e12 ? ts * 1000 : ts;
  return `Used ${relTime(ms)}`;
}

/** Reachability dot: any HTTP answer from the address counts (no-cors, opaque), a network error does not. */
function probe(url, dot) {
  dot.dataset.state = 'checking';
  dot.title = 'Checking…';
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), PROBE_TIMEOUT);
  fetch(`${url}/healthz`, { mode: 'no-cors', cache: 'no-store', credentials: 'omit', signal: ctl.signal })
    .then(() => { dot.dataset.state = 'up'; dot.title = 'Reachable'; })
    .catch(() => { dot.dataset.state = 'down'; dot.title = 'Not reachable right now'; })
    .finally(() => clearTimeout(timer));
}

function setBusy(on) {
  busy = on;
  document.body.classList.toggle('ln-busy', on);
  for (const b of document.querySelectorAll('.ln-btn, .ln-icon-btn')) b.disabled = on;
}

/* ----------------------------------------------------------------- connect */

function connect({ id, name, url, token }) {
  if (!writeSession({ id, name, url, token })) { showError('Could not start the session (storage unavailable).'); return; }
  location.replace('index.html');
}

async function connectSaved(host) {
  if (busy) return;
  showError('');
  setBusy(true);
  let token = null;
  try {
    token = await invoke('host_token', { id: host.id });
  } catch (err) {
    setBusy(false);
    showError(`Could not read the token of “${host.name}” from the keychain: ${errText(err)}`);
    return;
  }
  if (!token) {
    setBusy(false);
    openForm(host, 'No pairing token is saved for this PC. Paste its pairing link or token.');
    return;
  }
  connect({ id: host.id, name: host.name, url: host.url, token });
}

/* -------------------------------------------------------------------- rows */

function hostRow({ name, url, meta, badge, onConnect, actions = [] }) {
  const dot = h('span', { class: 'ln-dot', 'aria-hidden': 'true' });
  const main = h('button', { type: 'button', class: 'ln-row-main', title: `Connect to ${name}`, onClick: onConnect },
    h('span', { class: 'ln-row-icon' }, icon('monitor', { size: 20 }), dot),
    h('span', { class: 'ln-row-text' },
      h('span', { class: 'ln-row-name' }, name, badge ? h('span', { class: 'ln-badge' }, badge) : null),
      h('span', { class: 'ln-row-url' }, displayAddress(url))),
    h('span', { class: 'ln-row-meta' }, meta || ''));
  const row = h('li', { class: 'ln-row' }, main,
    h('span', { class: 'ln-row-actions' }, actions,
      h('button', { type: 'button', class: 'ln-btn ln-btn-primary', onClick: onConnect }, 'Connect')));
  probe(url, dot);
  return row;
}

function iconButton(name, label, onClick) {
  return h('button', { type: 'button', class: 'ln-icon-btn', title: label, 'aria-label': label, onClick }, icon(name, { size: 16 }));
}

function renderHosts() {
  if (!hosts.length) {
    setChildren(hostList, h('li', { class: 'ln-empty' },
      'No saved PCs yet. Use ', h('b', null, 'Add PC'), ' with the address of a TermPocket agent and its pairing link.'));
    return;
  }
  const sorted = [...hosts].sort((a, b) => (b.lastUsed || 0) - (a.lastUsed || 0) || a.name.localeCompare(b.name));
  setChildren(hostList, sorted.map((host) => {
    if (editing === host.id) return h('li', { class: 'ln-row ln-row-editing' }, h('span', { class: 'ln-row-name' }, host.name), h('span', { class: 'ln-row-meta' }, 'Editing…'));
    const removeBtn = iconButton('trash', `Remove ${host.name}`, () => confirmRemove(host, row));
    const row = hostRow({
      name: host.name,
      url: host.url,
      meta: lastUsedText(host.lastUsed),
      onConnect: () => connectSaved(host),
      actions: [iconButton('edit', `Edit ${host.name}`, () => openForm(host)), removeBtn],
    });
    return row;
  }));
}

function confirmRemove(host, row) {
  if (busy) return;
  const bar = h('div', { class: 'ln-confirm', role: 'alertdialog', 'aria-label': `Remove ${host.name}?` },
    h('span', null, 'Remove ', h('b', null, host.name), ' and its saved token?'),
    h('button', { type: 'button', class: 'ln-btn ln-btn-secondary', onClick: () => bar.remove() }, 'Cancel'),
    h('button', {
      type: 'button', class: 'ln-btn ln-btn-danger', onClick: async () => {
        setBusy(true);
        try {
          await invoke('host_delete', { id: host.id });
          hosts = hosts.filter((x) => x.id !== host.id);
        } catch (err) {
          showError(`Could not remove “${host.name}”: ${errText(err)}`);
        }
        setBusy(false);
        renderHosts();
      },
    }, 'Remove'));
  for (const old of hostList.querySelectorAll('.ln-confirm')) old.remove();
  row.append(bar);
  bar.querySelector('.ln-btn-danger').focus();
}

/* -------------------------------------------------------------------- form */

function field(label, input, hint) {
  return h('label', { class: 'ln-field' },
    h('span', { class: 'ln-field-label' }, label), input,
    hint ? h('span', { class: 'ln-field-hint' }, hint) : null);
}

/** Add (host = null) or edit a saved PC. */
function openForm(host = null, notice = '') {
  editing = host ? host.id : 'new';
  const nameIn = h('input', { class: 'ln-input', type: 'text', maxlength: 64, autocomplete: 'off', spellcheck: false, placeholder: 'Work laptop' });
  const urlIn = h('input', {
    class: 'ln-input mono', type: 'text', autocomplete: 'off', spellcheck: false, autocapitalize: 'off',
    placeholder: 'https://mypc.tailnet.ts.net',
  });
  const tokenIn = h('input', {
    class: 'ln-input mono', type: 'password', autocomplete: 'off', spellcheck: false, autocapitalize: 'off',
    placeholder: host ? 'Leave empty to keep the saved token' : 'Paste the pairing link or token',
  });
  const formErr = h('div', { class: 'ln-form-error', role: 'alert', hidden: !notice }, notice);
  if (host) { nameIn.value = host.name; urlIn.value = host.url; }

  // A pairing link (https://pc/#token=…) also carries the address: fill it in when still empty.
  tokenIn.addEventListener('input', () => {
    const v = tokenIn.value.trim();
    if (!urlIn.value.trim() && /^https?:\/\//i.test(v) && /[#&?]token=/.test(v)) {
      const base = normalizeHostUrl(v);
      if (base) urlIn.value = base;
    }
  });

  const fail = (text, input) => { formErr.hidden = false; formErr.textContent = text; if (input) input.focus(); };

  const save = async (andConnect) => {
    if (busy) return;
    const url = normalizeHostUrl(urlIn.value);
    if (!url) { fail('Enter an http:// or https:// address, such as http://127.0.0.1:8765 or https://pc.example.com.', urlIn); return; }
    const rawToken = tokenIn.value.trim();
    const token = rawToken ? parseTokenInput(rawToken) : null;
    if (rawToken && !token) { fail('That doesn’t look like a pairing link or token.', tokenIn); return; }
    if (!host && !token) { fail('Paste the pairing link or token of this PC.', tokenIn); return; }
    const name = nameIn.value.trim() || displayAddress(url);
    const payload = { name, url };
    if (host) payload.id = host.id;
    if (token) payload.token = token;
    setBusy(true);
    let saved;
    try {
      saved = await invoke('host_save', { host: payload });
    } catch (err) {
      setBusy(false);
      fail(`Could not save this PC: ${errText(err)}`);
      return;
    }
    hosts = hosts.filter((x) => x.id !== saved.id).concat(saved);
    if (andConnect) {
      if (token) { connect({ id: saved.id, name: saved.name, url: saved.url, token }); return; }
      setBusy(false);
      closeForm();
      connectSaved(saved);
      return;
    }
    setBusy(false);
    closeForm();
  };

  const form = h('form', { class: 'ln-form', novalidate: true, 'aria-label': host ? `Edit ${host.name}` : 'Add a PC' },
    h('div', { class: 'ln-form-title' }, host ? `Edit “${host.name}”` : 'Add a PC'),
    field('Name', nameIn),
    field('Address', urlIn, 'http://127.0.0.1:8765 · https://mypc.tailnet.ts.net · https://pc.example.com'),
    field(host ? 'New pairing link or token' : 'Pairing link or token', tokenIn,
      'From the agent’s QR / pairing page. Everything after #token= works too.'),
    formErr,
    h('div', { class: 'ln-form-actions' },
      h('button', { type: 'button', class: 'ln-btn ln-btn-secondary', onClick: () => closeForm() }, 'Cancel'),
      h('button', { type: 'button', class: 'ln-btn ln-btn-secondary', onClick: () => save(false) }, 'Save'),
      h('button', { type: 'submit', class: 'ln-btn ln-btn-primary' }, 'Save & connect')));
  form.addEventListener('submit', (e) => { e.preventDefault(); save(true); });
  form.addEventListener('keydown', (e) => { if (e.key === 'Escape') { e.preventDefault(); closeForm(); } });

  setChildren(formHost, form);
  formHost.hidden = false;
  addBtn.hidden = true;
  renderHosts();
  (host && !notice ? nameIn : host ? tokenIn : urlIn).focus();
}

function closeForm() {
  editing = null;
  setChildren(formHost);
  formHost.hidden = true;
  addBtn.hidden = false;
  renderHosts();
}

/* -------------------------------------------------------------------- boot */

async function loadLocal() {
  let local = null;
  try { local = await invoke('local_agent'); } catch { local = null; }
  const url = local && normalizeHostUrl(local.url);
  if (!url || !local.token) { localSection.hidden = true; return; }
  localSection.hidden = false;
  setChildren(localList, hostRow({
    name: 'This PC',
    url,
    badge: 'local agent',
    meta: 'Paired automatically',
    onConnect: () => { if (!busy) connect({ id: LOCAL_ID, name: 'This PC', url, token: String(local.token) }); },
  }));
}

async function loadHosts() {
  try {
    const list = await invoke('hosts_list');
    hosts = (Array.isArray(list) ? list : [])
      .filter((x) => x && x.id && normalizeHostUrl(x.url))
      .map((x) => ({ ...x, id: String(x.id), url: normalizeHostUrl(x.url), name: String(x.name || '').trim() || displayAddress(x.url) }));
  } catch (err) {
    hosts = [];
    showError(`Could not load the saved PCs: ${errText(err)}`);
  }
  renderHosts();
}

addBtn.addEventListener('click', () => openForm(null));

clearSession(); // coming back here ends the previous session
showError(takeLauncherError());
if (!DESKTOP_APP) {
  showError('This page is part of TermPocket Desktop. In a browser, open the agent’s own address instead.');
  addBtn.disabled = true;
  renderHosts();
} else {
  loadLocal();
  loadHosts();
}
