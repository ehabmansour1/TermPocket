// The Server copy panel of the website (always-on step 3, C10): the one place where the sync code is
// typed in a browser. The code goes into a password field (no <form>, no name, nothing for a password
// manager to keep), is turned into this browser's key by vaultkey.js and is cleared on success and on
// close. It never leaves this browser.
//
//   showServerCopy({app, conn, keys, mode: 'setup'|'status'|'rekey'}) → {close()}
//     setup   type the code and set up this browser (needs a computer that is on: `conn`)
//     status  what this browser has (set up, revoked, rotated) and Forget
//     rekey   type the new code after the computers rotated the sync key
//
// Texts, the counter and the grouping come from vaultkey.js (pure, tested there).

import { h, btn, sheet, banner, confirmDialog, toast } from '../ui.js';
import { TEXTS, errorText, codeCounter, homeScreenHint, unsupportedReason } from './vaultkey.js';

let cssLinked = false;
function ensureCss() {
  if (cssLinked || typeof document === 'undefined') return;
  cssLinked = true;
  const href = new URL('./vaultkey.css', import.meta.url).href;
  if ([...document.querySelectorAll('link[rel="stylesheet"]')].some((l) => l.href === href)) return;
  document.head.append(h('link', { rel: 'stylesheet', href }));
}

/** The code field: password input, Show toggle, live grouping and the "17 of 28" counter. */
function codeField(onEnter) {
  const input = h('input', {
    class: 'input mono vk-code',
    type: 'password',
    autocomplete: 'off',
    inputMode: 'text',
    enterKeyHint: 'done',
    placeholder: 'XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX',
    'aria-label': TEXTS.label,
    'data-autofocus': true,
  });
  input.setAttribute('autocapitalize', 'characters');
  input.setAttribute('autocorrect', 'off');
  input.setAttribute('spellcheck', 'false');
  input.spellcheck = false;
  const counter = h('span', { class: 'vk-count', 'aria-live': 'polite' }, codeCounter('').text);
  const show = h('button', { type: 'button', class: 'btn sm ghost vk-show', 'aria-pressed': 'false' }, TEXTS.show);
  show.addEventListener('click', () => {
    const shown = input.type === 'text';
    input.type = shown ? 'password' : 'text';
    show.textContent = shown ? TEXTS.show : TEXTS.hide;
    show.setAttribute('aria-pressed', String(!shown));
    input.focus();
  });
  input.addEventListener('input', () => {
    const atEnd = input.selectionStart === input.value.length;
    const c = codeCounter(input.value);
    if (c.grouped !== input.value && atEnd) {
      input.value = c.grouped;
      try { input.setSelectionRange(input.value.length, input.value.length); } catch { /* not focused */ }
    }
    counter.textContent = c.text;
  });
  input.addEventListener('keydown', (ev) => {
    if (ev.key === 'Enter') {
      ev.preventDefault();
      onEnter();
    }
  });
  const el = h('div', { class: 'field' },
    h('div', { class: 'vk-row' }, h('label', { class: 'field-label' }, TEXTS.label), counter),
    h('div', { class: 'vk-row' }, input, show));
  return {
    el,
    input,
    get value() { return input.value; },
    clear() {
      input.value = '';
      input.type = 'password';
      show.textContent = TEXTS.show;
      counter.textContent = codeCounter('').text;
    },
  };
}

/**
 * Opens the panel. `keys` = vaultkey.js createVaultKeys(); `conn` = the website's connection to a
 * computer (app.conn when not given), needed to set up.
 */
