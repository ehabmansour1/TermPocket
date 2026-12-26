// The rendering of "Keep working when a computer is off" (TermPocket 2.4, handoff spec C1, C14 U1) for
// the desktop app's Welcome page (welcome.js) and the PCs card (pcs.js): the banners, the card, the
// "Sync problems" list, the "While you were away" card, the PC's code dialog and the Mac's setup
// dialog. The texts and the steps are handoff.js (tested in plain Node); this module only builds
// nodes. Remote strings (names, titles, problem texts) are always text (h() children), never HTML.
// Nothing runs at import: everything here is called by welcome.js / pcs.js.

import { h, setChildren, copyText } from '../ui.js';
import { ci, linkCss } from './base.js';
import {
  TEXTS, createSetup, setupStepText, codeCountText, codeGroups, cardStateText, safeText, seedingText, speedText,
  usageText, relayText, overCapText, speedValue, claudeQuestionText, claudeAsks, launchValue, problemRows, awayText,
} from './handoff.js';

const errText = (err) => (err && err.message) || String(err || 'Unknown error');

export function ensureHandoffCss() { linkCss('./handoff.css'); }

function btn(label, { primary = false, small = true, disabled = false, title = null, onClick } = {}) {
  return h('button', {
    type: 'button', class: ['wb-btn', primary ? 'primary' : 'secondary', small && 'small'], disabled: !!disabled, title,
    onClick: (e) => { if (onClick) onClick(e); },
  }, label);
}
const note = (text, cls = null) => h('p', { class: ['tpw-note', cls] }, text);
const row = (icon, tone, text) => h('div', { class: ['tpw-row', tone ? `tone-${tone}` : null] }, ci(icon), h('span', { class: 'tpw-result' }, text));

/* ------------------------------------------------------------------ dialogs */

/** The one consent line → 'on' | 'files' | null. */
export async function askConsent(wb) {
  const i = await wb.dialog({
    message: TEXTS.cardTitle, detail: TEXTS.consent,
    buttons: [TEXTS.turnOn, TEXTS.filesOnly, TEXTS.cancel], type: 'info', cancelId: 2,
  });
  return i === 0 ? 'on' : i === 1 ? 'files' : null;
}

async function askReplaceKey(wb, pcName) {
  const i = await wb.dialog({
    message: 'Replace this computer\'s sync key?',
    detail: `The code from ${pcName || 'the PC'} carries another sync key. Uploads made with the old key can no longer be read here.`,
    buttons: ['Replace Key', 'Keep Mine'], type: 'warning', cancelId: 1,
  });
  return i === 0;
}

async function askPlan(wb, text) {
  const i = await wb.dialog({ message: TEXTS.cardTitle, detail: text, buttons: [TEXTS.copyNow, TEXTS.cancel], type: 'info', cancelId: 1 });
  return i === 0;
}

/** createSetup's ask() with the workbench dialogs. */
export function handoffAsk(wb) {
  return async (what, data = {}) => {
    if (what === 'consent') return askConsent(wb);
    if (what === 'replaceKey') return askReplaceKey(wb, data.pc && data.pc.name);
    if (what === 'plan') return askPlan(wb, data.text);
    return null;
  };
}

/** A modal box in the workbench's overlay (the dialog's look) → {body, foot, close(), closed}. */
function modal(wb, { label, onClose = null } = {}) {
  ensureHandoffCss();
  const body = h('div', { class: 'tph-modal-body' });
  const foot = h('div', { class: 'wb-dialog-buttons' });
  let closed = false;
  const prevFocus = document.activeElement;
  const box = h('div', { class: ['wb-dialog', 'tph-modal'], role: 'dialog', 'aria-modal': 'true', 'aria-label': label || TEXTS.cardTitle, tabindex: '-1' },
    h('div', { class: 'wb-dialog-toolbar' }, h('button', { type: 'button', class: 'wb-action', 'aria-label': 'Close Dialog', title: 'Close Dialog', onClick: () => close() }, ci('close'))),
    body, foot);
  const shade = h('div', { class: ['wb-dialog-shade', 'tph-shade'] }, box);
  box.addEventListener('keydown', (e) => {
    e.stopPropagation();
    if (e.key === 'Escape') { e.preventDefault(); close(); }
  });
  (wb.overlay || document.body).append(shade);
  setTimeout(() => { if (!closed) box.focus(); }, 0);
  function close() {
    if (closed) return;
    closed = true;
    shade.remove();
    try { if (onClose) onClose(); } catch (err) { console.warn('[termpocket] handoff dialog', err); }
    try { if (prevFocus && prevFocus.focus) prevFocus.focus({ preventScroll: true }); } catch { /* ignore */ }
  }
  return { body, foot, close, get closed() { return closed; } };
}

