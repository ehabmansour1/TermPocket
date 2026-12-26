//! The `seed` of a v2 spawn (handoff, C8.6): another terminal's last output, shown above the new
//! shell's own, then the `seedMarker` line. The seed comes from another computer, so it is
//! sanitized first: nothing in it may make the UI's emulator (or ptyd's own VT) answer into the
//! new shell, reach the clipboard, or set this terminal's folder.
//!
//! Kept: text, C0 layout controls, CSI sequences that only draw (SGR, cursor moves, modes), OSC 0
//! and 2 (titles) and OSC 8 (links), and the two-character escapes. Removed: DCS, SOS, PM and APC
//! strings (DECRQSS, XTGETTCAP, kitty graphics), every other OSC (52 clipboard, 7/9/633 folders,
//! 4/10/11/12 colour queries), CSI queries and reports (`c` DA, `n` DSR, `R` CPR, `t` window
//! reports, DECRQM `$p`, XTVERSION `>q`, …), DECID (`ESC Z`), a lone BEL, every C1 control
//! (U+0080 to U+009F; the 8-bit CSI and OSC are written as `ESC [` and `ESC ]`), and any
//! unterminated or broken sequence.

/// `seed`: at most this many bytes of UTF-8 text.
pub(crate) const SEED_MAX: usize = 1024 * 1024;
/// `seedMarker`: at most this many characters.
const MARKER_MAX: usize = 200;
/// Closes a synchronized-output block (DEC 2026) the seed may have left open.
const SYNC_END: &str = "\x1b[?2026l";
/// After the restore preamble: the modes a seed may leave on that it does not reset (ptyd's own
/// snapshot can end with some of them). SI and G0/G1 ASCII, insert and LNM off, autowrap on,
/// origin mode off, the X10, UTF-8 and urxvt mouse off, alternate scroll on (its reset state).
const SEED_RESET: &str =
    "\x0f\x1b(B\x1b)B\x1b[4l\x1b[20l\x1b[?7h\x1b[?6l\x1b[?9l\x1b[?1005l\x1b[?1015l\x1b[?1007h";
/// Leaves the alternate screen (and brings back the main screen's cursor).
const ALT_END: &str = "\x1b[?1049l";
/// After ESC 8, which brings back the pen, the charsets and the hyperlink of the saved cursor:
/// SI, G0/G1 ASCII, the default pen, and no hyperlink (OSC 8 closed).
const PEN_RESET: &str = "\x0f\x1b(B\x1b)B\x1b[0m\x1b]8;;\x1b\\";

/// The reset after a seed or after a restored session's output: out of the alternate screen,
/// then the restore preamble and [`SEED_RESET`] between ESC 7 and ESC 8, so that the cursor stays
/// after the old output (`ESC[r` and `ESC[?6l` move it to the top), then [`PEN_RESET`]. An ESC 7
/// comes before leaving the alternate screen too: xterm.js brings back the saved cursor at
/// `ESC[?1049l` also on the main screen, and a view filled from a snapshot saved none (R3D1).
/// The saved cursor is each screen's own, so inside the alternate screen nothing changes.
pub(crate) fn restore_reset() -> String {
    let pre = crate::snapshot::reset_preamble();
    let rest = pre.strip_prefix(ALT_END).unwrap_or(pre);
    format!("\x1b7{ALT_END}\x1b7{rest}{SEED_RESET}\x1b8{PEN_RESET}")
}

const ESC: char = '\x1b';
const BEL: char = '\x07';
/// The 8-bit string terminator.
const ST8: char = '\u{9c}';

fn is_c1(c: char) -> bool {
    ('\u{80}'..='\u{9f}').contains(&c)
}

fn is_param(c: char) -> bool {
    ('\x30'..='\x3f').contains(&c)
}

fn is_intermediate(c: char) -> bool {
    ('\x20'..='\x2f').contains(&c)
}

fn is_final(c: char) -> bool {
    ('\x40'..='\x7e').contains(&c)
}

/// The sanitized seed (see the module text).
pub(crate) fn sanitize(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        i = match c {
            ESC => escape(&chars, i, &mut out),
            '\u{9b}' => csi(&chars, i + 1, &mut out),
            '\u{9d}' => osc(&chars, i + 1, &mut out),
            '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => skip_string(&chars, i + 1),
            BEL => i + 1,
            c if is_c1(c) => i + 1,
            c => {
                out.push(c);
                i + 1
            }
        };
    }
    out
}

