//! The snapshot serializer (spec §4.6): the state of a [`Vt`] as the bytes that redraw it on a
//! freshly reset xterm.js of the same size, plus [`reset_preamble`] and the `snapshot-file`
//! subcommand (the xterm.js cross-check of §11.6).
//!
//! Order of the output: history and primary screen (row by row, SGR diffs, OSC 8, CHA resyncs
//! after characters whose width xterm.js may count differently); when the alternate screen is
//! active, the primary cursor, `?1049h` and the alternate rows; the scroll region; origin mode and
//! the cursor; the pen and charset; the modes; the cursor style.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;

use alacritty_terminal::grid::{Cursor, Dimensions, Grid, Row};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags, Hyperlink};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::{
    CharsetIndex, Color, CursorShape, CursorStyle, NamedColor, StandardCharset,
};
use serde_json::{Map, Value};
use tp_ipc::proto;

use crate::vt::{Vt, VtTerm, HISTORY_LINES};

/// The most bytes of `vt` a snapshot may hold (§3.4).
pub(crate) const MAX_VT_BYTES: usize = 1 << 20;

/// First code point for which xterm.js (Unicode 6 widths) and alacritty may disagree on the width.
const WIDTH_RESYNC_FROM: u32 = 0x1100;

/// Written before a restore marker (§5.3): leave the alternate screen and every input mode a
/// crashed program may have left on.
pub(crate) fn reset_preamble() -> &'static str {
    "\x1b[?1049l\x1b[?1l\x1b>\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\
     \x1b[r\x1b[0m\x1b[?25h"
}

/// A grid size or position as the wire carries it (grids are at most 1000 × 1000).
fn wire(v: usize) -> u16 {
    u16::try_from(v).unwrap_or(u16::MAX)
}

// ------------------------------------------------------------------------------------------------
// Pen (SGR state) and output
// ------------------------------------------------------------------------------------------------

fn default_fg() -> Color {
    Color::Named(NamedColor::Foreground)
}

fn default_bg() -> Color {
    Color::Named(NamedColor::Background)
}

/// The cell flags that SGR sets (the rest come from printing: wide characters, wraps).
fn attr_flags() -> Flags {
    Flags::BOLD
        | Flags::DIM
        | Flags::ITALIC
        | Flags::INVERSE
        | Flags::HIDDEN
        | Flags::STRIKEOUT
        | Flags::ALL_UNDERLINES
}

/// The SGR state of a cell or of the cursor template. The hyperlink is tracked apart.
#[derive(Clone, Copy, PartialEq)]
struct Pen {
    fg: Color,
    bg: Color,
    flags: Flags,
    ul: Option<Color>,
}

impl Pen {
    fn plain() -> Pen {
        Pen {
            fg: default_fg(),
            bg: default_bg(),
            flags: Flags::empty(),
            ul: None,
        }
    }

    fn of(cell: &Cell) -> Pen {
        Pen {
            fg: cell.fg,
            bg: cell.bg,
            flags: cell.flags & attr_flags(),
            ul: cell.underline_color(),
        }
    }

    fn bg_only(bg: Color) -> Pen {
        let mut p = Pen::plain();
        p.bg = bg;
        p
    }
}

/// Appends `code` to an SGR parameter list.
fn add(sgr: &mut String, code: &str) {
    if !sgr.is_empty() {
        sgr.push(';');
    }
    sgr.push_str(code);
}

fn add_flags(sgr: &mut String, flags: Flags) {
    let codes = [
        (Flags::BOLD, "1"),
        (Flags::DIM, "2"),
        (Flags::ITALIC, "3"),
        (Flags::UNDERLINE, "4"),
        (Flags::DOUBLE_UNDERLINE, "4:2"),
        (Flags::UNDERCURL, "4:3"),
        (Flags::DOTTED_UNDERLINE, "4:4"),
        (Flags::DASHED_UNDERLINE, "4:5"),
        (Flags::INVERSE, "7"),
        (Flags::HIDDEN, "8"),
        (Flags::STRIKEOUT, "9"),
    ];
    for (flag, code) in codes {
        if flags.contains(flag) {
            add(sgr, code);
        }
    }
}

/// The 0..16 palette index of a named colour; dim variants map to their normal colour, and the
/// default foreground/background (and the other special names) to `None`.
fn palette16(n: NamedColor) -> Option<u8> {
    let i = n as usize;
    let base = if i < 16 { i } else { n.to_bright() as usize };
    u8::try_from(base).ok().filter(|&b| b < 16)
}

fn add_color(sgr: &mut String, color: Color, fg: bool) {
    let code = match color {
        Color::Named(n) => match palette16(n) {
            Some(i) if i < 8 => (u16::from(i) + if fg { 30 } else { 40 }).to_string(),
            Some(i) => (u16::from(i) - 8 + if fg { 90 } else { 100 }).to_string(),
            None => String::from(if fg { "39" } else { "49" }),
        },
        Color::Indexed(i) => format!("{};5;{i}", if fg { 38 } else { 48 }),
        Color::Spec(c) => format!("{};2;{};{};{}", if fg { 38 } else { 48 }, c.r, c.g, c.b),
    };
    add(sgr, &code);
}

fn add_underline_color(sgr: &mut String, color: Color) {
    match color {
        Color::Indexed(i) => add(sgr, &format!("58:5:{i}")),
        Color::Spec(c) => add(sgr, &format!("58:2::{}:{}:{}", c.r, c.g, c.b)),
        Color::Named(n) => match palette16(n) {
            Some(i) => add(sgr, &format!("58:5:{i}")),
            None => add(sgr, "59"),
        },
    }
}

/// Every parameter that turns a reset pen into `p`.
fn add_full(sgr: &mut String, p: &Pen) {
    add_flags(sgr, p.flags);
    if p.fg != default_fg() {
        add_color(sgr, p.fg, true);
    }
    if p.bg != default_bg() {
        add_color(sgr, p.bg, false);
    }
    if let Some(ul) = p.ul {
        add_underline_color(sgr, ul);
    }
}