/** The code field: password input (no form, nothing for a password manager), Show toggle, "17 of 28". */
function codeField(onEnter) {
  const input = h('input', {
    type: 'password', class: ['tpw-input', 'tph-code'], autocomplete: 'off', spellcheck: false,
    placeholder: 'XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX', 'aria-label': TEXTS.codeLabel,
  });
  input.setAttribute('autocapitalize', 'characters');
  input.setAttribute('autocorrect', 'off');
  input.setAttribute('spellcheck', 'false');
  const counter = h('span', { class: 'tph-count', 'aria-live': 'polite' }, codeCountText(''));
  const show = h('button', { type: 'button', class: ['wb-btn', 'secondary', 'small'], 'aria-pressed': 'false' }, TEXTS.show);
  show.addEventListener('click', () => {
    const shown = input.type === 'text';
    input.type = shown ? 'password' : 'text';
    show.textContent = shown ? TEXTS.show : TEXTS.hide;
    show.setAttribute('aria-pressed', String(!shown));
    input.focus();
  });
  input.addEventListener('input', () => { counter.textContent = codeCountText(input.value); });
  input.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); onEnter(); } });
  return {
    el: h('div', { class: 'tph-field' }, input, show, counter),
    input,
    value: () => input.value,
    clear: () => { input.value = ''; input.type = 'password'; show.textContent = TEXTS.show; counter.textContent = codeCountText(''); },
  };
}

/**
 * The PC's code (C1 step 5): "Your sync code: ABCD EFGH …", the hint, the safe line (getSafe() →
 * text, read every 5 s while shown), [Copy] [Done]. The code leaves the page on Done.
 */
export function showPcCode(wb, { code, getSafe = null } = {}) {
  let timer = 0;
  const m = modal(wb, { onClose: () => clearTimeout(timer) });
  const safe = h('p', { class: 'tpw-note tph-safe' });
  const refresh = async () => {
    if (m.closed || typeof getSafe !== 'function') return;
    try { safe.textContent = (await getSafe()) || ''; } catch { /* keep the last line */ }
    if (!m.closed) timer = setTimeout(refresh, 5000);
  };
  const groups = codeGroups(code);
  setChildren(m.body,
    h('h3', { class: 'tph-title' }, TEXTS.cardTitle),
    h('p', null, TEXTS.codeLead),
    h('div', { class: 'tpw-code-big tph-code-big', 'aria-label': TEXTS.codeLabel }, groups),
    h('p', null, TEXTS.codeHint),
    safe);
  const copyBtn = btn(TEXTS.copy, { small: false, onClick: () => { copyText(groups).then(() => wb.notify('The sync code was copied.', { severity: 'info', timeout: 3000 }), () => {}); } });
  setChildren(m.foot, btn(TEXTS.done, { primary: true, small: false, onClick: () => m.close() }), copyBtn);
  refresh();
  return m;
}

/**
 * Set up on the PC (C1 steps 1-5): the consent line, the decision, the key, on, then the code dialog.
 * deps: createSetup's ({call, syncKey, hasRelay, …}); getSafe() → the safe line.
 */
export async function runPcSetup({ wb, deps, getSafe = null }) {
  const setup = createSetup({ ...deps, ask: handoffAsk(wb) });
  const r = await setup.pcSetup();
  if (r.cancelled) return r;
  if (!r.ok) { wb.notify(r.text, { severity: 'warning' }); return r; }
  if (r.code) showPcCode(wb, { code: r.code, getSafe });
  return r;
}

/**
 * The Mac's setup dialog (C1 showMacSetup) for the saved PC `pc` {id, name, machineId}. deps:
 * createSetup's; here = this computer's label; onCopyOnly(): "Copy its projects only" (a PC on 2.3);
 * onDone(): after the setup (the page reloads its state).
 */