/// An escape sequence at `start` (an ESC); returns the index after what it consumed.
fn escape(chars: &[char], start: usize, out: &mut String) -> usize {
    match chars.get(start + 1) {
        Some('[') => csi(chars, start + 2, out),
        Some(']') => osc(chars, start + 2, out),
        Some('P' | 'X' | '^' | '_') => skip_string(chars, start + 2),
        // DECID: answered like DA.
        Some('Z') => start + 2,
        Some(&c) if is_intermediate(c) => {
            let mut j = start + 1;
            while chars.get(j).is_some_and(|&c| is_intermediate(c)) {
                j += 1;
            }
            match chars.get(j) {
                Some(&f) if ('\x30'..='\x7e').contains(&f) => {
                    out.extend(chars.get(start..=j).unwrap_or_default());
                    j + 1
                }
                // Unterminated: dropped; whatever stopped it is read next.
                _ => j,
            }
        }
        Some(&c) if ('\x30'..='\x7e').contains(&c) => {
            out.push(ESC);
            out.push(c);
            start + 2
        }
        // A lone ESC (at the end, or before a control character): dropped.
        _ => start + 1,
    }
}

/// Is this CSI a query (the emulator would answer it) or a report (an answer)?
fn csi_is_query(params: &str, inter: &str, fin: char) -> bool {
    let private = params.chars().next().filter(|c| ('<'..='?').contains(c));
    match fin {
        // DA1/DA2/DA3 and their answers, DSR requests, window reports, a cursor position report.
        'c' | 'n' | 't' | 'R' => true,
        // DECRQM (`CSI ? Ps $ p`, `CSI Ps $ p`).
        'p' => inter.contains('$'),
        // DECRPM answers, DECRQCRA checksums.
        'y' => inter.contains('$') || inter.contains('*'),
        // XTVERSION.
        'q' => private == Some('>'),
        // XTSMGRAPHICS, the kitty keyboard query.
        'S' | 'u' => private == Some('?'),
        // DECREQTPARM.
        'x' => inter.is_empty() && private.is_none(),
        _ => false,
    }
}

/// A CSI sequence whose parameters start at `from`. Kept (as `ESC [`, also for the 8-bit CSI)
/// unless it is a query or a report; an unterminated or broken one is dropped.
fn csi(chars: &[char], from: usize, out: &mut String) -> usize {
    let mut j = from;
    let mut params = String::new();
    while let Some(&c) = chars.get(j).filter(|&&c| is_param(c)) {
        params.push(c);
        j += 1;
    }
    let mut inter = String::new();
    while let Some(&c) = chars.get(j).filter(|&&c| is_intermediate(c)) {
        inter.push(c);
        j += 1;
    }
    let Some(&fin) = chars.get(j) else {
        return j;
    };
    if !is_final(fin) {
        // Broken: dropped; the character that broke it is read next.
        return j;
    }
    if !csi_is_query(&params, &inter, fin) {
        out.push_str("\x1b[");
        out.push_str(&params);
        out.push_str(&inter);
        out.push(fin);
    }
    j + 1
}

/// An OSC string whose body starts at `from`, up to BEL or ST. Only OSC 0, 2 and 8 are kept
/// (as `ESC ]`); an unterminated or aborted one is dropped.
fn osc(chars: &[char], from: usize, out: &mut String) -> usize {
    let mut j = from;
    let (body_end, end) = loop {
        match chars.get(j) {
            None => return j,
            Some(&BEL) | Some(&ST8) => break (j, j + 1),
            Some(&ESC) if chars.get(j + 1) == Some(&'\\') => break (j, j + 2),
            // ESC, CAN, SUB or a C1 control abort the string; that character is read next.
            Some(&c) if c == ESC || c == '\x18' || c == '\x1a' || is_c1(c) => return j,
            Some(_) => j += 1,
        }
    };
    let body: String = chars
        .get(from..body_end)
        .unwrap_or_default()
        .iter()
        .collect();
    let number = body.split(';').next().unwrap_or("");
    if matches!(number, "0" | "2" | "8") {
        out.push_str("\x1b]");
        out.push_str(&body);
        // The 8-bit ST is written as ESC \ .
        if chars.get(body_end) == Some(&BEL) {
            out.push(BEL);
        } else {
            out.push_str("\x1b\\");
        }
    }
    end
}

/// A DCS, SOS, PM or APC string from `from`: dropped up to and including its ST (or to the end).
fn skip_string(chars: &[char], from: usize) -> usize {
    let mut j = from;
    while let Some(&c) = chars.get(j) {
        if c == ST8 {
            return j + 1;
        }
        if c == ESC && chars.get(j + 1) == Some(&'\\') {
            return j + 2;
        }
        j += 1;
    }
    j
}