/// The SGR sequence that turns pen `cur` into `new` (empty when they are equal). Anything to
/// switch off goes through a reset (`0`), which keeps the sequences short and unambiguous.
fn sgr_diff(cur: &Pen, new: &Pen) -> String {
    if cur == new {
        return String::new();
    }
    let mut sgr = String::new();
    let removed = cur.flags.difference(new.flags);
    if !removed.is_empty() || (cur.ul.is_some() && new.ul.is_none()) {
        add(&mut sgr, "0");
        add_full(&mut sgr, new);
    } else {
        add_flags(&mut sgr, new.flags.difference(cur.flags));
        if new.fg != cur.fg {
            add_color(&mut sgr, new.fg, true);
        }
        if new.bg != cur.bg {
            add_color(&mut sgr, new.bg, false);
        }
        if let Some(ul) = new.ul.filter(|_| new.ul != cur.ul) {
            add_underline_color(&mut sgr, ul);
        }
    }
    if sgr.is_empty() {
        return String::new();
    }
    format!("\x1b[{sgr}m")
}

/// The output being built, with the pen and hyperlink the receiving terminal has at its end.
struct Out {
    s: String,
    pen: Pen,
    link: Option<Hyperlink>,
}

impl Out {
    fn new() -> Out {
        Out {
            s: String::new(),
            pen: Pen::plain(),
            link: None,
        }
    }

    fn set_pen(&mut self, p: &Pen) {
        if *p == self.pen {
            return;
        }
        let sgr = sgr_diff(&self.pen, p);
        self.s.push_str(&sgr);
        self.pen = *p;
    }

    fn set_link(&mut self, link: Option<Hyperlink>) {
        if link == self.link {
            return;
        }
        match &link {
            Some(h) => {
                let _ = write!(self.s, "\x1b]8;id={};{}\x1b\\", h.id(), h.uri());
            }
            None => self.s.push_str("\x1b]8;;\x1b\\"),
        }
        self.link = link;
    }

    /// One cell: pen, link, the character (a tab cell prints as a space) and its zero-width
    /// characters.
    fn cell(&mut self, cell: &Cell) {
        self.set_pen(&Pen::of(cell));
        self.set_link(cell.hyperlink());
        self.s.push(if cell.c == '\t' { ' ' } else { cell.c });
        if let Some(zw) = cell.zerowidth() {
            self.s.extend(zw.iter());
        }
    }

    /// A hard line end. The background goes back to the default first: the line a `\n` scrolls
    /// in is filled with the current background in both alacritty and xterm.js.
    fn newline(&mut self) {
        if self.pen.bg != default_bg() {
            let p = Pen {
                bg: default_bg(),
                ..self.pen
            };
            self.set_pen(&p);
        }
        self.s.push_str("\r\n");
    }

    fn cup(&mut self, row1: usize, col1: usize) {
        let _ = write!(self.s, "\x1b[{row1};{col1}H");
    }
}

// ------------------------------------------------------------------------------------------------
// Rows
// ------------------------------------------------------------------------------------------------

/// A cell as erasing leaves it (any background, nothing else).
fn is_erased(cell: &Cell) -> bool {
    (cell.c == ' ' || cell.c == '\t')
        && cell.fg == default_fg()
        && cell.flags.difference(Flags::WRAPLINE).is_empty()
        && cell.zerowidth().is_none_or(|z| z.is_empty())
        && cell.underline_color().is_none()
        && cell.hyperlink().is_none()
}

/// The trailing run of erased cells with one background: its first column, and that background
/// when it is not the default (then the run is drawn with `CSI K`, otherwise it is left out).
fn trailing_run(row: &Row<Cell>) -> (usize, Option<Color>) {
    let cols = row.len();
    let Some(last) = row.last() else {
        return (0, None);
    };
    if !is_erased(last) {
        return (cols, None);
    }
    let bg = last.bg;
    let mut start = cols;
    while start > 0 {
        let cell = &row[Column(start - 1)];
        if !is_erased(cell) || cell.bg != bg {
            break;
        }
        start -= 1;
    }
    (start, (bg != default_bg()).then_some(bg))
}

/// Does `cell` need a CHA after it, so that xterm.js (Unicode 6 widths, no unicode11 addon) puts
/// the next character where alacritty did?
fn width_may_differ(cell: &Cell) -> bool {
    cell.flags.contains(Flags::WIDE_CHAR) || u32::from(cell.c) >= WIDTH_RESYNC_FROM
}

/// One row. `continued`: the previous row soft-wrapped into this one, so the receiver is in the
/// pending-wrap state and the first cell must be printed (an erase there would hit the previous
/// row). `next_wide`: the next row starts with a wide character (a leading wide-char spacer at
/// the end of this row is then recreated by the receiver itself). Returns whether this row
/// soft-wraps into the next.
fn write_row(out: &mut Out, row: &Row<Cell>, continued: bool, next_wide: bool) -> bool {
    let cols = row.len();
    let last = row.last();
    let wrapped = last.is_some_and(|c| c.flags.contains(Flags::WRAPLINE));
    let (mut end, fill) = if wrapped {
        (cols, None)
    } else {
        trailing_run(row)
    };
    if continued {
        end = end.clamp(1, cols);
    }
    for c in 0..end {
        let cell = &row[Column(c)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        let leading_spacer = cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER);
        if leading_spacer && wrapped && c + 1 == cols && next_wide {
            continue;
        }
        out.cell(cell);
        let width = if cell.flags.contains(Flags::WIDE_CHAR) {
            2
        } else {
            1
        };
        // CHA to the column alacritty puts the next character in, except past the last column
        // (CHA cannot point there, and it would clear the pending wrap).
        if width_may_differ(cell) && c + width < cols {
            let _ = write!(out.s, "\x1b[{}G", c + width + 1);
        }
    }
    if let Some(bg) = fill.filter(|_| end < cols) {
        out.set_pen(&Pen::bg_only(bg));
        out.s.push_str("\x1b[K");
    }
    wrapped
}

