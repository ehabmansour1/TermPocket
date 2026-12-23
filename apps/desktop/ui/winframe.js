// TermPocket desktop app — the editor window's frame: one title row like VS Code's.
//
// The Rust side (wins.rs) says in __TP_BOOT__.titleBar how the window is framed:
//   'custom'  (Windows) no native frame: minimize / maximize (restore) / close are drawn at the right
//             end of the workbench's title bar (web/js/wb/shell.js .wb-titlebar), and that bar is the
//             drag region (double-click maximizes / restores; Tauri's drag script);
//   'overlay' (macOS) the native title bar is transparent: the traffic lights sit at the left of the
//             workbench's title bar, which leaves room for them and is the drag region;
//   'native'  (anything else) the native title bar stays: nothing to do here.
// Before the workbench is built (and on the fatal screen) a plain bar with the same controls stands
// in, so the window can always be moved and closed. Close is the window's own close (the hot-exit
// close-requested handler in workbench.js runs, as with the native button).

const SVG_NS = 'http://www.w3.org/2000/svg';
// 10×10 glyphs (Segoe MDL2-like), stroked with currentColor.
const GLYPHS = {
  minimize: 'M0 5.5h10',
  maximize: 'M0.5 0.5h9v9h-9z',
  restore: 'M2.5 2.5h7v7h-7z M2.5 2.5v-2h7.5v7.5h-1.5',
  close: 'M0.5 0.5l9 9 M9.5 0.5l-9 9',
};

function glyph(name) {
  const svg = document.createElementNS(SVG_NS, 'svg');
  svg.setAttribute('width', '10');
  svg.setAttribute('height', '10');
  svg.setAttribute('viewBox', '0 0 10 10');
  svg.setAttribute('aria-hidden', 'true');
  const path = document.createElementNS(SVG_NS, 'path');
  path.setAttribute('d', GLYPHS[name]);
  svg.append(path);
  return svg;
}

function button(cls, label, name, onClick) {
  const b = document.createElement('button');
  b.type = 'button';
  b.className = `tpd-wc ${cls}`;
  b.title = label;
  b.setAttribute('aria-label', label);
  b.append(glyph(name));
  // The workbench must not take this click as a focus change of its own.
  b.addEventListener('mousedown', (e) => { if (e.button === 0) e.preventDefault(); });
  b.addEventListener('click', onClick);
  return b;
}

/**
 * Installs the window frame for this editor window. `root` is the element the workbench is built
 * into (#wb); `getWindow()` returns Tauri's current window (or null).
 */
export function installWindowFrame({ root, getWindow, titleBar }) {
  const kind = titleBar === 'custom' || titleBar === 'overlay' ? titleBar : 'native';
  if (kind === 'native' || !root) return;
  const html = document.documentElement;
  html.classList.add(`tpd-frame-${kind}`);
  const report = (what) => (err) => console.warn(`[termpocket] window ${what} failed:`, (err && err.message) || err);
  const call = (what, fn) => {
    const w = getWindow();
    if (!w || typeof w[fn] !== 'function') return;
    Promise.resolve().then(() => w[fn]()).catch(report(what));
  };

  // Window controls (Windows): minimize, maximize / restore, close.
  let controls = null;
  let maxBtn = null;
  if (kind === 'custom') {
    maxBtn = button('tpd-wc-max', 'Maximize', 'maximize', () => call('maximize', 'toggleMaximize'));
    controls = document.createElement('div');
    controls.className = 'tpd-winctl';
    controls.setAttribute('role', 'group');
    controls.setAttribute('aria-label', 'Window');
    controls.append(
      button('tpd-wc-min', 'Minimize', 'minimize', () => call('minimize', 'minimize')),
      maxBtn,
      button('tpd-wc-close', 'Close', 'close', () => call('close', 'close')),
    );
  }

  // The stand-in bar while there is no workbench title bar.
  const barTitle = document.createElement('span');
  barTitle.className = 'tpd-framebar-title';
  barTitle.setAttribute('data-tauri-drag-region', '');
  const bar = document.createElement('div');
  bar.className = 'tpd-framebar';
  bar.setAttribute('data-tauri-drag-region', 'deep');
  bar.append(barTitle);
  document.body.prepend(bar);

  const syncTitle = () => { barTitle.textContent = document.title || 'TermPocket'; };
  const titleEl = document.querySelector('title');
  if (titleEl && typeof MutationObserver === 'function') {
    new MutationObserver(syncTitle).observe(titleEl, { childList: true, characterData: true, subtree: true });
  }
  syncTitle();

  // Put the controls into the workbench's title bar when there is one, else into the stand-in bar.
  const place = () => {
    const tb = root.querySelector('.wb-titlebar');
    html.classList.toggle('tpd-framebar-on', !tb);
    if (tb) {
      // Buttons, the menu bar items and the command center stay clickable (Tauri's drag script
      // skips them); every empty part of the row drags the window.
      if (tb.getAttribute('data-tauri-drag-region') !== 'deep') tb.setAttribute('data-tauri-drag-region', 'deep');
      const right = tb.querySelector('.wb-tb-right') || tb;
      if (controls && controls.parentElement !== right) right.append(controls);
    } else if (controls && controls.parentElement !== bar) {
      bar.append(controls);
    }
  };
  if (typeof MutationObserver === 'function') new MutationObserver(place).observe(root, { childList: true });
  place();

  // Maximize ↔ Restore (and, on macOS, no room for the traffic lights in full screen).
  let pending = false;
  const refresh = () => {
    if (pending) return;
    pending = true;
    requestAnimationFrame(async () => {
      pending = false;
      const w = getWindow();
      if (!w) return;
      try {
        if (maxBtn && typeof w.isMaximized === 'function') {
          const max = !!(await w.isMaximized());
          html.classList.toggle('tpd-maximized', max);
          const label = max ? 'Restore' : 'Maximize';
          if (maxBtn.title !== label) {
            maxBtn.title = label;
            maxBtn.setAttribute('aria-label', label);
            maxBtn.replaceChildren(glyph(max ? 'restore' : 'maximize'));
          }
        }
        if (kind === 'overlay' && typeof w.isFullscreen === 'function') {
          html.classList.toggle('tpd-fullscreen', !!(await w.isFullscreen()));
        }
      } catch (err) { report('state')(err); }
    });
  };
  const w = getWindow();
  if (w && typeof w.onResized === 'function') Promise.resolve(w.onResized(refresh)).catch(report('resize listener'));
  window.addEventListener('resize', refresh);
  refresh();
}