/// `seedMarker`: control characters removed, at most 200 characters.
pub(crate) fn clean_marker(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(MARKER_MAX)
        .collect()
}

/// The end (the index after it) of the escape sequence at `i` (an ESC) of a sanitized seed, with
/// its parameters and final character when it is a CSI.
fn seq_at(chars: &[char], i: usize) -> (usize, Option<(String, char)>) {
    match chars.get(i + 1) {
        Some('[') => {
            let mut j = i + 2;
            let mut params = String::new();
            while let Some(&c) = chars.get(j).filter(|&&c| is_param(c) || is_intermediate(c)) {
                params.push(c);
                j += 1;
            }
            match chars.get(j) {
                Some(&f) => (j + 1, Some((params, f))),
                None => (j, None),
            }
        }
        Some(']') => {
            let mut j = i + 2;
            while let Some(&c) = chars.get(j) {
                if c == BEL {
                    return (j + 1, None);
                }
                if c == ESC && chars.get(j + 1) == Some(&'\\') {
                    return (j + 2, None);
                }
                j += 1;
            }
            (j, None)
        }
        Some(&c) if is_intermediate(c) => {
            let mut j = i + 1;
            while chars.get(j).is_some_and(|&c| is_intermediate(c)) {
                j += 1;
            }
            match chars.get(j) {
                Some(_) => (j + 1, None),
                None => (j, None),
            }
        }
        Some(_) => (i + 2, None),
        None => (i + 1, None),
    }
}

/// A sanitized seed without its tail when that tail places the cursor (R3D2). ptyd's snapshot
/// ends with the blank rows under the prompt and a CUP to the cursor there: in a terminal of
/// another height that row is wrong, and the marker and the new shell would be drawn over the
/// seed's last lines. Cut after the last character drawn on the main screen, the cursor stays at
/// the end of the seed's last written row. What the seed draws on the alternate screen goes too,
/// with the pen and modes after it: the reset after the seed leaves that screen and resets them.
fn cut_cursor_tail(s: &str) -> &str {
    let chars: Vec<char> = s.chars().collect();
    let (mut at, mut drawn) = (0usize, 0usize);
    let (mut placed, mut alt) = (false, false);
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        if c == ESC {
            let (end, csi) = seq_at(&chars, i);
            if let Some((params, f)) = csi {
                match (params.as_str(), f) {
                    ("?1049" | "?1047" | "?47", 'h') => {
                        alt = true;
                        placed = true;
                    }
                    ("?1049" | "?1047" | "?47", 'l') => alt = false,
                    (p, 'H' | 'f' | 'd') if !p.starts_with('?') => placed = true,
                    _ => {}
                }
            }
            let seq = chars.get(i..end).unwrap_or_default();
            at += seq.iter().map(|c| c.len_utf8()).sum::<usize>();
            i = end;
            continue;
        }
        at += c.len_utf8();
        if !alt && !c.is_control() {
            drawn = at;
            placed = false;
        }
        i += 1;
    }
    if placed || alt {
        return s.get(..drawn).unwrap_or(s);
    }
    s
}

