// The terminal output streams of the snapshot golden tests (m5 spec §11.2), built in JS for the xterm.js
// cross-check (conformance/74-snapshot-xterm): what termpocket-ptyd's snapshot draws on a fresh xterm.js must
// equal what xterm.js draws from the live stream.
//
// Every stream is `{ name, cols, rows, data, resize?, lines?, after?, capped?, logical? }`:
// - `data`: the raw output (a string; written to the file as UTF-8);
// - `resize`: `[cols, rows]` applied after the stream (xterm.js and ptyd each reflow);
// - `lines`: the history lines asked for (`--lines`);
// - `after`: bytes fed to both terminals after the comparison, then compared again (alt-screen exit, pending
//   wrap, scroll region, charset);
// - `capped`: the snapshot may hold fewer history lines than the live terminal (1 MiB cap);
// - `logical`: compare only the text of the logical (unwrapped) lines, not cells and cursor: two reflow
//   implementations may break lines differently while keeping the same content.
//
// Left out on purpose (the snapshot follows alacritty there, and the golden tests in snapshot.rs cover it):
// - emoji and other characters whose width xterm.js (Unicode 6 tables) and alacritty disagree on (U+1F600,
//   U+1F90C, U+1FA77, U+23FA ...): the snapshot resyncs the column with CHA, so the text differs by a space;
// - SGR 21 (alacritty: bold off, xterm.js: double underline) and SGR 5/6 (alacritty ignores blink);
// - `CSI 2 J` on the primary screen (alacritty pushes the screen into history, xterm.js does not).

const ESC = '\x1b';
const CSI = `${ESC}[`;

/** `n` lines `<prefix><i>` ending in CR LF. */
const numbered = (n, prefix = 'line ') => Array.from({ length: n }, (_, i) => `${prefix}${i}\r\n`).join('');

function everySgr() {
  return [
    `${CSI}1mB${CSI}2mD${CSI}22m${CSI}3mI${CSI}23m${CSI}4mU${CSI}4:2mW${CSI}4:3mC${CSI}4:4mO`,
    `${CSI}4:5mA${CSI}24m${CSI}7mR${CSI}27m${CSI}8mH${CSI}28m${CSI}9mS${CSI}29m`,
    `${CSI}31;42mrg${CSI}91;102mRG${CSI}39;49m${CSI}58:2::1:2:3;4mu${CSI}59;24m`,
    `${CSI}58;5;9;4mx${CSI}0m ${CSI}1;3;4;7;9;35;44mall${CSI}22;23mpart${CSI}0m\r\n`,
    `${CSI}44mbg to the end${CSI}K\r\n${CSI}0mnext\r\n`,
    `${CSI}7mreverse${CSI}0m ${CSI}2;3mdim italic${CSI}0m\r\n`,
    `${CSI}1;35;44m`,
  ].join('');
}

function palette() {
  let s = '';
  for (let i = 0; i < 256; i++) {
    if (i % 32 === 0) s += '\r\n';
    s += `${CSI}38;5;${i}m#${CSI}48;5;${255 - i}m.`;
  }
  s += `${CSI}0m\r\n`;
  for (let i = 0; i < 64; i++) s += `${CSI}38;2;${i * 4};${255 - i * 4};${i}m@${CSI}48;2;1;2;${i}m `;
  return `${s}${CSI}0m\r\n$ `;
}

function claudeClassic() {
  let s = `${CSI}38;2;215;119;87m✻${CSI}39m Welcome to Claude Code\r\n\r\n> fix the bug\r\n\r\n`;
  s += `${CSI}32m●${CSI}39m Update(src/a.js)\r\n`;
  s += `  ⎿  Updated ${CSI}1msrc/a.js${CSI}22m with 1 addition\r\n`;
  s += `      ${CSI}48;2;2;40;0m${CSI}32m+ const x = 1;${CSI}K${CSI}0m\r\n`;
  s += `      ${CSI}48;2;61;1;0m${CSI}31m- const x = 0;${CSI}K${CSI}0m\r\n`;
  s += `✻ Thinking… (0s)\r\n${CSI}2m  esc to interrupt${CSI}22m\r\n`;
  for (let i = 1; i < 8; i++) {
    s += `${CSI}1A${CSI}2K${CSI}1A${CSI}2K\r`;
    s += `${CSI}38;5;174m✻${CSI}39m Thinking… (${i}s)\r\n${CSI}2m  esc to interrupt${CSI}22m\r\n`;
  }
  return `${s}${CSI}2K> `;
}

function claudeFullscreen() {
  const setup = `$ claude\r\n${CSI}?1049h${CSI}?1000h${CSI}?1006h${CSI}?2004h`;
  const frame = (word) =>
    `${CSI}?2026h${CSI}H${CSI}2J${CSI}38;5;208m╭────╮${CSI}2;1H│ ${word} │${CSI}3;1H╰────╯${CSI}0m${CSI}5;1H> `;
  // The last frame is cut in the middle of its synchronized update: the snapshot applies the held bytes.
  const open = frame('there');
  return setup + frame('hi') + `${CSI}?2026l` + open.slice(0, open.indexOf('ere'));
}