export function showMacSetup({ wb, deps, pc, here = 'This Mac', onCopyOnly = null, onDone = null }) {
  let poll = 0;
  let busy = false;
  const status = h('p', { class: 'tpw-result', 'aria-live': 'polite', hidden: true });
  const say = (tone, text) => {
    status.className = ['tpw-result', tone ? `tone-${tone}` : ''].filter(Boolean).join(' ');
    status.textContent = text || '';
    status.hidden = !text;
  };
  const field = codeField(() => go('on'));
  const m = modal(wb, { onClose: () => { clearTimeout(poll); field.clear(); if (onDone) onDone(); } });
  const setup = createSetup({
    ...deps,
    here,
    ask: handoffAsk(wb),
    step: (s, data) => { if (!m.closed) say(s === 'done' ? 'ok' : '', setupStepText(s, { pc: pc.name, here, ...data })); },
  });
  const bOn = btn(TEXTS.turnOn, { primary: true, small: false, onClick: () => go('on') });
  const bFiles = btn(TEXTS.filesOnly, { small: false, onClick: () => go('files') });
  const bCancel = btn(TEXTS.cancel, { small: false, onClick: () => m.close() });
  const extra = h('div', { class: 'tph-extra' });
  setChildren(m.body,
    h('h3', { class: 'tph-title' }, TEXTS.cardTitle),
    h('p', null, setupStepText('lead', { pc: pc.name, here })),
    field.el,
    note(TEXTS.consent),
    status, extra);
  setChildren(m.foot, bOn, bFiles, bCancel);
  const setBusy = (b) => { busy = b; bOn.disabled = b; bFiles.disabled = b; field.input.disabled = b; };
  const copyOnly = () => setChildren(extra, onCopyOnly
    ? h('div', { class: 'tpw-actions' }, btn(TEXTS.copyProjectsOnly, { onClick: () => { m.close(); onCopyOnly(); } }))
    : null);

  setBusy(true);
  Promise.resolve().then(() => setup.macStart(pc)).then((r) => {
    if (m.closed) return;
    setBusy(false);
    if (!r.ok) {
      say('err', r.text);
      if (r.old) copyOnly();
      if (r.error === 'offline' || r.old) setBusy(true);
      return;
    }
    if (r.state === 'prompted') say('', r.text);
    field.input.focus();
  }, (err) => { if (!m.closed) { setBusy(false); say('err', errText(err)); } });

  async function go(choice) {
    if (busy || m.closed) return;
    setBusy(true);
    setChildren(extra);
    try {
      const r = await setup.macFinish(pc, { code: field.value(), choice });
      if (m.closed) return;
      if (r.cancelled) { say('', ''); setBusy(false); return; }
      if (!r.ok) {
        say('err', r.text);
        if (r.old) copyOnly();
        setBusy(false);
        if (r.error === 'length' || r.error === 'typo' || r.error === 'kid') field.input.focus();
        return;
      }
      field.clear();
      if (r.note) setChildren(extra, note(r.note, 'tone-warn'));
      setChildren(m.foot, btn(TEXTS.done, { primary: true, small: false, onClick: () => m.close() }));
      const tick = async () => {
        if (m.closed) return;
        let p = null;
        try { p = await setup.progress(pc); } catch { p = null; }
        if (m.closed) return;
        if (p) say('ok', p.text);
        if (!p || !p.finished) poll = setTimeout(tick, 3000);
      };
      tick();
    } catch (err) {
      if (!m.closed) { say('err', errText(err)); setBusy(false); }
    }
  }
  return m;
}

/* ------------------------------------------------------------------ banner */

/**
 * The banner (handoff.js bannerState): the PC's "Continue your work … [Set up] [Not now]", or the Mac's
 * lines "Your work on WINDOWS-PC is not kept on this Mac yet [Set up]". onSetup(pc|null), onSnooze().
 */
