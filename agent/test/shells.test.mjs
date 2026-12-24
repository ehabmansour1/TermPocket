// Shells for new terminals (PROTOCOL §4.1, §10.17): the menus built from pty.shells (web/js/termseq.js),
// Git Bash in the Node terminal host (agent/test/legacy/ptycore.js: --login -i, CHERE_INVOKING, "Git Bash", its prompt
// title). pty.setDefaultShell (defaultShell in config.json, nothing else touched) is the front door's
// (crates/tp-door config.rs, ptyfacade.rs) and tested there.
import test from 'node:test';
import assert from 'node:assert/strict';

import {
  FALLBACK_SHELLS, shellChoices, newTerminalItems, defaultShellPicks, shellChips,
} from '../../web/js/termseq.js';
import { defaultArgs, isGitBash, isShellTitle, shellEnv, shellTitle } from './legacy/ptycore.js';

const GIT_BASH = 'C:\\Program Files\\Git\\bin\\bash.exe';

/** A pty.shells reply of a Windows PC with Git Bash set as the default. */
const WIN_REPLY = {
  shells: [
    { id: 'powershell', label: 'PowerShell', path: 'powershell.exe', args: ['-NoLogo'] },
    { id: 'cmd', label: 'Command Prompt', path: 'cmd.exe', args: [] },
    { id: 'gitbash', label: 'Git Bash', path: GIT_BASH, args: ['--login', '-i'] },
    { id: 'wsl', label: 'WSL', path: 'wsl.exe', args: [] },
  ],
  default: 'gitbash',
  defaultShell: GIT_BASH,
};

test('shellChoices: a pty.shells reply, validated; null for an older PC', () => {
  const c = shellChoices(WIN_REPLY);
  assert.deepEqual(c.shells.map((s) => s.id), ['powershell', 'cmd', 'gitbash', 'wsl']);
  assert.equal(c.defaultId, 'gitbash');
  assert.equal(c.defaultShell, GIT_BASH);
  assert.equal(shellChoices(null), null);
  assert.equal(shellChoices({ shells: 'x' }), null);
  assert.equal(shellChoices([]), null);
  const odd = shellChoices({
    shells: [null, { id: 'a' }, { path: 'x' }, { id: 'b', path: ' /bin/b ', args: ['-l', 3] }, { id: 'b', path: '/dup' }],
    default: 'nope',
    defaultShell: 7,
  });
  assert.deepEqual(odd.shells, [{ id: 'b', label: '/bin/b', path: '/bin/b', args: ['-l'] }]);
  assert.equal(odd.defaultId, null, 'a default that is not listed is none');
  assert.equal(odd.defaultShell, null);
});

test('desktop "+" dropdown: one "New Terminal: <shell>" per shell, the default marked', () => {
  const items = newTerminalItems(shellChoices(WIN_REPLY));
  assert.deepEqual(items.map((i) => i.label), [
    'New Terminal: PowerShell',
    'New Terminal: Command Prompt',
    'New Terminal: Git Bash (Default)',
    'New Terminal: WSL',
  ]);
  assert.deepEqual(items.map((i) => i.path), ['powershell.exe', 'cmd.exe', GIT_BASH, 'wsl.exe']);
  assert.deepEqual(items.filter((i) => i.isDefault).map((i) => i.id), ['gitbash']);
  assert.deepEqual(newTerminalItems(null), [], 'an older PC keeps the plain menu');
  // config.json still names the factory powershell.exe although Git Bash is installed: PowerShell stays the default.
  const factory = shellChoices({ ...WIN_REPLY, default: 'powershell', defaultShell: 'powershell.exe' });
  assert.equal(newTerminalItems(factory)[0].label, 'New Terminal: PowerShell (Default)');
  assert.equal(newTerminalItems(factory)[2].label, 'New Terminal: Git Bash');
});

