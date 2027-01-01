// The picture viewer of both editors (wb/editor-monaco.js, editor.js): one picture, or two side by side
// (before and after). It shows what a picture of images.js (createPicture) says it is: loading, ready, too
// large to download without asking, missing, an error.
//
// Zoom: 'fit' (the whole picture, never enlarged) or a number (1 = one picture pixel for one CSS pixel).
//   mouse     click = in, Alt / Ctrl / Cmd + click = out, Ctrl + wheel, drag = move
//   touch     pinch, drag = move, double tap = in and back to fit
//   keyboard  + and -, 0 = fit
// Two pictures zoom and scroll together.

import { h, setChildren, fmtBytes, clamp, iconBtn } from './ui.js';
import { typeName } from './images.js';

const LEVELS = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1, 1.5, 2, 3, 5, 7, 10, 15, 20];
const MAX_ZOOM = LEVELS[LEVELS.length - 1];
const PIXELS_FROM = 3; // from here on single pixels are meant to be seen
const NARROW_PX = 560; // two pictures go below each other
const PAD_PX = 12; // .img-pad in styles.css
const DRAG_PX = 4;
const TAP_MS = 320;
const TAP_PX = 30;

/** The scale at which a w × h picture fits into W × H, never above 1. */
export function fitScale(w, h_, W, H) {
  if (!(w > 0 && h_ > 0 && W > 0 && H > 0)) return 1;
  return Math.min(1, W / w, H / h_);
}
/** The next zoom level above (dir 1) or below (dir -1) a scale. */
export function zoomStep(scale, dir) {
  if (dir > 0) return LEVELS.find((z) => z > scale * 1.001) || Math.max(scale, MAX_ZOOM);
  return [...LEVELS].reverse().find((z) => z < scale * 0.999) || Math.min(scale, LEVELS[0]);
}
/** '1200 × 800 · 1.2 MB · PNG' */
export const pictureInfo = (pic) => `${pic.width} × ${pic.height} · ${fmtBytes(pic.size)} · ${typeName(pic.type)}`;