export function bannerNode(state, { onSetup, onSnooze } = {}) {
  if (!state || !state.kind || !state.lines.length) return null;
  ensureHandoffCss();
  if (state.kind === 'pc') {
    return h('div', { class: 'tph-banner', role: 'note' },
      ci('cloud-upload'),
      h('span', { class: 'tph-banner-text' }, state.lines[0]),
      h('span', { class: 'tph-banner-actions' },
        btn(TEXTS.setUp, { primary: true, onClick: () => onSetup && onSetup(null) }),
        btn(TEXTS.notNow, { onClick: () => onSnooze && onSnooze() })));
  }
  return h('div', { class: 'tph-banner', role: 'note' },
    ci('cloud-download'),
    h('div', { class: 'tph-banner-lines' }, state.lines.map((line, i) => h('div', { class: 'tph-banner-line' },
      h('span', { class: 'tph-banner-text' }, line),
      i < 2 && state.pcs[i] ? btn(TEXTS.setUp, { primary: true, onClick: () => onSetup && onSetup(state.pcs[i]) }) : null))));
}

/** The strip above the editors of a window (the banner outside Welcome): set(node|null). */
export function createStrip(wb) {
  const el = h('div', { class: 'tph-strip', hidden: true });
  const part = wb && wb.editorPart;
  if (part && part.parentElement) part.parentElement.insertBefore(el, part);
  return {
    set(node) { setChildren(el, node || null); el.hidden = !node; },
    dispose() { el.remove(); },
  };
}

/* ------------------------------------------------------------------ the card */

/**
 * Welcome › "Keep working when a computer is off" (this computer's windows, engine with `handoff`).
 * o: {get (sync.handoff.get) | null, error, busy, now, asked (config dirs asked before),
 *     onSetup(), onTurnOff(), onSpeed(key, kibps), onLaunch(cfgName, cmd), onAsked(cfgName)}
 */
export function handoffCard(o = {}) {
  ensureHandoffCss();
  const g = o.get;
  const now = o.now || Date.now();
  const nodes = [h('h2', null, TEXTS.cardTitle)];
  if (!g || typeof g !== 'object') {
    nodes.push(note(o.error ? `Could not read it: ${o.error}` : 'Checking…'));
    return h('section', { class: ['tpw-card', 'tph-card'] }, nodes);
  }
  const state = cardStateText(g);
  if (!state) {
    nodes.push(note(TEXTS.consent));
    nodes.push(h('div', { class: 'tpw-actions' }, btn(TEXTS.setUp, { primary: true, small: false, disabled: !!o.busy, onClick: () => o.onSetup && o.onSetup() })));
  } else {
    nodes.push(row('check', 'ok', state));
    const safe = safeText(g.publish, g.speed, now);
    nodes.push(row(/^Still/.test(safe) ? 'sync' : 'cloud', /^Still/.test(safe) ? 'warn' : null, safe));
    const seed = seedingText(g.publish);
    if (seed) nodes.push(note(seed));
    const slow = speedText(g.speed);
    if (slow) nodes.push(note(slow));
    const sp = g.speed && typeof g.speed === 'object' ? g.speed : {};
    nodes.push(speedRow(TEXTS.uploadLimit, sp.kibps, (v) => o.onSpeed && o.onSpeed('kibps', v), o.busy));
    nodes.push(speedRow(TEXTS.downloadLimit, sp.dlKibps, (v) => o.onSpeed && o.onSpeed('dlKibps', v), o.busy));
    nodes.push(h('div', { class: 'tpw-actions' }, btn(TEXTS.turnOff, { small: false, disabled: !!o.busy, onClick: () => o.onTurnOff && o.onTurnOff() })));
  }
  for (const t of [usageText(g.server), relayText(g.relay), overCapText(g.publish)]) if (t) nodes.push(row('info', null, t));
  nodes.push(note(TEXTS.noGit));
  if (state) for (const cfg of claudeAsks(g, o.asked || [])) nodes.push(launchRow(cfg, o));
  return h('section', { class: ['tpw-card', 'tph-card'] }, nodes);
}

function speedRow(label, value, onSet, busy) {
  const input = h('input', { type: 'number', class: ['tpw-input', 'tph-speed'], min: '16', max: '10240', step: '1', value: String(Number(value) || ''), disabled: !!busy, 'aria-label': label });
  const err = h('span', { class: 'tph-speed-err tone-warn', hidden: true }, TEXTS.badSpeed);
  input.addEventListener('change', () => {
    const v = speedValue(input.value);
    err.hidden = v != null;
    if (v == null) { input.value = String(Number(value) || ''); return; }
    if (v !== Number(value)) onSet(v);
  });
  return h('label', { class: 'tph-speed-row' }, h('span', null, label), input, h('span', null, TEXTS.kbs), err);
}

