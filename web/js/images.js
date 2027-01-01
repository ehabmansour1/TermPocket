// Pictures in the editors: which files are pictures, reading their bytes in parts (fs.blob / git.blob,
// PROTOCOL §10.8 and §10.9), and turning the bytes into something an <img> shows. The viewer is imageview.js.
//
// * The browser's own decoder is always asked first (WKWebView knows TIFF and HEIC itself). Only when it
//   fails are TIFF (utif2) and HEIC (libheif-js) decoded with web/vendor/images/, loaded on first use.
// * The decoders run in a worker (this same file), so terminals keep moving while a photo is decoded, and
//   ending the worker gives back all of its memory.
// * An SVG is only ever shown by an <img>: its scripts do not run and it loads nothing else.
//
// No imports and no DOM at load: the worker and the unit tests (agent/test/images.test.mjs) load this file.

const MB = 1024 * 1024;
/** Larger pictures are not shown. */
export const MAX_BYTES = 100 * MB;
/** Over the network, a larger picture is downloaded only when the user says so. */
export const ASK_BYTES = 8 * MB;
/** Decoding takes 4 bytes for each pixel (and the same again on the way to the screen). */
export const MAX_PIXELS = 100e6;
const CHUNK_LOCAL = MB;
/** Over the network: small parts, so the terminals on the same connection stay responsive. */
const CHUNK_REMOTE = 256 * 1024;
/** A damaged file must not keep a decoder running for ever. */
const DECODE_MS = 60000;
const WORKER_NAME = 'termpocket-images';

/* ------------------------------------------------------------------------- types */

const type = (mime, kind = 'native') => Object.freeze({ mime, kind });
const PNG = type('image/png');
const JPEG = type('image/jpeg');
const BMP = type('image/bmp');
const ICO = type('image/x-icon');
const GIF = type('image/gif');
const WEBP = type('image/webp');
const AVIF = type('image/avif');
const SVG = type('image/svg+xml', 'svg');
const TIFF = type('image/tiff', 'tiff');
const HEIC = type('image/heic', 'heic');
const BY_EXT = new Map(Object.entries({
  png: PNG, apng: PNG, jpg: JPEG, jpeg: JPEG, jpe: JPEG, jfif: JPEG, pjpeg: JPEG, pjp: JPEG, gif: GIF, webp: WEBP,
  bmp: BMP, dib: BMP, ico: ICO, cur: ICO, avif: AVIF, svg: SVG, tif: TIFF, tiff: TIFF, heic: HEIC, heif: HEIC, hif: HEIC,
}));
const NAMES = new Map([[PNG, 'PNG'], [JPEG, 'JPEG'], [BMP, 'BMP'], [ICO, 'ICO'], [GIF, 'GIF'], [WEBP, 'WebP'], [AVIF, 'AVIF'],
  [SVG, 'SVG'], [TIFF, 'TIFF'], [HEIC, 'HEIC']]);

/** The picture type of a file name → {mime, kind: 'native' | 'svg' | 'tiff' | 'heic'}, or null. */
export function imageTypeOf(path) {
  const name = String(path || '').split(/[\\/]/).pop();
  const dot = name.lastIndexOf('.');
  return (dot >= 0 && BY_EXT.get(name.slice(dot + 1).toLowerCase())) || null;
}

/** 'PNG', 'JPEG', … of a type. */
export const typeName = (t) => NAMES.get(t) || 'Picture';

const ascii = (b, from, to) => String.fromCharCode(...b.subarray(from, to));