fn starts_wide(grid: &Grid<Cell>, line: i32) -> bool {
    grid[Line(line)][Column(0)].flags.contains(Flags::WIDE_CHAR)
}

/// Put the receiver's cursor where `cur` is. A pending wrap is recreated by printing the last
/// cell again. `top`: the scroll region top when origin mode is on (CUP is then relative to it).
fn place_cursor(out: &mut Out, grid: &Grid<Cell>, cur: &Cursor<Cell>, top: Option<usize>) {
    let line = usize::try_from(cur.point.line.0).unwrap_or(0);
    let row1 = match top {
        Some(t) => line.saturating_sub(t) + 1,
        None => line + 1,
    };
    let col = cur.point.column.0.min(grid.columns().saturating_sub(1));
    if !cur.input_needs_wrap {
        out.cup(row1, col + 1);
        return;
    }
    let row = &grid[cur.point.line];
    let start = if col > 0 && row[Column(col)].flags.contains(Flags::WIDE_CHAR_SPACER) {
        col - 1
    } else {
        col
    };
    out.cup(row1, start + 1);
    out.cell(&row[Column(start)]);
}

/// Pen, hyperlink and G0 charset of a cursor.
fn set_cursor_pen(out: &mut Out, cur: &Cursor<Cell>) {
    out.set_pen(&Pen::of(&cur.template));
    out.set_link(cur.template.hyperlink());
    if line_drawing(cur) {
        out.s.push_str("\x1b(0");
    }
}

fn line_drawing(cur: &Cursor<Cell>) -> bool {
    cur.charsets[CharsetIndex::G0] == StandardCharset::SpecialCharacterAndLineDrawing
}

/// The modes of §4.6 step 6 that differ from a reset terminal.
fn write_modes(out: &mut Out, mode: TermMode) {
    let on = [
        (TermMode::APP_CURSOR, "\x1b[?1h"),
        (TermMode::APP_KEYPAD, "\x1b="),
        (TermMode::BRACKETED_PASTE, "\x1b[?2004h"),
        (TermMode::MOUSE_REPORT_CLICK, "\x1b[?1000h"),
        (TermMode::MOUSE_DRAG, "\x1b[?1002h"),
        (TermMode::MOUSE_MOTION, "\x1b[?1003h"),
        (TermMode::SGR_MOUSE, "\x1b[?1006h"),
        (TermMode::UTF8_MOUSE, "\x1b[?1005h"),
        (TermMode::FOCUS_IN_OUT, "\x1b[?1004h"),
        (TermMode::INSERT, "\x1b[4h"),
        (TermMode::LINE_FEED_NEW_LINE, "\x1b[20h"),
    ];
    for (flag, seq) in on {
        if mode.contains(flag) {
            out.s.push_str(seq);
        }
    }
    // These three are on in a reset terminal.
    let off = [
        (TermMode::ALTERNATE_SCROLL, "\x1b[?1007l"),
        (TermMode::LINE_WRAP, "\x1b[?7l"),
        (TermMode::SHOW_CURSOR, "\x1b[?25l"),
    ];
    for (flag, seq) in off {
        if !mode.contains(flag) {
            out.s.push_str(seq);
        }
    }
}

/// DECSCUSR for a cursor style other than the default (steady block).
fn write_cursor_style(out: &mut Out, style: CursorStyle) {
    if style == CursorStyle::default() {
        return;
    }
    let steady = u8::from(!style.blinking);
    let code = match style.shape {
        CursorShape::Block => 1 + steady,
        CursorShape::Underline => 3 + steady,
        CursorShape::Beam => 5 + steady,
        CursorShape::HollowBlock | CursorShape::Hidden => return,
    };
    let _ = write!(out.s, "\x1b[{code} q");
}

// ------------------------------------------------------------------------------------------------
// The whole snapshot
// ------------------------------------------------------------------------------------------------

/// What the serializer needs besides the grids.
struct View {
    mode: TermMode,
    style: CursorStyle,
    top: usize,
    bottom: usize,
    max_lines: usize,
}

/// The receiver's state at the start of a history row; dropping the rows above it means
/// starting from this state.
struct Mark {
    at: usize,
    pen: Pen,
    link: Option<Hyperlink>,
}

struct Written {
    out: Out,
    marks: Vec<Mark>,
    history: usize,
    x: usize,
    y: usize,
}

fn write_alt(out: &mut Out, primary: &Grid<Cell>, alt: &Grid<Cell>) {
    // The primary cursor, pen and charset: xterm saves them at `?1049h` and restores them at
    // `?1049l`, which is where the prompt reappears when the fullscreen program exits.
    place_cursor(out, primary, &primary.cursor, None);
    set_cursor_pen(out, &primary.cursor);
    let g0 = line_drawing(&primary.cursor);
    let filled = out.pen.bg != default_bg();
    out.s.push_str("\x1b[?1049h");
    if g0 {
        out.s.push_str("\x1b(B");
    }
    out.set_pen(&Pen::plain());
    out.set_link(None);
    if filled {
        // The alternate screen was cleared with the pen's background.
        out.s.push_str("\x1b[2J");
    }
    let rows = alt.screen_lines();
    let mut continued = false;
    for r in 0..rows {
        let line = i32::try_from(r).unwrap_or(i32::MAX);
        let before = out.s.len();
        if !continued {
            out.cup(r + 1, 1);
        }
        let drawn = out.s.len();
        let next_wide = r + 1 < rows && starts_wide(alt, line + 1);
        continued = write_row(out, &alt[Line(line)], continued, next_wide);
        if out.s.len() == drawn {
            // Nothing on this row: drop its CUP.
            out.s.truncate(before);
        }
    }
}