/** ~2000 rows of 80 cells, each in its own truecolor: far more than 1 MiB of SGR. */
function overOneMiB() {
  const parts = [];
  for (let line = 0; line < 2000; line++) {
    for (let c = 0; c < 80; c++) {
      parts.push(`${CSI}38;2;${line % 256};${(c * 3) % 256};${(line + c) % 256}m${String.fromCharCode(97 + (c % 26))}`);
    }
  }
  return parts.join('');
}

export const STREAMS = [
  { name: 'plain lines', cols: 80, rows: 24, data: 'hello\r\nworld\r\n$ ' },
  { name: 'history', cols: 40, rows: 10, data: numbered(100) },
  { name: 'every SGR', cols: 60, rows: 8, data: everySgr() },
  { name: '256 colours and truecolor', cols: 80, rows: 24, data: palette() },
  {
    name: 'CJK and combining marks',
    cols: 10,
    rows: 8,
    data: '中文字\r\ne\u0301a\u0308o\r\naaaaaaaa中b\r\naaaaaaaaa中\r\nx中y中z中w\r\n$ ',
  },
  {
    name: 'wide character ending at the last column of a soft-wrapped row',
    cols: 11,
    rows: 5,
    data: 'abcdefghi中jk\r\n$ ',
  },
  {
    name: 'alternate screen, then ?1049l',
    cols: 40,
    rows: 10,
    data: `${numbered(30, 'p')}${CSI}33mprompt$ ${ESC}(0${CSI}?1049h${CSI}H${CSI}2J${CSI}1;1Hlqqk${CSI}5;3Hx  x${CSI}10;1Hmqqj${CSI}3;7H`,
    after: `${CSI}?1049lxq`,
  },
  {
    name: 'alternate screen cleared with a background',
    cols: 20,
    rows: 6,
    data: `before\r\n${CSI}44m${CSI}?1049h${CSI}2;2Hx${CSI}4;1H${CSI}0m`,
    after: `${CSI}?1049lafter`,
  },
  { name: 'soft wrap', cols: 120, rows: 10, data: `start\r\n${'x'.repeat(200)}\r\n$ ` },
  { name: 'reflow 120 -> 80', cols: 120, rows: 10, data: `start\r\n${'x'.repeat(200)}\r\n$ `, resize: [80, 10], logical: true },
  {
    name: 'scroll region and origin mode',
    cols: 40,
    rows: 12,
    data: `${numbered(20, 'row ')}${CSI}3;9r${CSI}?6h${CSI}2;5Hin region\r\nmore`,
    after: `${CSI}7;1H${'\r\n'.repeat(5)}end`,
  },
  { name: 'pending wrap', cols: 10, rows: 4, data: '0123456789', after: 'Z' },
  { name: 'pending wrap after a wide character', cols: 10, rows: 4, data: `${CSI}4;1Habcdefgh${CSI}31m中`, after: 'Z' },
  {
    name: 'DEC line drawing',
    cols: 20,
    rows: 5,
    data: `${ESC}(0lqqk\r\nx  x\r\nmqqj${ESC}(B ok\r\n${ESC}(0`,
    after: 'lqk',
  },
  {
    name: 'modes',
    cols: 20,
    rows: 5,
    data: `${CSI}?1h${ESC}=${CSI}?2004h${CSI}?1002h${CSI}?1006h${CSI}?1004h${CSI}?25l${CSI}4h${CSI}?7lx`,
  },
  { name: 'mouse any-event and LNM', cols: 20, rows: 5, data: `${CSI}?1003h${CSI}20hx` },
  { name: 'mouse clicks', cols: 20, rows: 5, data: `${CSI}?1000h${CSI}?1006hx` },
  {
    name: 'OSC 8 hyperlinks',
    cols: 60,
    rows: 5,
    data:
      `see ${ESC}]8;id=a1;https://pc.example.com/x${ESC}\\link${ESC}]8;;${ESC}\\ and ` +
      `${ESC}]8;;https://pc.example.com/y\x07auto${ESC}]8;;\x07 end\r\n${ESC}]8;id=open;https://pc.example.com/z${ESC}\\open`,
  },
  { name: 'Claude classic renderer', cols: 60, rows: 12, data: claudeClassic() },
  { name: 'Claude classic renderer, small', cols: 30, rows: 6, data: claudeClassic() },
  { name: 'Claude fullscreen renderer, frame cut mid-update', cols: 30, rows: 8, data: claudeFullscreen() },
  { name: '3000-line history', cols: 20, rows: 5, data: numbered(3500, '') },
  { name: '100 history lines asked for', cols: 20, rows: 5, data: numbered(500, ''), lines: 100 },
  { name: '1 MiB cap', cols: 80, rows: 24, data: overOneMiB(), capped: true },
];