/** The type the first bytes show (a photo.jpg can be a HEIC), or null when they say nothing. */
export function sniffType(b) {
  if (b.length < 4) return null;
  const four = ascii(b, 0, 4);
  if (four === '\x89PNG') return PNG;
  if (b[0] === 0xff && b[1] === 0xd8 && b[2] === 0xff) return JPEG;
  if (four === 'GIF8') return GIF;
  if (four === 'RIFF' && ascii(b, 8, 12) === 'WEBP') return WEBP;
  if (four === 'II*\0' || four === 'MM\0*') return TIFF;
  if (four === '\0\0\x01\0' || four === '\0\0\x02\0') return ICO;
  if (ascii(b, 4, 8) === 'ftyp') {
    // ISO media: the main brand, then the compatible ones (an AVIF may start with 'mif1' too).
    const end = Math.min(b.length, ((b[0] << 24) | (b[1] << 16) | (b[2] << 8) | b[3]) >>> 0, 256);
    const brands = ascii(b, 8, Math.max(12, end));
    if (/avi[fs]/.test(brands)) return AVIF;
    return /hei[cxms]|hev[cxms]|mif1|msf1/.test(brands) ? HEIC : null;
  }
  if (four.startsWith('BM')) return BMP;
  const utf8 = b[0] === 0xef && b[1] === 0xbb && b[2] === 0xbf ? 3 : 0;
  const head = ascii(b, utf8, Math.min(b.length, 4096)).trimStart();
  return /^(?:<\?xml|<!--|<!doctype svg|<svg)/i.test(head) && /<svg[\s>]/i.test(head) ? SVG : null;
}

/* ------------------------------------------------------------------------- errors */

/** An error about the picture itself (its message is shown as it is), not about the connection. */
function pictureError(message) {
  const err = new Error(message);
  err.picture = true;
  return err;
}
function stopIfAborted(signal) {
  if (!signal || !signal.aborted) return;
  const err = new Error('Cancelled');
  err.name = 'AbortError';
  throw err;
}
/** An older TermPocket on the PC: it has no fs.blob / git.blob. */
export const isOldPc = (err) => !!err && err.code === 'E_NOMETHOD' && /unknown method/i.test(err.message || '');
const isMissing = (err) => !!err && !err.picture && (err.code === 'E_NOTFOUND' || /not found|ENOENT|does not exist/i.test(err.message || ''));

const tooManyBytes = (size) => pictureError(`This picture is ${Math.round(size / MB)} MB. Pictures over 100 MB are not shown.`);
function checkPixels(width, height) {
  if (!(width > 0 && height > 0)) throw pictureError('This picture is damaged: it has no size.');
  if (width * height > MAX_PIXELS) {
    throw pictureError(`This picture is ${width} × ${height} pixels (${Math.round((width * height) / 1e6)} megapixels). Pictures over 100 megapixels are not shown.`);
  }
}

/* ------------------------------------------------------------------------- reading */

/** base64 → bytes. */
export function fromBase64(text) {
  if (typeof Uint8Array.fromBase64 === 'function') return Uint8Array.fromBase64(text);
  const s = atob(text);
  const out = new Uint8Array(s.length);
  for (let i = 0; i < s.length; i++) out[i] = s.charCodeAt(i);
  return out;
}

/**
 * Read a whole file, or its version at `ref`, one part after the other.
 * call(method, params) → Promise. A file that changes meanwhile is read again, at most twice.
 * → {bytes, size, mtime, exists} (exists: false when there is no such version).
 */
export async function readBlob(call, { path, ref = null, chunk = CHUNK_REMOTE, signal, onProgress } = {}) {
  const method = ref == null ? 'fs.blob' : 'git.blob';
  const at = ref == null ? { path } : { path, ref };
  for (let attempt = 0; attempt < 3; attempt++) {
    let bytes = null;
    let first = null;
    let offset = 0;
    for (;;) {
      stopIfAborted(signal);
      const r = await call(method, { ...at, offset, length: chunk });
      stopIfAborted(signal);
      if (!r || typeof r !== 'object') throw new Error('The PC sent no picture.');
      if (r.exists === false) return { bytes: new Uint8Array(0), size: 0, mtime: null, exists: false };
      if (!first) {
        first = { size: Number(r.size) || 0, mtime: r.mtime ?? null };
        if (first.size > MAX_BYTES) throw tooManyBytes(first.size);
        bytes = new Uint8Array(first.size);
      } else if (Number(r.size) !== first.size || (r.mtime ?? null) !== first.mtime) break;
      const part = fromBase64(String(r.data || ''));
      if (offset + part.length > first.size) break;
      bytes.set(part, offset);
      offset += part.length;
      if (onProgress) onProgress(offset, first.size);
      if (offset === first.size) return { bytes, ...first, exists: true };
      if (r.eof || !part.length) break; // shorter than it said: it changed
    }
  }
  throw pictureError('This picture keeps changing. Try again in a moment.');
}