fn write_screens(primary: &Grid<Cell>, alt: Option<&Grid<Cell>>, view: &View) -> Written {
    let rows = primary.screen_lines();
    let history = primary.history_size().min(view.max_lines);
    let first = -i32::try_from(history).unwrap_or(0);
    let last = i32::try_from(rows).unwrap_or(1) - 1;
    let mut out = Out::new();
    let mut marks = Vec::with_capacity(history + 1);
    let mut continued = false;
    for line in first..=last {
        if line <= 0 {
            marks.push(Mark {
                at: out.s.len(),
                pen: out.pen,
                link: out.link.clone(),
            });
        }
        let next_wide = line < last && starts_wide(primary, line + 1);
        let wrapped = write_row(&mut out, &primary[Line(line)], continued, next_wide);
        if !wrapped && line < last {
            out.newline();
        }
        continued = wrapped;
    }
    if let Some(alt) = alt {
        write_alt(&mut out, primary, alt);
    }
    let active = alt.unwrap_or(primary);
    if view.top < view.bottom && (view.top != 0 || view.bottom != rows) {
        let _ = write!(out.s, "\x1b[{};{}r", view.top + 1, view.bottom);
    }
    let origin = view.mode.contains(TermMode::ORIGIN);
    if origin {
        out.s.push_str("\x1b[?6h");
    }
    let top = origin.then_some(view.top);
    place_cursor(&mut out, active, &active.cursor, top);
    set_cursor_pen(&mut out, &active.cursor);
    write_modes(&mut out, view.mode);
    write_cursor_style(&mut out, view.style);
    Written {
        out,
        marks,
        history,
        x: active.cursor.point.column.0,
        y: usize::try_from(active.cursor.point.line.0).unwrap_or(0),
    }
}

/// Drop history rows from the top until the whole fits in `max_bytes`. Returns the bytes and the
/// number of history rows dropped; `None` when even the screen alone is too big.
fn fit(out: &str, marks: &[Mark], max_bytes: usize) -> Option<(String, usize)> {
    for (dropped, mark) in marks.iter().enumerate() {
        let rest = out.get(mark.at..)?;
        let mut start = Out::new();
        start.set_pen(&mark.pen);
        start.set_link(mark.link.clone());
        if start.s.len() + rest.len() <= max_bytes {
            start.s.push_str(rest);
            return Some((start.s, dropped));
        }
    }
    None
}

/// Serialize `term` (§4.6). The caller has applied pending synchronized-update bytes and runs
/// this inside `catch_unwind`. `margins` is the scroll region (top line, exclusive bottom).
///
/// While the alternate screen is active the primary grid is reached with the documented peek:
/// clone the alternate grid, swap, serialize, swap back and put the clone in place (the second
/// swap resets the alternate grid and its cursor).
pub(crate) fn serialize(
    term: &mut VtTerm,
    margins: (usize, usize),
    max_lines: usize,
    max_bytes: usize,
) -> Option<proto::Snapshot> {
    let cols = term.columns();
    let rows = term.screen_lines();
    let view = View {
        mode: *term.mode(),
        style: term.cursor_style(),
        top: margins.0,
        bottom: margins.1,
        max_lines,
    };
    let alt = view.mode.contains(TermMode::ALT_SCREEN);
    let written = if alt {
        let alt_grid = term.grid().clone();
        term.swap_alt();
        let written = write_screens(term.grid(), Some(&alt_grid), &view);
        term.swap_alt();
        *term.grid_mut() = alt_grid;
        written
    } else {
        write_screens(term.grid(), None, &view)
    };
    let (vt, dropped) = fit(&written.out.s, &written.marks, max_bytes)?;
    Some(proto::Snapshot {
        vt,
        cols: wire(cols),
        rows: wire(rows),
        alt,
        cursor: proto::Cursor {
            x: wire(written.x),
            y: wire(written.y),
            visible: view.mode.contains(TermMode::SHOW_CURSOR),
        },
        lines: written.history.saturating_sub(dropped),
    })
}

// ------------------------------------------------------------------------------------------------
// `termpocket-ptyd snapshot-file --in <raw file> --cols C --rows R [--lines N] [--resize CxR]`
// ------------------------------------------------------------------------------------------------

struct FileArgs {
    input: PathBuf,
    cols: u16,
    rows: u16,
    lines: usize,
    resize: Option<(u16, u16)>,
}

fn arg_value<'a>(it: &mut std::slice::Iter<'a, String>, name: &str) -> Result<&'a str, String> {
    it.next()
        .map(String::as_str)
        .ok_or_else(|| format!("{name} needs a value"))
}

fn parse_dim(v: &str, name: &str) -> Result<u16, String> {
    match v.trim().parse::<u16>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("{name}: not a size: {v}")),
    }
}