export function showServerCopy({ app = null, conn = null, keys, mode = 'status' } = {}) {
  ensureCss();
  const c = conn || (app && app.conn) || null;
  let field = null;
  let busy = false;
  let view = mode === 'setup' || mode === 'rekey' ? mode : 'status';
  let note = null; // {text, tone}
  let off = null;
  const s = sheet({
    title: TEXTS.title,
    cls: 'vk-sheet',
    onClose: () => {
      if (field) field.clear();
      field = null;
      if (off) off();
    },
    content: () => h('div', { class: 'vk' }),
  });
  const root = s.body.querySelector('.vk') || s.body;

  const computerOn = () => !!(c && typeof c.request === 'function' && c.online !== false);

  function forgetButton() {
    return btn(TEXTS.forgetButton, {
      iconName: 'unlink',
      variant: 'danger',
      cls: 'vk-forget',
      onClick: async () => {
        if (busy) return;
        const n = await keys.pending();
        let ok = await confirmDialog({
          title: TEXTS.forgetTitle,
          message: n ? TEXTS.forgetPending(n) : undefined,
          confirmText: n ? TEXTS.forgetAnyway : TEXTS.forget,
          cancelText: TEXTS.cancel,
          danger: true,
          iconName: n ? 'alert' : 'unlink',
        });
        if (!ok) return;
        busy = true;
        try {
          try {
            // Forced only for the edits the dialog named; a newer one asks again.
            await keys.forget({ force: n > 0 && (await keys.pending()) <= n });
          } catch (err) {
            if (!err || err.code !== 'E_PENDING') throw err;
            ok = await confirmDialog({
              title: TEXTS.forgetTitle,
              message: TEXTS.forgetPending(err.data && err.data.n),
              confirmText: TEXTS.forgetAnyway,
              cancelText: TEXTS.cancel,
              danger: true,
              iconName: 'alert',
            });
            if (!ok) return;
            await keys.forget({ force: true });
          }
          view = 'forgotten';
          note = null;
        } catch (err) {
          note = { text: errorText(err), tone: 'err' };
        } finally {
          busy = false;
          render();
        }
      },
    });
  }

  function form(action) {
    const label = action === 'rekey' ? TEXTS.rekeyButton : TEXTS.button;
    const error = h('div', { class: 'field-error', hidden: true, role: 'alert' });
    const go = btn(label, { variant: 'primary', cls: 'block vk-go', onClick: () => submit() });
    const f = codeField(() => submit());
    field = f;
    async function submit() {
      if (busy) return;
      busy = true;
      error.hidden = true;
      go.disabled = true;
      const span = go.querySelector('span') || go;
      span.textContent = TEXTS.progress;
      try {
        const r = action === 'rekey' ? await keys.rekey(f.value) : await keys.enroll(c, f.value);
        f.clear();
        view = 'status';
        note = { text: TEXTS.done(r.kid), tone: 'info' };
        toast(TEXTS.done(r.kid), { type: 'ok' });
      } catch (err) {
        error.textContent = errorText(err);
        error.hidden = false;
        span.textContent = label;
        go.disabled = false;
        busy = false;
        return;
      }
      busy = false;
      render();
    }
    const parts = [
      h('div', { class: 'field-hint vk-help' }, TEXTS.help),
      f.el,
      error,
      go,
    ];
    if (action === 'setup' && !computerOn()) {
      go.disabled = true;
      parts.splice(1, 0, banner(TEXTS.needComputer, { tone: 'warn' }));
    }
    setTimeout(() => { try { f.input.focus(); } catch { /* closed */ } }, 60);
    return h('div', { class: 'form vk-form' }, parts);
  }

  async function render() {
    const st = await keys.state();
    if (s.closed) return;
    if (field) field.clear();
    field = null;
    const out = [h('p', { class: 'vk-lead' }, TEXTS.lead)];
    if (homeScreenHint()) out.push(banner(TEXTS.ios, { tone: 'warn' }));
    if (note) out.push(banner(note.text, { tone: note.tone }));
    if (view === 'forgotten') {
      out.push(banner(TEXTS.forgotten, { tone: 'info' }));
      out.push(btn('Close', { variant: 'ghost', cls: 'block', onClick: () => s.close() }));
    } else if (st.state === 'unsupported') {
      out.push(banner(TEXTS.unsupported(unsupportedReason(st.missing)), { tone: 'err' }));
    } else {
      let show = view;
      if (show === 'status') {
        if (st.state === 'ready') show = 'ready';
        else if (st.state === 'rotated') show = 'rekey';
        else if (st.state === 'revoked') show = 'revoked';
        else show = 'setup';
      }
      if (show === 'rekey' && st.state === 'none') show = 'setup';
      if (show === 'ready') {
        if (!note) out.push(banner(TEXTS.done(st.kid), { tone: 'info' }));
        out.push(forgetButton());
      } else if (show === 'rekey') {
        out.push(banner(TEXTS.rotated, { tone: 'warn' }));
        out.push(form('rekey'));
        out.push(forgetButton());
      } else if (show === 'revoked') {
        out.push(banner(TEXTS.revoked, { tone: 'err' }));
        out.push(form('setup'));
        out.push(forgetButton());
      } else {
        out.push(form('setup'));
        if (st.state !== 'none') out.push(forgetButton());
      }
    }
    root.replaceChildren(...out);
  }

  // Another tab or the server copy changed the state: show it, but never wipe a code being typed.
  off = keys.onChange(() => { if (!busy && !s.closed && !(field && field.value)) render(); });
  render();
  return { close: () => s.close() };
}