/** The size in bytes, without reading the picture. */
async function blobSize(call, path, ref) {
  const r = ref == null ? await call('fs.stat', { path }) : await call('git.blob', { path, ref, offset: 0, length: 1 });
  return Number(r && r.size) || 0;
}

/* ------------------------------------------------------------------------- showing */

function loadImg(url) {
  return new Promise((resolve, reject) => {
    const img = new Image();
    img.onload = () => resolve(img);
    img.onerror = () => reject(new Error('not decoded'));
    img.src = url;
  });
}

/** Pixels (RGBA) → a PNG blob, encoded by the browser. */
async function pngOf({ width, height, data }) {
  const canvas = document.createElement('canvas');
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext('2d');
  let blob = null;
  if (ctx) {
    ctx.putImageData(new ImageData(data, width, height), 0, 0);
    blob = await new Promise((resolve) => { canvas.toBlob(resolve, 'image/png'); });
  }
  canvas.width = 0; // its memory goes now, not with the next garbage collection
  canvas.height = 0;
  if (!blob) throw pictureError('This picture is too large for this browser.');
  return blob;
}

function dataUrl(bytes, mime) {
  let s = '';
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return `data:${mime};base64,${btoa(s)}`;
}

/**
 * Bytes → {url, width, height, type, img, revoke()}: a Blob URL (a data: URL for an SVG) and the loaded <img> of it. `named`: the type
 * of the file name; the first bytes win when they disagree.
 */
export async function displayUrl(bytes, named, { signal } = {}) {
  const real = sniffType(bytes) || named;
  if (!real) throw pictureError('This is not a picture TermPocket knows.');
  // An SVG can hold scripts. An <img> never runs them, but a blob: page ("Open image in new tab") would, as this
  // site; a data: page belongs to no site.
  let url = real.kind === 'svg' ? dataUrl(bytes, real.mime) : URL.createObjectURL(new Blob([bytes], { type: real.mime }));
  try {
    let img;
    try {
      img = await loadImg(url);
    } catch {
      stopIfAborted(signal);
      if (real.kind !== 'tiff' && real.kind !== 'heic') throw pictureError(`This ${typeName(real)} picture cannot be shown: it is damaged, or this browser does not know its format.`);
      const png = await pngOf(await decodeInWorker(real.kind, bytes, signal));
      URL.revokeObjectURL(url);
      url = URL.createObjectURL(png);
      img = await loadImg(url).catch(() => { throw pictureError('This picture could not be shown.'); });
    }
    stopIfAborted(signal);
    let width = img.naturalWidth;
    let height = img.naturalHeight;
    // An SVG is drawn at the size it is shown in, so its own size costs nothing (some have none).
    if (real.kind !== 'svg') checkPixels(width, height);
    else if (!(width > 0 && height > 0)) { width = 300; height = 300; }
    const shown = url;
    return { url: shown, width, height, type: real, img, revoke: () => URL.revokeObjectURL(shown) };
  } catch (err) {
    URL.revokeObjectURL(url);
    throw err;
  }
}

/* ------------------------------------------------------------------------- decoders */

/** TIFF or HEIC bytes → {width, height, data: RGBA}, in a worker that ends with the picture. */
function decodeInWorker(kind, bytes, signal) {
  return new Promise((resolve, reject) => {
    const worker = new Worker(new URL(import.meta.url), { type: 'module', name: WORKER_NAME });
    let timer = 0;
    const end = (fn, value) => {
      clearTimeout(timer);
      worker.terminate();
      if (signal) signal.removeEventListener('abort', aborted);
      fn(value);
    };
    const aborted = () => { try { stopIfAborted(signal); } catch (err) { end(reject, err); } };
    timer = setTimeout(() => end(reject, pictureError('This picture takes too long to decode.')), DECODE_MS);
    if (signal) signal.addEventListener('abort', aborted);
    worker.onmessage = ({ data: m }) => (m.error ? end(reject, pictureError(m.error)) : end(resolve, m));
    worker.onerror = (e) => { if (e.preventDefault) e.preventDefault(); end(reject, pictureError('The picture decoder could not be started.')); };
    worker.postMessage({ kind, bytes });
  });
}

