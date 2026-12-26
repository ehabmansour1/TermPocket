// TermPocket desktop: the update window (update.html; src-tauri/src/updatewin.rs). The host
// checks, downloads and installs (src-tauri/src/updater.rs); this page shows one view of its state
// (`update_status`, then the host's `tp-update` events) and asks:
//
// - ready: the version, what is new in it, [Update now] / [Later] and "Update by itself from now
//   on" (`update_self_set`),
// - busy: checking or downloading, - installing, - error: [Try again] / [Later],
// - latest: this version is the newest one.
//
// Enter presses the view's main button, Escape closes the window (Later / Close). Key and pointer
// presses are reported (`update_activity`, at most every 15 s): "Update by itself" waits until
// TermPocket was not used for 2 minutes. Status text is always set with textContent.

const T = window.__TAURI__;
const invoke = T.core.invoke;
const listen = T.event.listen;
const close = () => T.window.getCurrentWindow().close();

const VIEWS = ['ready', 'busy', 'installing', 'error', 'latest'];
const ACTIVITY_EVERY = 15000;

const $ = (id) => document.getElementById(id);
const errText = (err) => (err && err.message) || (typeof err === 'string' ? err : String(err || 'Unknown error'));

let status = null;
let view = '';
let lastActivity = 0;

function show(name) {
  const changed = view !== name;
  view = name;
  for (const v of VIEWS) $(`view-${v}`).hidden = v !== name;
  if (!changed) return;
  const primary = document.querySelector(`#view-${name} .primary`) || document.querySelector(`#view-${name} button`);
  if (primary) primary.focus({ preventScroll: true });
}

function render(st) {
  if (!st || typeof st !== 'object') return;
  status = st;
  const version = typeof st.version === 'string' ? st.version : '';
  const current = typeof st.current === 'string' ? st.current : '';
  switch (st.state) {
    case 'ready': {
      const notes = typeof st.notes === 'string' ? st.notes.trim() : '';
      $('ready-title').textContent = `TermPocket ${version} is ready.`;
      $('ready-current').textContent = `You have ${current}.`;
      $('ready-failed').hidden = !st.failedBefore;
      $('ready-notes').textContent = notes || 'No notes for this version.';
      $('self').checked = !!st.install;
      $('self-hint').hidden = !st.install;
      show('ready');
      break;
    }
    case 'checking':
      $('busy-text').textContent = 'Checking for updates…';
      show('busy');
      break;
    case 'downloading':
      $('busy-text').textContent = `Downloading TermPocket ${version}…`;
      show('busy');
      break;
    case 'installing':
      show('installing');
      break;
    case 'error':
      $('error-text').textContent = typeof st.error === 'string' && st.error ? st.error : 'Unknown error';
      show('error');
      break;
    default:
      $('latest-text').textContent = `TermPocket ${current} is the latest version.`;
      show('latest');
  }
}

function failed(err) {
  render({ ...(status || {}), state: 'error', error: errText(err) });
}

async function install() {
  try {
    await invoke('update_install');
  } catch (err) {
    failed(err);
  }
}

async function check() {
  try {
    render(await invoke('update_check'));
  } catch (err) {
    failed(err);
  }
}

async function setSelf(box) {
  const enabled = box.checked;
  const error = $('self-error');
  error.hidden = true;
  $('self-hint').hidden = !enabled;
  try {
    render(await invoke('update_self_set', { enabled }));
  } catch (err) {
    box.checked = !enabled;
    $('self-hint').hidden = enabled;
    error.textContent = `Could not save this setting: ${errText(err)}`;
    error.hidden = false;
  }
}

function activity() {
  const now = Date.now();
  if (now - lastActivity < ACTIVITY_EVERY) return;
  lastActivity = now;
  invoke('update_activity').catch(() => {});
}

$('ready-update').addEventListener('click', () => install());
$('error-retry').addEventListener('click', () => check());
for (const id of ['ready-later', 'busy-close', 'error-later', 'latest-close']) {
  $(id).addEventListener('click', () => close());
}
$('self').addEventListener('change', (e) => setSelf(e.target));

window.addEventListener('keydown', activity, { capture: true, passive: true });
window.addEventListener('pointerdown', activity, { capture: true, passive: true });
window.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') {
    e.preventDefault();
    if (view !== 'installing') close();
    return;
  }
  if (e.key !== 'Enter' || e.repeat) return;
  // A focused button presses itself.
  if (e.target instanceof HTMLButtonElement) return;
  const primary = document.querySelector(`#view-${view} .primary`);
  if (primary) {
    e.preventDefault();
    primary.click();
  }
});

listen('tp-update', (event) => render(event.payload)).catch(() => {});
invoke('update_status').then((st) => {
  render(st);
  // Opened before any check (development builds check only when asked): check now.
  if (st && st.state === 'idle' && !st.checkedAt) check();
}, failed);