test('Set Default Shell…: quick pick items store the path', () => {
  const picks = defaultShellPicks(shellChoices(WIN_REPLY));
  const git = picks.find((p) => p.label === 'Git Bash');
  assert.deepEqual(git, { label: 'Git Bash', description: 'Default', detail: `${GIT_BASH} --login -i`, value: GIT_BASH });
  assert.equal(picks.find((p) => p.label === 'Command Prompt').description, '');
  assert.equal(picks.find((p) => p.label === 'Command Prompt').detail, 'cmd.exe');
  assert.deepEqual(defaultShellPicks(null), []);
});

test('phone sheet chips: Default (named), the PC\'s shells with the default marked, else the Windows set', () => {
  const chips = shellChips(shellChoices(WIN_REPLY));
  assert.deepEqual(chips[0], { label: 'Default (Git Bash)', value: '', isDefault: false });
  assert.deepEqual(chips.slice(1).map((c) => [c.label, c.value, c.isDefault]), [
    ['PowerShell', 'powershell.exe', false],
    ['Command Prompt', 'cmd.exe', false],
    ['Git Bash', GIT_BASH, true],
    ['WSL', 'wsl.exe', false],
  ]);
  const old = shellChips(null);
  assert.equal(old[0].label, 'Default');
  assert.deepEqual(old.slice(1).map((c) => c.value), FALLBACK_SHELLS.map((s) => s.path));
  assert.ok(old.every((c) => c.isDefault === false));
  const custom = shellChips(shellChoices({ ...WIN_REPLY, default: null, defaultShell: 'nu.exe' }));
  assert.equal(custom[0].label, 'Default', 'a custom default program is not named after a chip');
});

test('ptycore: Git Bash is a login shell in its folder, titled "Git Bash" (Windows only)', () => {
  assert.equal(isGitBash(GIT_BASH, 'win32'), true);
  assert.equal(isGitBash('D:/PortableGit/usr/bin/BASH.EXE', 'win32'), true);
  assert.equal(isGitBash(`"${GIT_BASH}"`, 'win32'), true);
  assert.equal(isGitBash('bash.exe', 'win32'), false, 'a bare bash.exe is WSL\'s launcher');
  assert.equal(isGitBash('C:\\Windows\\System32\\bash.exe', 'win32'), false);
  assert.equal(isGitBash('C:\\Windows\\Sysnative\\bash.exe', 'win32'), false);
  assert.equal(isGitBash('C:\\Program Files\\Git\\bin\\sh.exe', 'win32'), false);
  assert.equal(isGitBash('/bin/bash', 'darwin'), false);
  assert.equal(isGitBash(GIT_BASH, 'linux'), false);
  assert.deepEqual(defaultArgs(GIT_BASH, 'win32'), ['--login', '-i']);
  assert.deepEqual(defaultArgs('C:\\Windows\\System32\\bash.exe', 'win32'), []);
  assert.deepEqual(defaultArgs('powershell.exe', 'win32'), ['-NoLogo']);
  assert.deepEqual(defaultArgs('cmd.exe', 'win32'), []);
  assert.deepEqual(shellEnv(GIT_BASH, 'win32'), { CHERE_INVOKING: '1' });
  assert.deepEqual(shellEnv('powershell.exe', 'win32'), {});
  assert.deepEqual(shellEnv('/bin/bash', 'linux'), {});
  if (process.platform === 'win32') {
    assert.equal(shellTitle(GIT_BASH), 'Git Bash');
    assert.equal(shellTitle('C:\\Windows\\System32\\bash.exe'), 'Bash');
  } else {
    assert.equal(shellTitle('/bin/bash'), 'Bash');
  }
});

test('ptycore: Git Bash\'s $MSYSTEM:$PWD prompt title is the shell\'s, not a program\'s', () => {
  assert.equal(isShellTitle('MINGW64:/c/Users/me', GIT_BASH), true);
  assert.equal(isShellTitle('MSYS:~', 'bash'), true);
  assert.equal(isShellTitle('UCRT64:/d/work', '/usr/bin/bash'), true);
  assert.equal(isShellTitle('MINGW64:/c/Users/me', 'cmd.exe'), false);
  assert.equal(isShellTitle('MINGW64: build', GIT_BASH), false);
  assert.equal(isShellTitle('vim notes.txt', GIT_BASH), false);
});