async function decoderOf(file, name) {
  try {
    return (await import(new URL(`../vendor/images/${file}`, import.meta.url).href)).default;
  } catch {
    throw pictureError(`The ${name} decoder could not be loaded (vendor/images/${file} on the PC).`);
  }
}

/** Turn RGBA pixels as the TIFF tag Orientation (1 to 8) says. */
export function orient({ width: w, height: h, data }, orientation) {
  const o = orientation | 0;
  if (o < 2 || o > 8) return { width: w, height: h, data };
  const from = new Uint32Array(data.buffer, data.byteOffset, w * h);
  const swap = o >= 5;
  const W = swap ? h : w;
  const H = swap ? w : h;
  const to = new Uint32Array(w * h);
  for (let y = 0; y < H; y++) {
    for (let x = 0; x < W; x++) {
      let sx = swap ? y : x;
      let sy = swap ? x : y;
      if (o === 2 || o === 3 || o === 7 || o === 8) sx = w - 1 - sx;
      if (o === 3 || o === 4 || o === 6 || o === 7) sy = h - 1 - sy;
      to[y * W + x] = from[sy * w + sx];
    }
  }
  return { width: W, height: H, data: new Uint8ClampedArray(to.buffer) };
}

/** The TIFF compressions utif2 reads; with any other it would draw a black picture. */
const TIFF_PACKED = new Set([1, 2, 3, 4, 5, 6, 7, 8, 32773, 32809, 32946, 34676]);

/** The first full picture (page) of a TIFF → {width, height, data}. UTIF: vendor/images/utif.js. */
export function decodeTiff(UTIF, bytes) {
  const tag = (ifd, n, or) => (ifd[`t${n}`] ? ifd[`t${n}`][0] : or);
  const pages = UTIF.decode(bytes).filter((p) => tag(p, 256, 0) > 0 && tag(p, 257, 0) > 0);
  const page = pages.find((p) => !(tag(p, 254, 0) & 1)) || pages[0]; // bit 0: a small version of another page
  if (!page) throw pictureError('This TIFF picture is damaged, or it has no picture in it.');
  checkPixels(tag(page, 256), tag(page, 257));
  const packed = tag(page, 259, 1);
  if (!TIFF_PACKED.has(packed)) throw pictureError(`This TIFF picture uses a compression TermPocket does not know (${packed}).`);
  const samples = tag(page, 277, 1);
  if (tag(page, 284, 1) === 2 && samples > 1) throw pictureError('This TIFF picture keeps its colours apart (planar), which TermPocket does not read.');
  UTIF.decodeImage(bytes, page);
  const rgba = UTIF.toRGBA8(page);
  // A fourth sample that is not said to be transparency is not.
  if (tag(page, 262, 2) === 2 && samples > 3 && !tag(page, 338, 0)) for (let i = 3; i < rgba.length; i += 4) rgba[i] = 255;
  // utif2 leaves the pixels empty, without an error, for colours it does not know (4-bit gray, Lab).
  if (!tag(page, 338, 0) && rgba.every((v) => v === 0)) throw pictureError('This TIFF picture uses colours TermPocket does not know.');
  return orient({ width: page.width, height: page.height, data: new Uint8ClampedArray(rgba.buffer) }, tag(page, 274, 1));
}

/** The main picture of a HEIC → {width, height, data}. lib: what vendor/images/libheif.js makes. */
export async function decodeHeic(lib, bytes) {
  const images = new lib.HeifDecoder().decode(bytes);
  const image = images.find((i) => i.is_primary()) || images[0];
  if (!image) throw pictureError('This HEIC picture is damaged, or it has no picture in it.');
  const width = image.get_width();
  const height = image.get_height();
  checkPixels(width, height);
  const out = { width, height, data: new Uint8ClampedArray(width * height * 4) };
  if (!await new Promise((resolve) => { image.display(out, resolve); })) throw pictureError('This HEIC picture could not be decoded.');
  return out;
}