/// What a v2 spawn pushes before the shell's first output: the sanitized seed (without a tail
/// that places the cursor, [`cut_cursor_tail`]), a reset of the modes it may have left on, the
/// marker on its own dim line (when there is one), then `pad` blank lines (they push the seed
/// into the scrollback before a first `ESC[2J` of the shell or ConPTY, as the restore marker
/// does). Empty when there is neither a seed nor a marker.
pub(crate) fn seed_text(seed: &str, marker: &str, pad: u16) -> String {
    if seed.is_empty() && marker.is_empty() {
        return String::new();
    }
    let clean = sanitize(seed);
    let mut out = cut_cursor_tail(&clean).to_string();
    out.push_str(SYNC_END);
    out.push_str(&restore_reset());
    out.push_str("\r\n");
    if !marker.is_empty() {
        out.push_str("\x1b[2m");
        out.push_str(marker);
        out.push_str("\x1b[22m\r\n");
    }
    for _ in 0..pad.min(500) {
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizer_drops_queries_and_keeps_drawing() {
        // DA1, DA2, DSR/CPR, DECRQM, XTVERSION, window reports: removed.
        assert_eq!(sanitize("a\x1b[cb\x1b[>0cc\x1b[6nd\x1b[5ne"), "abcde");
        assert_eq!(
            sanitize("\x1b[?2004$p\x1b[4$p\x1b[>0q\x1b[18t\x1b[14tx"),
            "x"
        );
        assert_eq!(sanitize("\x1b[12;40Ry"), "y", "a cursor position report");
        // DECRQSS (a DCS), XTGETTCAP, an APC: removed up to their ST.
        assert_eq!(sanitize("a\x1bP$qm\x1b\\b"), "ab");
        assert_eq!(sanitize("a\x1bP+q544e\x1b\\b"), "ab");
        assert_eq!(sanitize("a\x1b_Gf=1;AAAA\x1b\\b"), "ab");
        // OSC 52 (clipboard), OSC 7 (folder), a colour query: removed; BEL or ST end them.
        assert_eq!(sanitize("a\x1b]52;c;aGVsbG8=\x07b"), "ab");
        assert_eq!(sanitize("a\x1b]7;file:///etc\x1b\\b"), "ab");
        assert_eq!(sanitize("a\x1b]11;?\x07b"), "ab");
        assert_eq!(sanitize("\x1b]633;P;Cwd=/x\x07\x1b]9;9;C:\\x\x07z"), "z");
        // OSC 0, 2 and 8 stay as they are; SGR, cursor moves and modes too.
        for kept in [
            "\x1b]0;one\x07",
            "\x1b]2;two\x1b\\",
            "\x1b]8;;https://pc.example.com/\x07link\x1b]8;;\x07",
            "\x1b[1;31mred\x1b[0m\x1b[2J\x1b[H",
            "\x1b[?25l\x1b[?1049h\x1b[3;7r",
            "\x1b(B\x1b7\x1b8",
            "line\r\n\ttab\x08",
        ] {
            assert_eq!(sanitize(kept), kept);
        }
        // A lone BEL and DECID: removed; other text kept.
        assert_eq!(
            sanitize("ding\x07\x1bZ \u{2500}\u{e9}"),
            "ding \u{2500}\u{e9}"
        );
    }

    #[test]
    fn sanitizer_handles_8bit_and_broken_sequences() {
        // C1 forms: CSI kept as ESC [, queries dropped, OSC 52 and DCS dropped.
        assert_eq!(sanitize("\u{9b}1mA\u{9b}c"), "\x1b[1mA");
        assert_eq!(sanitize("a\u{9d}52;c;eA==\u{9c}b\u{90}$qm\u{9c}c"), "abc");
        assert_eq!(sanitize("\u{9d}2;t\u{9c}"), "\x1b]2;t\x1b\\");
        assert_eq!(sanitize("x\u{85}y"), "xy", "other C1 controls go");
        // Unterminated at the end: dropped.
        for cut in [
            "a\x1b[12;3",
            "a\x1b]52;c;abc",
            "a\x1bP$q",
            "a\x1b",
            "a\x1b(",
        ] {
            assert_eq!(sanitize(cut), "a", "{cut:?}");
        }
        // An OSC aborted by ESC: dropped, the next sequence still read.
        assert_eq!(sanitize("\x1b]2;x\x1b[cq\x1b[0m"), "q\x1b[0m");
        // A CSI broken by a control character: dropped, the character kept.
        assert_eq!(sanitize("\x1b[1\r\nz"), "\r\nz");
        // Nothing is left that a terminal answers.
        let mixed = "\x1b[c\x1b[6n\x1bP$qm\x1b\\\x1b]52;c;x\x07\x1b]4;1;?\x07\x1b[?996n";
        assert_eq!(sanitize(mixed), "");
    }

    #[test]
    fn seed_text_order_and_marker() {
        assert_eq!(seed_text("", "", 30), "");
        let pre = restore_reset();
        let full = crate::snapshot::reset_preamble();
        let rest = full.replace("\x1b[?1049l", "");
        let modes = format!("\x1b7\x1b[?1049l\x1b7{rest}{SEED_RESET}\x1b8");
        assert_eq!(pre, format!("{modes}\x0f\x1b(B\x1b)B\x1b[0m\x1b]8;;\x1b\\"));
        let marker = "\u{2500}\u{2500} Continued from PC at 14:05 \u{2500}\u{2500}";
        let t = seed_text("old\x1b[c\r\n", marker, 2);
        let want = format!("old\r\n\x1b[?2026l{pre}\r\n\x1b[2m{marker}\x1b[22m\r\n\r\n\r\n");
        assert_eq!(t, want);
        assert_eq!(seed_text("x", "", 0), format!("x\x1b[?2026l{pre}\r\n"));
        assert_eq!(clean_marker("a\x1b[2Jb\r\nc"), "a[2Jbc");
        assert_eq!(clean_marker(&"m".repeat(300)).chars().count(), MARKER_MAX);
    }

    #[test]
    fn modes_of_the_seed_stop_at_the_marker() {
        // A seed ending in line drawing, insert mode, LNM, no autowrap, no alternate scroll and
        // the UTF-8 mouse (ptyd's own snapshot writes these); then the new shell's prompt.
        let modes = [
            "\x1b(0",
            "\x1b[4h",
            "\x1b[20h",
            "\x1b[?7l",
            "\x1b[?1007l",
            "\x1b[?1005h",
        ];
        // … and an OSC 8 link it never closes (R2D5): the marker and the shell are no link.
        let seed = format!("old{}\x1b]8;;https://x\x1b\\", modes.concat());
        let mut vt = crate::vt::Vt::new(80, 24, 100);
        vt.feed(seed_text(&seed, "-- marker --", 0).as_bytes());
        vt.feed(b"query");
        let snap = vt.snapshot(100, 1 << 20).unwrap();
        assert!(snap.vt.contains("-- marker --"), "{:?}", snap.vt);
        assert!(snap.vt.contains("query"), "{:?}", snap.vt);
        for mode in modes {
            assert!(!snap.vt.contains(mode), "{mode:?} in {:?}", snap.vt);
        }
        assert!(!snap.vt.contains("https://x"), "{:?}", snap.vt);
    }

    /// R2D4: the marker comes right after the seed's last line (the reset keeps the cursor
    /// there), and the shell's first clear keeps the seed in the history.
    #[test]
    fn the_marker_follows_the_seed() {
        let rows: u16 = 24;
        let lines: Vec<String> = (0..rows + 10).map(|i| format!("line {i}")).collect();
        let mut vt = crate::vt::Vt::new(80, rows, 1000);
        let text = seed_text(&lines.join("\r\n"), "-- marker --", rows);
        vt.feed(text.as_bytes());
        vt.feed(b"\x1b[2J");
        let snap = vt.snapshot(1000, 1 << 20).unwrap();
        let last = format!("line {}", rows + 9);
        let a = snap.vt.find(&last).unwrap();
        let b = snap.vt.find("-- marker --").unwrap();
        assert!(a < b, "{:?}", snap.vt);
        let between = &snap.vt[a + last.len()..b];
        assert!(!between.contains("line"), "{between:?}");
        assert_eq!(between.matches("\r\n").count(), 1, "{between:?}");
    }

    /// R3D2: a seed's tail that places the cursor goes; text after a cursor move, or a tail
    /// without one, stays; what is drawn on the alternate screen goes with it.
    #[test]
    fn a_tail_that_places_the_cursor_is_cut() {
        assert_eq!(
            cut_cursor_tail("a\r\nb\r\n\r\n\x1b[2;2H\x1b[?25h"),
            "a\r\nb"
        );
        assert_eq!(cut_cursor_tail("a\x1b[5;1Hb\x1b[0m"), "a\x1b[5;1Hb\x1b[0m");
        assert_eq!(cut_cursor_tail("a\r\n\r\n\x1b[0m"), "a\r\n\r\n\x1b[0m");
        let alt = "a\r\nb\x1b[2;2H\x1b[?1049h\x1b[1;1Hvim\x1b[1;4H";
        assert_eq!(cut_cursor_tail(alt), "a\r\nb");
        let title = "\x1b]2;t\u{e9}\x07x\u{2500}\x1b[1;1H";
        assert_eq!(cut_cursor_tail(title), "\x1b]2;t\u{e9}\x07x\u{2500}");
        assert_eq!(cut_cursor_tail(""), "");
    }

    /// R3D2: a snapshot taken at 30 rows seeds a taller terminal: the marker comes right after
    /// the seed's last line, and no line of the seed is drawn over.
    #[test]
    fn a_seed_from_a_smaller_screen_keeps_its_last_lines() {
        let mut source = crate::vt::Vt::new(80, 30, 1000);
        let lines: Vec<String> = (0..40).map(|i| format!("line {i}")).collect();
        source.feed(lines.join("\r\n").as_bytes());
        let seed = source.snapshot(1000, 1 << 20).unwrap().vt;
        let mut vt = crate::vt::Vt::new(80, 45, 1000);
        vt.feed(seed_text(&seed, "-- marker --", 0).as_bytes());
        let snap = vt.snapshot(1000, 1 << 20).unwrap();
        for i in [0, 29, 30, 39] {
            let line = format!("line {i}");
            assert!(snap.vt.contains(&line), "{line} in {:?}", snap.vt);
        }
        let a = snap.vt.find("line 39").unwrap();
        let b = snap.vt.find("-- marker --").unwrap();
        assert!(a < b, "{:?}", snap.vt);
        let between = &snap.vt[a + "line 39".len()..b];
        assert!(!between.contains("line"), "{between:?}");
        assert_eq!(between.matches("\r\n").count(), 1, "{between:?}");
    }
}