fn parse_file_args(args: &[String]) -> Result<FileArgs, String> {
    let mut input = None;
    let mut cols = None;
    let mut rows = None;
    let mut lines = HISTORY_LINES;
    let mut resize = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "snapshot-file" => {}
            "--in" => input = Some(PathBuf::from(arg_value(&mut it, arg)?)),
            "--cols" => cols = Some(parse_dim(arg_value(&mut it, arg)?, arg)?),
            "--rows" => rows = Some(parse_dim(arg_value(&mut it, arg)?, arg)?),
            "--lines" => {
                let v = arg_value(&mut it, arg)?;
                let n = v.trim().parse::<usize>();
                lines = n.map_err(|_| format!("--lines: not a number: {v}"))?;
            }
            "--resize" => {
                let v = arg_value(&mut it, arg)?;
                let Some((c, r)) = v.split_once(['x', 'X']) else {
                    return Err(format!("--resize: expected CxR, got {v}"));
                };
                resize = Some((parse_dim(c, arg)?, parse_dim(r, arg)?));
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(FileArgs {
        input: input.ok_or("--in is required")?,
        cols: cols.ok_or("--cols is required")?,
        rows: rows.ok_or("--rows is required")?,
        lines: lines.min(HISTORY_LINES),
        resize,
    })
}

fn report(msg: &str) {
    let _ = writeln!(std::io::stderr(), "snapshot-file: {msg}");
}

/// The `snapshot-file` subcommand: feed a raw output file (invalid UTF-8 becomes U+FFFD, as in
/// the session pipeline) into a fresh model, optionally resize it, and print
/// `{"seq":<decoded bytes>,"snapshot":{…}}` on one line. Exit code 0, 1 on failure, 2 on bad
/// arguments.
pub(crate) fn snapshot_file(args: &[String]) -> i32 {
    let opts = match parse_file_args(args) {
        Ok(o) => o,
        Err(e) => {
            report(&e);
            return 2;
        }
    };
    let raw = match std::fs::read(&opts.input) {
        Ok(b) => b,
        Err(e) => {
            report(&format!("cannot read {}: {e}", opts.input.display()));
            return 1;
        }
    };
    let text = String::from_utf8_lossy(&raw);
    let mut vt = Vt::new(opts.cols, opts.rows, HISTORY_LINES);
    vt.feed(text.as_bytes());
    if let Some((c, r)) = opts.resize {
        vt.resize(c, r);
    }
    let Some(snap) = vt.snapshot(opts.lines, MAX_VT_BYTES) else {
        report("no snapshot (the VT model failed or the screen exceeds the cap)");
        return 1;
    };
    let snap = match serde_json::to_value(snap) {
        Ok(v) => v,
        Err(e) => {
            report(&format!("cannot encode the snapshot: {e}"));
            return 1;
        }
    };
    let mut doc = Map::new();
    doc.insert("seq".to_owned(), Value::from(text.len()));
    doc.insert("snapshot".to_owned(), snap);
    let line = format!("{}\n", Value::Object(doc));
    let mut stdout = std::io::stdout().lock();
    if stdout.write_all(line.as_bytes()).is_err() || stdout.flush().is_err() {
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fed(cols: u16, rows: u16, chunks: &[&[u8]]) -> Vt {
        let mut vt = Vt::new(cols, rows, HISTORY_LINES);
        for chunk in chunks {
            vt.feed(chunk);
        }
        vt
    }

    fn norm(c: char) -> char {
        if c == '\t' {
            ' '
        } else {
            c
        }
    }

    fn cell_eq(a: &Cell, b: &Cell) -> bool {
        norm(a.c) == norm(b.c)
            && a.zerowidth().unwrap_or(&[]) == b.zerowidth().unwrap_or(&[])
            && a.fg == b.fg
            && a.bg == b.bg
            && a.flags == b.flags
            && a.underline_color() == b.underline_color()
            && a.hyperlink() == b.hyperlink()
    }

    fn row_text(grid: &Grid<Cell>, line: i32) -> String {
        let row = &grid[Line(line)];
        (0..grid.columns()).map(|c| row[Column(c)].c).collect()
    }

    /// The modes §4.6 step 6 reproduces, plus origin and the active screen.
    fn mode_mask() -> TermMode {
        TermMode::SHOW_CURSOR
            | TermMode::APP_CURSOR
            | TermMode::APP_KEYPAD
            | TermMode::MOUSE_REPORT_CLICK
            | TermMode::BRACKETED_PASTE
            | TermMode::SGR_MOUSE
            | TermMode::MOUSE_MOTION
            | TermMode::LINE_WRAP
            | TermMode::LINE_FEED_NEW_LINE
            | TermMode::ORIGIN
            | TermMode::INSERT
            | TermMode::FOCUS_IN_OUT
            | TermMode::ALT_SCREEN
            | TermMode::MOUSE_DRAG
            | TermMode::UTF8_MOUSE
            | TermMode::ALTERNATE_SCROLL
    }

    /// A and B agree on every line B has (B may hold fewer history lines), the cursor, the pen,
    /// the charset, the modes, the cursor style and the scroll region.
    fn assert_same(a: &Vt, b: &Vt, what: &str) {
        let (ta, tb) = (a.term().unwrap(), b.term().unwrap());
        assert_eq!(ta.columns(), tb.columns(), "{what}: columns");
        assert_eq!(ta.screen_lines(), tb.screen_lines(), "{what}: rows");
        let (ga, gb) = (ta.grid(), tb.grid());
        let hb = gb.history_size();
        assert!(hb <= ga.history_size(), "{what}: B has more history than A");
        let rows = i32::try_from(ta.screen_lines()).unwrap();
        for line in -i32::try_from(hb).unwrap()..rows {
            for col in 0..ta.columns() {
                let (ca, cb) = (&ga[Line(line)][Column(col)], &gb[Line(line)][Column(col)]);
                assert!(
                    cell_eq(ca, cb),
                    "{what}: cell {line},{col}: A {ca:?} B {cb:?}\nA: {:?}\nB: {:?}",
                    row_text(ga, line),
                    row_text(gb, line)
                );
            }
        }
        assert_eq!(ga.cursor.point, gb.cursor.point, "{what}: cursor");
        assert_eq!(
            ga.cursor.input_needs_wrap, gb.cursor.input_needs_wrap,
            "{what}: pending wrap"
        );
        assert!(
            Pen::of(&ga.cursor.template) == Pen::of(&gb.cursor.template),
            "{what}: pen {:?} vs {:?}",
            ga.cursor.template,
            gb.cursor.template
        );
        assert_eq!(
            ga.cursor.template.hyperlink(),
            gb.cursor.template.hyperlink(),
            "{what}: link"
        );
        let g0 = (line_drawing(&ga.cursor), line_drawing(&gb.cursor));
        assert_eq!(g0.0, g0.1, "{what}: G0");
        let (ma, mb) = (*ta.mode() & mode_mask(), *tb.mode() & mode_mask());
        assert_eq!(ma, mb, "{what}: modes");
        assert_eq!(ta.cursor_style(), tb.cursor_style(), "{what}: cursor style");
        assert_eq!(a.margins(), b.margins(), "{what}: scroll region");
    }

    /// Snapshot A, feed the `vt` into a fresh B of the snapshot's size.
    fn round_trip(a: &mut Vt, max_lines: usize, max_bytes: usize) -> (Vt, proto::Snapshot) {
        let snap = a.snapshot(max_lines, max_bytes).expect("snapshot");
        assert!(snap.vt.len() <= max_bytes);
        let mut b = Vt::new(snap.cols, snap.rows, HISTORY_LINES);
        b.feed(snap.vt.as_bytes());
        (b, snap)
    }

    /// The golden check of §11.2: A → snapshot → B, then compare A and B.
    fn check(a: &mut Vt, what: &str) -> (Vt, proto::Snapshot) {
        let (b, snap) = round_trip(a, HISTORY_LINES, MAX_VT_BYTES);
        assert_same(a, &b, what);
        let ta = a.term().unwrap();
        if !snap.alt {
            let hb = b.term().unwrap().grid().history_size();
            assert_eq!(hb, snap.lines, "{what}: lines");
            let ha = ta.grid().history_size();
            assert_eq!(snap.lines, ha, "{what}: all history kept");
        }
        let cursor = ta.grid().cursor.point;
        let x = cursor.column.0;
        assert_eq!(usize::from(snap.cursor.x), x, "{what}: cursor x");
        let y = usize::try_from(cursor.line.0).unwrap();
        assert_eq!(usize::from(snap.cursor.y), y, "{what}: cursor y");
        let visible = ta.mode().contains(TermMode::SHOW_CURSOR);
        assert_eq!(snap.cursor.visible, visible, "{what}: visible");
        assert_eq!(snap.alt, ta.mode().contains(TermMode::ALT_SCREEN));
        (b, snap)
    }

    #[test]
    fn reset_preamble_bytes() {
        assert_eq!(
            reset_preamble(),
            "\x1b[?1049l\x1b[?1l\x1b>\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\
             \x1b[?1004l\x1b[r\x1b[0m\x1b[?25h"
        );
    }

    #[test]
    fn plain_lines() {
        let mut a = fed(80, 24, &[b"hello\r\nworld\r\n$ "]);
        let (_, snap) = check(&mut a, "plain");
        assert!(snap.vt.starts_with("hello\r\nworld\r\n$\r\n"));
        assert_eq!((snap.cursor.x, snap.cursor.y, snap.lines), (2, 2, 0));
    }

    #[test]
    fn history_scrolls_into_b() {
        let text: String = (0..100).map(|i| format!("line {i}\r\n")).collect();
        let mut a = fed(40, 10, &[text.as_bytes()]);
        let (_, snap) = check(&mut a, "history");
        assert_eq!(snap.lines, 91);
    }

    #[test]
    fn every_sgr_form() {
        let s = "\x1b[1mB\x1b[2mD\x1b[22m\x1b[3mI\x1b[23m\x1b[4mU\x1b[4:2mW\x1b[4:3mC\x1b[4:4mO\
                 \x1b[4:5mA\x1b[24m\x1b[7mR\x1b[27m\x1b[8mH\x1b[28m\x1b[9mS\x1b[29m\
                 \x1b[31;42mrg\x1b[91;102mRG\x1b[39;49m\x1b[58:2::1:2:3;4mu\x1b[59;24m\
                 \x1b[58;5;9;4mx\x1b[0m \x1b[1;3;4;7;9;35;44mall\x1b[22;23mpart\x1b[0m\r\n\
                 \x1b[44mbg to the end\x1b[K\r\n\x1b[0mnext\r\n\x1b[1;35;44m";
        let mut a = fed(60, 8, &[s.as_bytes()]);
        let (_, snap) = check(&mut a, "sgr");
        assert!(snap.vt.contains("\x1b[K"), "{:?}", snap.vt);
    }

    #[test]
    fn palette_and_truecolor() {
        let mut s = String::new();
        for i in 0..=255u16 {
            if i % 32 == 0 {
                s.push_str("\r\n");
            }
            s.push_str(&format!("\x1b[38;5;{i}m#\x1b[48;5;{}m.", 255 - i));
        }
        s.push_str("\x1b[0m\r\n");
        for i in 0..64u16 {
            let (r, g) = (i * 4, 255 - i * 4);
            s.push_str(&format!("\x1b[38;2;{r};{g};{i}m@\x1b[48;2;1;2;{i}m "));
        }
        s.push_str("\x1b[0m\r\n$ ");
        let mut a = fed(80, 24, &[s.as_bytes()]);
        check(&mut a, "colours");
    }

    #[test]
    fn wide_combining_and_width_resync() {
        let s = "中文字\r\ne\u{301}a\u{308}o\r\n😀👍🏽\r\n👨\u{200d}👩\u{200d}👧\r\n\
                 \u{1F90C}\u{1FA77}x\r\naaaaaaaa中b\r\naaaaaaaaa中\r\n$ ";
        let mut a = fed(10, 8, &[s.as_bytes()]);
        let (_, snap) = check(&mut a, "unicode");
        // CHA after every character xterm.js may count differently ...
        assert!(snap.vt.contains("中\x1b[3G文\x1b[5G字\x1b[7G"));
        assert!(snap.vt.contains("\u{1F90C}\x1b[3G\u{1FA77}\x1b[5Gx"));
        // ... but never past the last column: a wide character ending there keeps the wrap.
        assert!(snap.vt.contains("aaaaaaaa中b"), "{:?}", snap.vt);
    }

    #[test]
    fn alt_screen_keeps_the_primary_cursor() {
        let mut s: String = (0..30).map(|i| format!("p{i}\r\n")).collect();
        s.push_str("\x1b[33mprompt$ \x1b(0");
        s.push_str("\x1b[?1049h\x1b[H\x1b[2J\x1b[1;1Hvim\x1b[5;3Hline\x1b[10;1H~\x1b[3;7H");
        let mut a = fed(40, 10, &[s.as_bytes()]);
        let (mut b, snap) = check(&mut a, "alt");
        assert!(snap.alt);
        assert!(snap.vt.contains("\x1b[?1049h"));
        // Leaving the alternate screen lands on the same primary position, pen and charset.
        a.feed(b"\x1b[?1049l");
        b.feed(b"\x1b[?1049l");
        assert_same(&a, &b, "alt exit");
        let primary = a.term().unwrap().grid().cursor.point;
        assert_eq!((primary.line.0, primary.column.0), (9, 8));
    }

    #[test]
    fn alt_screen_cleared_with_a_background() {
        let s = "before\r\n\x1b[44m\x1b[?1049h\x1b[2;2Hx\x1b[4;1H\x1b[0m";
        let mut a = fed(20, 6, &[s.as_bytes()]);
        let (mut b, _) = check(&mut a, "alt bg");
        a.feed(b"\x1b[?1049lafter");
        b.feed(b"\x1b[?1049lafter");
        assert_same(&a, &b, "alt bg exit");
    }

    #[test]
    fn soft_wrap_and_reflow() {
        let s = format!("start\r\n{}\r\n$ ", "x".repeat(200));
        let mut a = fed(120, 10, &[s.as_bytes()]);
        check(&mut a, "wrap at 120");
        a.resize(80, 10);
        check(&mut a, "reflow to 80");
        a.resize(50, 6);
        check(&mut a, "reflow to 50x6");
    }

    #[test]
    fn scroll_region_with_origin_mode() {
        let mut s: String = (0..20).map(|i| format!("row {i}\r\n")).collect();
        s.push_str("\x1b[3;9r\x1b[?6h\x1b[2;5Hin region\r\nmore");
        let mut a = fed(40, 12, &[s.as_bytes()]);
        let (_, snap) = check(&mut a, "region");
        assert!(snap.vt.contains("\x1b[3;9r\x1b[?6h\x1b[3;5H"));
    }

    #[test]
    fn pending_wrap_at_the_last_column() {
        let mut a = fed(10, 4, &[b"0123456789"]);
        check(&mut a, "pending wrap");
        a.feed("\x1b[4;1Habcdefgh\x1b[31m中".as_bytes());
        check(&mut a, "pending wrap after a wide character");
    }

    #[test]
    fn dec_line_drawing() {
        let s = "\x1b(0lqqk\r\nx  x\r\nmqqj\x1b(B ok\r\n\x1b(0";
        let mut a = fed(20, 5, &[s.as_bytes()]);
        let (_, snap) = check(&mut a, "line drawing");
        assert!(snap.vt.starts_with("┌\x1b[2G─\x1b[3G─\x1b[4G┐"));
        assert!(snap.vt.ends_with("\x1b(0"), "{:?}", snap.vt);
    }

    #[test]
    fn modes_and_cursor_style() {
        let s = "\x1b[?1h\x1b=\x1b[?2004h\x1b[?1002h\x1b[?1006h\x1b[?1004h\x1b[?25l\x1b[5 q\
                 \x1b[4h\x1b[?7l\x1b[?1007lx";
        let mut a = fed(20, 5, &[s.as_bytes()]);
        check(&mut a, "modes 1");
        let s = "\x1b[?1000h\x1b[?1005h\x1b[20h\x1b[4 q";
        let mut a = fed(20, 5, &[s.as_bytes()]);
        check(&mut a, "modes 2");
        let mut a = fed(20, 5, &[b"\x1b[?1003h\x1b[?12h"]);
        check(&mut a, "modes 3");
    }

    #[test]
    fn hyperlinks() {
        let s = "see \x1b]8;id=a1;https://pc.example.com/x\x1b\\link\x1b]8;;\x1b\\ and \
                 \x1b]8;;https://pc.example.com/y\x07auto\x1b]8;;\x07 end\r\n\
                 \x1b]8;id=open;https://pc.example.com/z\x1b\\open";
        let mut a = fed(60, 5, &[s.as_bytes()]);
        let (_, snap) = check(&mut a, "osc 8");
        assert!(snap
            .vt
            .contains("\x1b]8;id=a1;https://pc.example.com/x\x1b\\link"));
    }

    fn claude_classic() -> String {
        let mut s = String::new();
        s.push_str("\x1b[38;2;215;119;87m✻\x1b[39m Welcome to Claude Code\r\n\r\n");
        s.push_str("> fix the bug\r\n\r\n");
        s.push_str("\x1b[32m⏺\x1b[39m Update(src/a.js)\r\n");
        s.push_str("  ⎿  Updated \x1b[1msrc/a.js\x1b[22m with 1 addition\r\n");
        s.push_str("      \x1b[48;2;2;40;0m\x1b[32m+ const x = 1;\x1b[K\x1b[0m\r\n");
        s.push_str("      \x1b[48;2;61;1;0m\x1b[31m- const x = 0;\x1b[K\x1b[0m\r\n");
        s.push_str("✻ Thinking… (0s)\r\n\x1b[2m  esc to interrupt\x1b[22m\r\n");
        for i in 1..8 {
            s.push_str("\x1b[1A\x1b[2K\x1b[1A\x1b[2K\r");
            s.push_str(&format!(
                "\x1b[38;5;174m✻\x1b[39m Thinking… ({i}s)\r\n\x1b[2m  esc to interrupt\x1b[22m\r\n"
            ));
        }
        s.push_str("\x1b[2K> ");
        s
    }

    #[test]
    fn claude_classic_renderer() {
        let s = claude_classic();
        let mut a = fed(60, 12, &[s.as_bytes()]);
        check(&mut a, "claude classic");
        let mut small = fed(30, 6, &[s.as_bytes()]);
        check(&mut small, "claude classic, small");
    }

    #[test]
    fn claude_fullscreen_renderer_with_a_split_frame() {
        let setup = "$ claude\r\n\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[?2004h";
        let frame1 = "\x1b[?2026h\x1b[H\x1b[2J\x1b[38;5;208m╭────╮\x1b[2;1H│ hi │\
                      \x1b[3;1H╰────╯\x1b[0m\x1b[5;1H> \x1b[?2026l";
        let part1 = "\x1b[?2026h\x1b[H\x1b[2J\x1b[38;5;208m╭────╮\x1b[2;1H│ th";
        let part2 = "ere │\x1b[3;1H╰────╯\x1b[0m\x1b[5;1H> \x1b[?2026l";
        let chunks = [setup.as_bytes(), frame1.as_bytes(), part1.as_bytes()];
        let mut a = fed(30, 8, &chunks);
        check(&mut a, "fullscreen, frame open");
        a.feed(part2.as_bytes());
        check(&mut a, "fullscreen, frame closed");
    }

    #[test]
    fn history_is_capped_at_3000_lines() {
        let text: String = (0..3500).map(|i| format!("{i}\r\n")).collect();
        let mut a = fed(20, 5, &[text.as_bytes()]);
        let (_, snap) = check(&mut a, "3000 lines");
        assert_eq!(snap.lines, 3000);
        let (b, snap) = round_trip(&mut a, 100, MAX_VT_BYTES);
        assert_eq!(snap.lines, 100);
        assert_eq!(b.term().unwrap().grid().history_size(), 100);
        assert_same(&a, &b, "100 lines");
    }

    #[test]
    fn vt_is_capped_at_1_mib() {
        let mut s = String::new();
        for line in 0..2000u32 {
            for c in 0..80u32 {
                let (r, g, b) = (line % 256, (c * 3) % 256, (line + c) % 256);
                let ch = char::from(b'a' + u8::try_from(c % 26).unwrap());
                s.push_str(&format!("\x1b[38;2;{r};{g};{b}m{ch}"));
            }
        }
        let mut a = fed(80, 24, &[s.as_bytes()]);
        let history = a.term().unwrap().grid().history_size();
        let (b, snap) = round_trip(&mut a, HISTORY_LINES, MAX_VT_BYTES);
        assert!(snap.vt.len() <= MAX_VT_BYTES);
        let kept = snap.lines;
        assert!(kept > 0 && kept < history, "{kept} of {history}");
        assert_eq!(b.term().unwrap().grid().history_size(), snap.lines);
        assert_same(&a, &b, "1 MiB cap");
        // A screen that cannot fit at all: no snapshot.
        assert!(a.snapshot(HISTORY_LINES, 100).is_none());
    }

    #[test]
    fn panic_fallback_then_rebuild() {
        let ring = b"prompt$ echo hi\r\nhi\r\nprompt$ ";
        let mut a = fed(40, 5, &[ring]);
        a.set_test_panic();
        a.feed(b"more");
        assert!(a.poisoned());
        assert!(a.snapshot(HISTORY_LINES, MAX_VT_BYTES).is_none());
        assert!(a.rebuild(ring));
        let mut fresh = fed(40, 5, &[ring]);
        let (b, _) = check(&mut a, "rebuilt");
        assert_same(&fresh, &b, "rebuilt equals fresh");
        check(&mut fresh, "fresh");
    }

    #[test]
    fn wire_snapshot_has_the_section_3_4_shape() {
        let mut a = fed(80, 24, &[b"hello"]);
        let snap = a.snapshot(HISTORY_LINES, MAX_VT_BYTES).expect("snapshot");
        let v = serde_json::to_value(snap).unwrap();
        assert_eq!(v["cols"], 80);
        assert_eq!(v["rows"], 24);
        assert_eq!(v["alt"], Value::Bool(false));
        assert_eq!(v["lines"], 0);
        assert_eq!(v["cursor"]["x"], 5);
        assert_eq!(v["cursor"]["y"], 0);
        assert_eq!(v["cursor"]["visible"], Value::Bool(true));
        assert!(v["vt"].as_str().unwrap().starts_with("hello"));
    }

    #[test]
    fn coloured_erase_and_line_end() {
        let mut a = fed(10, 2, &[b"\x1b[44mab\x1b[K\x1b[0m\r\nc"]);
        let (_, snap) = check(&mut a, "erase");
        assert!(snap.vt.starts_with("\x1b[44mab\x1b[K\x1b[49m\r\nc"));
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn snapshot_file_args() {
        let args = strings(&["snapshot-file", "--in", "f", "--cols", "8", "--rows", "4"]);
        let o = parse_file_args(&args).unwrap();
        assert_eq!((o.cols, o.rows, o.resize), (8, 4, None));
        assert_eq!(o.lines, HISTORY_LINES);
        let mut more = args.clone();
        more.extend(strings(&["--resize", "40x10", "--lines", "5000"]));
        let o = parse_file_args(&more).unwrap();
        assert_eq!((o.lines, o.resize), (HISTORY_LINES, Some((40, 10))));
        let bad = |extra: &[&str]| {
            let mut v = args.clone();
            v.extend(strings(extra));
            parse_file_args(&v).is_err()
        };
        assert!(bad(&["--resize", "40"]));
        assert!(bad(&["--cols", "0"]));
        assert!(bad(&["--bogus"]));
        assert!(bad(&["--lines"]));
        assert!(parse_file_args(&args[..3]).is_err(), "no size");
    }

    #[test]
    fn snapshot_file_runs() {
        let name = format!("tp-ptyd-snapfile-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("raw.bin");
        std::fs::write(&input, b"hello \xff world\r\n").unwrap();
        let path = input.to_string_lossy().into_owned();
        let args = strings(&["--in", path.as_str(), "--cols", "40", "--rows", "5"]);
        assert_eq!(snapshot_file(&args), 0);
        let mut resized = args.clone();
        resized.extend(strings(&["--resize", "30x4"]));
        assert_eq!(snapshot_file(&resized), 0);
        let missing = strings(&["--in", "/no/such/file", "--cols", "40", "--rows", "5"]);
        assert_eq!(snapshot_file(&missing), 1);
        assert_eq!(snapshot_file(&strings(&["--cols"])), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