if (typeof WorkerGlobalScope !== 'undefined' && self instanceof WorkerGlobalScope && self.name === WORKER_NAME) {
  self.onmessage = async ({ data: { kind, bytes } }) => {
    try {
      const out = kind === 'tiff'
        ? decodeTiff(await decoderOf('utif.js', 'TIFF'), bytes)
        : await decodeHeic(await (await decoderOf('libheif.js', 'HEIC'))(), bytes);
      self.postMessage(out, [out.data.buffer]);
    } catch (err) {
      console.warn('[images]', err);
      self.postMessage({ error: err && err.picture ? err.message : 'This picture could not be decoded: it is damaged, or of a kind TermPocket does not know.' });
    }
  };
}

/* ------------------------------------------------------------------------- one picture of an editor */

/**
 * A picture an editor shows, loaded when asked.
 *
 * state: 'new' | 'loading' (done of size bytes) | 'ready' (pic) | 'ask' (size: too large to download without
 * asking) | 'missing' (no such file or version) | 'old' (an older PC) | 'error' (error: text; lost: it was the
 * connection, not the picture).
 * onChange(picture) runs when anything of it changed.
 */
export function createPicture({ call, path, ref = null, local = false, onChange = () => {} }) {
  let running = null;
  let again = false;
  let ctrl = null;
  let released = false;
  let allowed = local; // to read a large picture without asking
  const p = {
    path, ref, state: 'new', pic: null, size: 0, done: 0, error: '', lost: false,
    /** Read it (again). big: the user said yes to its size. */
    load({ big = false } = {}) {
      if (released) return Promise.resolve();
      if (big) allowed = true;
      if (running) { again = true; return running; }
      running = run().finally(() => {
        running = null;
        if (again && !released) { again = false; return p.changed(); }
        return undefined;
      });
      return running;
    },
    /** The file may have changed: read it again when it did. */
    async changed() {
      if (released) return;
      if (running) { again = true; return; }
      if (ref != null && (p.state === 'ready' || p.state === 'missing')) return; // a version stays what it is
      if (p.state !== 'ready') { await p.load(); return; }
      let st = null;
      try { st = await call('fs.stat', { path: p.path }); } catch { return; } // offline: asked again when it is shown
      if (!st || released || running || p.state !== 'ready') return;
      if (st.exists !== false && st.size === p.pic.size && st.mtime === p.pic.mtime) return;
      await p.load();
    },
    /** Stop a running read and give the memory back. */
    release() {
      released = true;
      if (ctrl) ctrl.abort();
      drop();
    },
  };
  function drop() {
    if (p.pic) p.pic.revoke();
    p.pic = null;
  }
  function set(state, more) {
    Object.assign(p, { state, lost: false, ...more });
    if (!released) onChange(p);
  }
  async function run() {
    ctrl = new AbortController();
    const { signal } = ctrl;
    const old = p.pic; // stays on screen until the new one is there
    if (!old) set('loading', { error: '', done: 0, size: 0 });
    try {
      if (!allowed) {
        const size = await blobSize(call, p.path, ref);
        stopIfAborted(signal);
        if (size > MAX_BYTES) throw tooManyBytes(size);
        if (size > ASK_BYTES) { drop(); set('ask', { size }); return; }
      }
      const blob = await readBlob(call, {
        path: p.path, ref, chunk: local ? CHUNK_LOCAL : CHUNK_REMOTE, signal,
        onProgress: (done, size) => { if (!old) set('loading', { done, size }); },
      });
      if (!blob.exists) { drop(); set('missing'); return; }
      const pic = await displayUrl(blob.bytes, imageTypeOf(p.path), { signal });
      if (signal.aborted) { pic.revoke(); return; }
      set('ready', { pic: { ...pic, size: blob.size, mtime: blob.mtime }, size: blob.size });
      if (old) old.revoke();
    } catch (err) {
      if (signal.aborted) return;
      if (isMissing(err)) { drop(); set('missing'); return; }
      if (isOldPc(err)) { drop(); set('old'); return; }
      if (old && !err.picture) return; // the connection: keep the one on screen
      drop();
      set('error', { error: err && err.message ? err.message : String(err), lost: !err || !err.picture });
    } finally {
      ctrl = null;
    }
  }
  return p;
}