function launchRow(cfg, o) {
  const input = h('input', { type: 'text', class: ['tpw-input', 'tph-launch'], placeholder: 'claude', autocomplete: 'off', spellcheck: false, 'aria-label': claudeQuestionText(cfg) });
  const err = h('span', { class: 'tph-speed-err tone-warn', hidden: true }, TEXTS.badLaunch);
  const save = () => {
    const v = launchValue(input.value);
    err.hidden = v != null;
    if (v == null) return;
    if (v) { if (o.onLaunch) o.onLaunch(cfg, v); } else if (o.onAsked) o.onAsked(cfg);
  };
  input.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); save(); } });
  return h('div', { class: 'tph-launch-row' },
    h('p', null, claudeQuestionText(cfg)),
    h('div', { class: 'tph-speed-row' }, input, h('span', { class: 'tpw-note' }, TEXTS.emptyIsClaude), btn(TEXTS.save, { onClick: save }), err));
}

/* ------------------------------------------------------------------ problems */

/**
 * "Sync problems" (one list, D11) → section | null. peers: sync.handoff.get peers (the name in [Follow
 * <PC>]); pcName: the only peer's name. onAction(problem, action), onCopyAll().
 */
export function problemsCard({ problems, pcName = '', peers = [], onAction, onCopyAll, busy = false } = {}) {
  const { rows, copyAll } = problemRows(problems, { pcName, peers });
  if (!rows.length) return null;
  ensureHandoffCss();
  const items = [];
  let allShown = false;
  for (const r of rows) {
    if (copyAll && !allShown && r.problem.kind === 'notcopied') {
      allShown = true;
      items.push(h('li', { class: 'tph-row tph-row-all' }, btn(TEXTS.copyAll, { disabled: busy, onClick: () => onCopyAll && onCopyAll() })));
    }
    items.push(h('li', { class: 'tph-row' },
      ci(r.problem.kind === 'notcopied' ? 'cloud-download' : 'warning'),
      h('span', { class: 'tph-row-text' }, r.text),
      r.actions.length ? h('span', { class: 'tph-row-actions' }, r.actions.map((a) => btn(a.label, { disabled: busy, onClick: () => onAction && onAction(r.problem, a.action) }))) : null));
  }
  return h('section', { class: ['tpw-card', 'tph-problems'] }, h('h2', null, TEXTS.problemsTitle), h('ul', { class: 'tph-list' }, items));
}

/* ------------------------------------------------------------------ while you were away */

/**
 * "While you were away" (D8) → section | null. o: {away (sync.handoff.away), here (this computer's
 * name), now, busy, onTakeBack(sid), onTakeAll([sid]), onOpen(), onDismiss()}.
 */
export function awayCard(o = {}) {
  const a = awayText(o.away, { here: o.here, now: o.now || Date.now() });
  if (a.empty) return null;
  ensureHandoffCss();
  const items = a.rows.map((r) => h('li', { class: 'tph-row' },
    ci(r.action === 'takeBack' ? 'terminal' : 'sync'),
    h('span', { class: 'tph-row-text' }, r.text),
    r.action === 'takeBack' ? btn(TEXTS.takeBack, { disabled: !!o.busy, onClick: () => o.onTakeBack && o.onTakeBack(r.sid) }) : null));
  if (a.needs) {
    items.push(h('li', { class: 'tph-row' }, ci('warning'), h('span', { class: 'tph-row-text' }, a.needsText),
      btn(TEXTS.open, { onClick: () => o.onOpen && o.onOpen() })));
  }
  return h('section', { class: ['tpw-card', 'tph-away'] },
    h('h2', null, a.title),
    h('ul', { class: 'tph-list' }, items),
    h('div', { class: 'tpw-actions' },
      a.takeBack.length ? btn(TEXTS.takeBackAll, { disabled: !!o.busy, onClick: () => o.onTakeAll && o.onTakeAll(a.takeBack) }) : null,
      btn(TEXTS.dismiss, { disabled: !!o.busy, onClick: () => o.onDismiss && o.onDismiss() })));
}