/** createImageView() → {el, show(panes, opts), update(), state(), clear(), focus(), dispose()} */
export function createImageView() {
  let panes = [];
  let zoom = 'fit';

  const row = h('div', { class: 'img-panes' });
  const info = h('span', { class: 'img-info' });
  const own = h('span', { class: 'img-own' }); // the editor's buttons (Open as Text)
  const percent = h('button', { type: 'button', class: 'img-btn img-percent', title: 'Actual size (100%)', onClick: () => zoomTo(1) });
  const fitBtn = h('button', { type: 'button', class: 'img-btn', title: 'Fit (0)', onClick: () => zoomTo('fit') }, 'Fit');
  const tools = h('span', { class: 'img-tools' },
    iconBtn('minus', 'Zoom out (-)', () => step(-1), { cls: 'img-btn', size: 16 }), percent,
    iconBtn('plus', 'Zoom in (+)', () => step(1), { cls: 'img-btn', size: 16 }), fitBtn);
  const bar = h('div', { class: 'img-bar' }, info, own, tools);
  const el = h('div', { class: 'img-view' }, row, bar);

  el.addEventListener('keydown', (e) => {
    if (e.ctrlKey || e.metaKey || e.altKey || !drawn().length) return;
    if (e.key === '+' || e.key === '=') step(1);
    else if (e.key === '-' || e.key === '_') step(-1);
    else if (e.key === '0') zoomTo('fit');
    else return;
    e.preventDefault();
    e.stopPropagation();
  });
  const sizes = typeof ResizeObserver === 'function' ? new ResizeObserver(() => {
    el.classList.toggle('narrow', el.clientWidth > 0 && el.clientWidth < NARROW_PX);
    applyAll();
  }) : null;
  if (sizes) sizes.observe(el);

  /* ----------------------------------------------------------------------- zoom */

  const drawn = () => panes.filter((p) => p.pic);
  function scaleOf(pane) {
    if (zoom !== 'fit') return zoom;
    const r = pane.stage.getBoundingClientRect(); // with its scroll bars: a picture that fits has none
    return fitScale(pane.pic.width, pane.pic.height, Math.floor(r.width) - 2 * PAD_PX, Math.floor(r.height) - 2 * PAD_PX);
  }
  function apply(pane) {
    const scale = scaleOf(pane);
    const { img, width, height } = pane.pic;
    img.style.width = `${Math.max(1, width * scale)}px`;
    img.style.height = `${Math.max(1, height * scale)}px`;
    img.classList.toggle('pixels', scale >= PIXELS_FROM);
  }
  function applyAll() {
    const list = drawn();
    for (const pane of list) apply(pane);
    tools.hidden = !list.length;
    if (list.length) percent.textContent = `${Math.round(scaleOf(list[0]) * 100)}%`;
    fitBtn.classList.toggle('on', zoom === 'fit');
  }
  /** Zoom; the point of `pane` at (x, y) on the screen stays where it is (default: the middle). */
  function zoomTo(next, pane = null, x = 0, y = 0) {
    const list = drawn();
    if (!list.length) return;
    const keep = list.map((p) => {
      const s = p.stage.getBoundingClientRect();
      const r = p.pic.img.getBoundingClientRect();
      const from = pane ? pane.stage.getBoundingClientRect() : null;
      const px = s.left + (from ? x - from.left : s.width / 2);
      const py = s.top + (from ? y - from.top : s.height / 2);
      return { p, px, py, fx: clamp((px - r.left) / (r.width || 1), 0, 1), fy: clamp((py - r.top) / (r.height || 1), 0, 1) };
    });
    zoom = next === 'fit' ? 'fit' : clamp(next, Math.min(LEVELS[0], scaleOf(list[0])), MAX_ZOOM);
    applyAll();
    for (const { p, px, py, fx, fy } of keep) {
      const r = p.pic.img.getBoundingClientRect();
      scrollTo(p, p.stage.scrollLeft + r.left + fx * r.width - px, p.stage.scrollTop + r.top + fy * r.height - py);
    }
  }
  function step(dir, pane, x, y) {
    const list = drawn();
    if (list.length) zoomTo(zoomStep(scaleOf(pane || list[0]), dir), pane, x, y);
  }

  /* ----------------------------------------------------------------------- scrolling together */

  function scrollTo(pane, left, top) {
    pane.stage.scrollLeft = left;
    pane.stage.scrollTop = top;
    pane.set = [pane.stage.scrollLeft, pane.stage.scrollTop]; // its scroll event is not the user's
  }
  function scrolled(pane) {
    const s = pane.stage;
    if (pane.set && Math.abs(pane.set[0] - s.scrollLeft) < 1 && Math.abs(pane.set[1] - s.scrollTop) < 1) return;
    pane.set = null;
    for (const other of drawn()) {
      if (other === pane) continue;
      const o = other.stage;
      const part = (pos, max, otherMax) => (max > 0 ? (pos / max) * otherMax : 0);
      scrollTo(other, part(s.scrollLeft, s.scrollWidth - s.clientWidth, o.scrollWidth - o.clientWidth),
        part(s.scrollTop, s.scrollHeight - s.clientHeight, o.scrollHeight - o.clientHeight));
    }
  }

  /* ----------------------------------------------------------------------- pointer */

  function wire(pane) {
    const { stage } = pane;
    const points = new Map(); // pointerId → [x, y]
    let moved = false;
    let touch = false;
    let start = null; // where the first pointer went down
    let pinch = null; // {dist, scale}
    let tap = null; // the last tap: [time, x, y]
    const pair = () => {
      const [a, b] = [...points.values()];
      return { dist: Math.hypot(a[0] - b[0], a[1] - b[1]) || 1, x: (a[0] + b[0]) / 2, y: (a[1] + b[1]) / 2 };
    };
    stage.addEventListener('scroll', () => scrolled(pane), { passive: true });
    stage.addEventListener('wheel', (e) => {
      if (!(e.ctrlKey || e.metaKey) || !pane.pic) return;
      e.preventDefault(); // else the whole page zooms
      const d = e.deltaMode === 1 ? e.deltaY * 33 : e.deltaY;
      // A touchpad pinch sends many small steps, a mouse wheel few large ones.
      zoomTo(scaleOf(pane) * Math.exp(-d * (Math.abs(d) < 50 ? 0.01 : 0.002)), pane, e.clientX, e.clientY);
    }, { passive: false });
    stage.addEventListener('pointerdown', (e) => {
      if (e.button !== 0 || !pane.pic) return;
      const r = stage.getBoundingClientRect();
      if (e.clientX - r.left >= stage.clientWidth || e.clientY - r.top >= stage.clientHeight) return; // a scroll bar
      touch = e.pointerType === 'touch';
      points.set(e.pointerId, [e.clientX, e.clientY]);
      try { stage.setPointerCapture(e.pointerId); } catch { /* gone already */ }
      if (points.size === 1) { moved = false; start = [e.clientX, e.clientY]; }
      pinch = points.size === 2 ? { dist: pair().dist, scale: scaleOf(pane) } : null;
      if (pinch) moved = true;
    });
    stage.addEventListener('pointermove', (e) => {
      const last = points.get(e.pointerId);
      if (!last || !pane.pic) return;
      const before = pinch ? pair() : null;
      points.set(e.pointerId, [e.clientX, e.clientY]);
      if (pinch) {
        const now = pair();
        stage.scrollLeft -= now.x - before.x;
        stage.scrollTop -= now.y - before.y;
        zoomTo(pinch.scale * (now.dist / pinch.dist), pane, now.x, now.y);
        return;
      }
      if (points.size !== 1) return;
      if (!moved && Math.hypot(e.clientX - start[0], e.clientY - start[1]) < DRAG_PX) { points.set(e.pointerId, last); return; }
      moved = true;
      stage.classList.add('moving');
      stage.scrollLeft -= e.clientX - last[0];
      stage.scrollTop -= e.clientY - last[1];
    });
    const up = (e) => {
      if (!points.delete(e.pointerId)) return;
      pinch = null;
      if (!points.size) stage.classList.remove('moving');
    };
    stage.addEventListener('pointerup', up);
    stage.addEventListener('pointercancel', up);
    stage.addEventListener('click', (e) => {
      if (!pane.pic || moved) return;
      if (!touch) { step(e.altKey || e.ctrlKey || e.metaKey ? -1 : 1, pane, e.clientX, e.clientY); return; }
      const now = Date.now();
      if (tap && now - tap[0] < TAP_MS && Math.hypot(e.clientX - tap[1], e.clientY - tap[2]) < TAP_PX) {
        tap = null;
        zoomTo(zoom === 'fit' ? Math.max(1, scaleOf(pane) * 2.5) : 'fit', pane, e.clientX, e.clientY);
      } else tap = [now, e.clientX, e.clientY];
    });
    // Safari's touchpad pinch on a Mac (on iOS the two pointers above do it).
    let from = 1;
    stage.addEventListener('gesturestart', (e) => { e.preventDefault(); if (pane.pic) from = scaleOf(pane); });
    stage.addEventListener('gesturechange', (e) => {
      e.preventDefault();
      if (pane.pic && !points.size) zoomTo(from * e.scale, pane, e.clientX, e.clientY);
    });
  }

  /* ----------------------------------------------------------------------- content */

  function message(pane, text, button, run) {
    setChildren(pane.pad, h('div', { class: ['img-msg', pane.picture.state === 'loading' && 'wait'], role: 'status' }, h('div', text),
      button ? h('button', { type: 'button', class: 'img-btn img-do', onClick: run }, button) : null));
  }
  function draw(pane) {
    const p = pane.picture;
    if (p.state === 'ready' && pane.pic === p.pic) return;
    pane.pic = p.state === 'ready' ? p.pic : null;
    pane.stage.classList.toggle('has-pic', !!pane.pic);
    if (pane.info) pane.info.textContent = pane.pic ? pictureInfo(pane.pic) : '';
    if (pane.pic) {
      const { img } = pane.pic;
      img.className = 'img-pic';
      img.alt = pane.label || 'Picture';
      img.draggable = false;
      setChildren(pane.pad, img);
      return;
    }
    const again = () => p.load();
    if (p.state === 'ask') message(pane, `This picture is ${fmtBytes(p.size, 0)}.`, 'Show picture', () => p.load({ big: true }));
    else if (p.state === 'missing') {
      if (pane.missing) message(pane, pane.missing);
      else message(pane, 'The picture was not found.', 'Try Again', again);
    } else if (p.state === 'old') message(pane, 'Update TermPocket on the PC to see pictures here.', 'Try Again', again);
    else if (p.state === 'error') message(pane, p.error, 'Try Again', again);
    else message(pane, p.size > 0 ? `Loading picture… ${Math.floor((p.done / p.size) * 100)}%` : 'Loading picture…');
  }
  /** A picture changed: draw what it is now (the zoom and the place stay). */
  function update() {
    const at = panes.map((p) => [p.stage.scrollLeft, p.stage.scrollTop]);
    for (const pane of panes) draw(pane);
    applyAll();
    panes.forEach((p, i) => { if (p.pic) scrollTo(p, at[i][0], at[i][1]); });
    info.textContent = panes.length === 1 && panes[0].pic ? pictureInfo(panes[0].pic) : '';
  }

  /**
   * Show pictures: [{picture, label?, missing?}] (missing: the text when there is none on this side).
   * state: what state() gave when they were shown before. actions: [{label, run}] buttons in the bar.
   */
  function show(list, { state = null, actions = [] } = {}) {
    clear();
    panes = list.map(({ picture, label = '', missing = '' }) => {
      const pad = h('div', { class: 'img-pad' });
      const stage = h('div', { class: 'img-stage', tabIndex: 0, 'aria-label': label || 'Picture' }, pad);
      const inf = label ? h('span', { class: 'img-pane-info' }) : null;
      const pane = { picture, label, missing, pad, stage, info: inf, pic: null, set: null };
      wire(pane);
      row.append(h('div', { class: 'img-pane' }, label ? h('div', { class: 'img-pane-head' }, h('span', label), inf) : null, stage));
      return pane;
    });
    setChildren(own, actions.map((a) => h('button', { type: 'button', class: 'img-btn', onClick: a.run }, a.label)));
    zoom = state && state.zoom ? state.zoom : 'fit';
    update();
    if (state && drawn().length) scrollTo(panes[0], state.left, state.top);
  }
  function clear() {
    panes = [];
    setChildren(row);
  }
  return {
    el,
    show,
    update,
    clear,
    /** Zoom and place, for show() later. */
    state: () => (panes.length ? { zoom, left: panes[0].stage.scrollLeft, top: panes[0].stage.scrollTop } : null),
    focus() { if (panes.length) panes[0].stage.focus({ preventScroll: true }); },
    dispose() { clear(); if (sizes) sizes.disconnect(); },
  };
}
