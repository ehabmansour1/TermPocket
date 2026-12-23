//! The sniffer (spec §4.7): a second `vte` parser over a session's output that reports what the
//! session pipeline acts on: OSC 0/2 titles, the folder from OSC 7 / 9;9 / 633;P;Cwd, a BEL
//! outside OSC strings (attention) and DEC 2026 synchronized-update blocks.
//!
//! It keeps its own parser state, so an escape sequence split across two reads is still seen.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::time::{Duration, Instant};

use alacritty_terminal::vte::{Params, Parser, Perform};

use crate::vt::OscGuard;

/// The longest title kept, in UTF-16 units (cut between characters).
const MAX_TITLE_UNITS: usize = 200;
/// The longest folder accepted (bytes); Windows paths stop at 32 767 UTF-16 units.
const MAX_CWD: usize = 32 * 1024;
/// How long a DEC 2026 block stays open without its end: the VT model (vte's processor) releases
/// the held bytes after the same 150 ms.
const SYNC_TIMEOUT: Duration = Duration::from_millis(150);

/// What one `feed` saw. `title` / `cwd`: the last ones in the bytes; `title` is `Some(None)` for
/// an empty OSC 0/2 (a clear) and holds the cleaned text ([`clean_title`]). `bell`: a BEL outside
/// an OSC string. `sync_open`: a DEC 2026 block is open at the end of the bytes (the VT model
/// holds its bytes until it ends or times out). `sync_end`: a block ended (`CSI ? 2026 l`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SniffOut {
    pub title: Option<Option<String>>,
    pub cwd: Option<String>,
    pub bell: bool,
    pub sync_open: bool,
    pub sync_end: bool,
}

/// The parser and what it saw.
#[derive(Default)]
pub(crate) struct Sniffer {
    parser: Parser,
    guard: OscGuard,
    scan: Scan,
}

impl Sniffer {
    pub(crate) fn new() -> Sniffer {
        Sniffer::default()
    }

    /// Scan output bytes (in order, as read).
    pub(crate) fn feed(&mut self, b: &[u8]) -> SniffOut {
        self.feed_at(b, Instant::now())
    }

    fn feed_at(&mut self, b: &[u8], now: Instant) -> SniffOut {
        let scan = &mut self.scan;
        scan.out = SniffOut::default();
        scan.now = Some(now);
        // A block the VT model has timed out on is over: an app that died after `?2026h` must not
        // hold back every later byte of the session.
        let expired = |at: Instant| now.saturating_duration_since(at) >= SYNC_TIMEOUT;
        if scan.sync_at.is_some_and(expired) {
            scan.in_sync = false;
            scan.sync_at = None;
        }
        let parser = &mut self.parser;
        self.guard.feed(b, |part| parser.advance(scan, part));
        scan.out.sync_open = scan.in_sync;
        std::mem::take(&mut scan.out)
    }
}

#[derive(Default)]
struct Scan {
    in_sync: bool,
    /// When the open block began, or was extended by another `?2026h`.
    sync_at: Option<Instant>,
    /// The time of the current `feed`.
    now: Option<Instant>,
    out: SniffOut,
}

impl Perform for Scan {
    fn execute(&mut self, byte: u8) {
        if byte == 0x07 {
            self.out.bell = true;
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        let kind = match params.first() {
            Some(&kind) => kind,
            None => return,
        };
        let rest = |from: usize| join(params.get(from..).unwrap_or(&[]));
        match kind {
            b"0" | b"2" => self.out.title = Some(clean_title(&rest(1))),
            b"7" => {
                if let Some(cwd) = file_url_path(&rest(1)) {
                    self.out.cwd = Some(cwd);
                }
            }
            b"9" if params.get(1).is_some_and(|p| *p == b"9") => {
                if let Some(cwd) = conemu_path(&rest(2)) {
                    self.out.cwd = Some(cwd);
                }
            }
            b"633" if params.get(1).is_some_and(|p| *p == b"P") => {
                if let Some(cwd) = vscode_cwd(&rest(2)) {
                    self.out.cwd = Some(cwd);
                }
            }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore || intermediates != b"?" {
            return;
        }
        if !params.iter().any(|p| p.first() == Some(&2026)) {
            return;
        }
        match action {
            'h' => {
                self.in_sync = true;
                self.sync_at = self.now;
            }
            'l' => {
                self.in_sync = false;
                self.sync_at = None;
                self.out.sync_end = true;
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        // RIS ends any synchronized update.
        if byte == b'c' && intermediates.is_empty() {
            self.in_sync = false;
            self.sync_at = None;
        }
    }
}

/// OSC parameters from `parts` joined back with the `;` the parser split them on.
fn join(parts: &[&[u8]]) -> Vec<u8> {
    let mut v = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            v.push(b';');
        }
        v.extend_from_slice(p);
    }
    v
}

/// A title as shown (OSC 0/2), cleaned (title spec A.3): lossy UTF-8; C0/C1 controls and DEL
/// removed; BiDi controls removed (U+200D kept); whitespace collapsed and trimmed; one leading
/// status glyph and the space after it removed (a spinner such as `⠋` or `✳`); at most 200 UTF-16
/// units, never half a surrogate pair. None when nothing is left (a clear).
pub(crate) fn clean_title(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if c.is_control() || is_bidi_control(c) {
            continue;
        }
        // U+FEFF too, as JavaScript's `\s` (the Node host's cleanTitle).
        if c.is_whitespace() || c == '\u{FEFF}' {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(c);
    }
    let stripped = {
        let mut it = out.chars();
        match (it.next(), it.next()) {
            (Some(glyph), Some(' ')) if is_status_glyph(glyph) => Some(it.as_str().to_string()),
            _ => None,
        }
    };
    if let Some(rest) = stripped {
        out = rest;
    }
    let cut = cut_units(&out, MAX_TITLE_UNITS);
    (!cut.is_empty()).then_some(cut)
}

/// U+200E/F, U+202A–202E, U+2066–2069 and U+061C (U+200D, the joiner, stays).
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{061C}'
    )
}

/// What programs put in front of a title to show progress: Braille spinners, `✳` and the
/// `✢✶✻✽` family, geometric shapes, `*` and `>`.
fn is_status_glyph(c: char) -> bool {
    matches!(
        c,
        '\u{2800}'..='\u{28FF}'
            | '\u{25A0}'..='\u{25FF}'
            | '\u{2722}'
            | '\u{2733}'
            | '\u{2736}'
            | '\u{273B}'
            | '\u{273D}'
            | '*'
            | '>'
    )
}

/// The longest prefix of `s` of at most `max` UTF-16 units (whole characters), trimmed.
fn cut_units(s: &str, max: usize) -> String {
    let mut units = 0;
    let mut end = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > max {
            break;
        }
        end = i + c.len_utf8();
    }
    s[..end].trim_end().to_string()
}

/// A title the shell or ConPTY sets, which names no program: a drive path to an executable
/// (`C:\Windows\SYSTEM32\cmd.exe`, also behind a `Administrator: ` style prefix), or the shell's
/// own name. ConPTY sends these at start-up. Git Bash's prompt sets `$MSYSTEM:$PWD`
/// (`MINGW64:/c/Users/me`) at every prompt: that is the shell too.
pub(crate) fn is_shell_title(title: &str, shell: &str) -> bool {
    let path = match title.split_once(": ") {
        Some((who, rest)) if !who.contains(['\\', '/', ':']) && exe_path(rest) => rest,
        _ => title,
    };
    if exe_path(path) {
        return true;
    }
    let base = |s: &str| {
        let b = s.rsplit(['/', '\\']).next().unwrap_or(s).to_lowercase();
        match b.strip_suffix(".exe") {
            Some(stem) => stem.to_string(),
            None => b,
        }
    };
    if base(shell) == "bash" && msys_prompt_title(title) {
        return true;
    }
    !shell.is_empty() && base(path) == base(shell)
}

/// The MSYS2 environments of Git for Windows (`$MSYSTEM`).
const MSYSTEMS: [&str; 7] = [
    "MINGW64",
    "MINGW32",
    "UCRT64",
    "CLANG64",
    "CLANG32",
    "CLANGARM64",
    "MSYS",
];

/// `$MSYSTEM:$PWD`, the title Git Bash's prompt sets.
fn msys_prompt_title(title: &str) -> bool {
    let Some((system, dir)) = title.split_once(':') else {
        return false;
    };
    MSYSTEMS.contains(&system) && dir.starts_with(['/', '~'])
}

/// `^[A-Za-z]:\\.*\.(exe|com|cmd|bat)$`, the extension in any case.
fn exe_path(t: &str) -> bool {
    let b = t.as_bytes();
    if !(drive_at(b, 0) && b.get(2) == Some(&b'\\')) {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    [".exe", ".com", ".cmd", ".bat"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `%XX` decoding; a `%` without two hex digits stays as is.
fn percent_decode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while let Some(&b) = s.get(i) {
        if b == b'%' {
            let hi = s.get(i + 1).copied().and_then(hex);
            let lo = s.get(i + 2).copied().and_then(hex);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(b);
        i += 1;
    }
    out
}

/// A usable folder: valid UTF-8, not empty, not absurdly long, absolute (`/…`, `C:\…`, `C:/…`).
/// `/C:/x` (a Windows path in URL form) becomes `C:\x`.
///
/// A network path (`\\host\share`, `//host/share`) is refused: any program's output can name a
/// folder here, and restoring a session into a share (or only testing that it exists) makes
/// Windows authenticate to that host.
fn folder(bytes: Vec<u8>) -> Option<String> {
    if bytes.is_empty() || bytes.len() > MAX_CWD || bytes.contains(&0) {
        return None;
    }
    let path = String::from_utf8(bytes).ok()?;
    let b = path.as_bytes();
    let slash = b.first() == Some(&b'/');
    if slash && drive_at(b, 1) && (b.len() == 3 || b.get(3) == Some(&b'/')) {
        let mut win = path.get(1..)?.replace('/', "\\");
        if win.len() == 2 {
            win.push('\\');
        }
        return Some(win);
    }
    let rooted = slash && !sep_at(b, 1);
    let drive = drive_at(b, 0) && sep_at(b, 2);
    (rooted || drive).then_some(path)
}

/// `b[i]` is a drive letter and `b[i + 1]` a colon.
fn drive_at(b: &[u8], i: usize) -> bool {
    b.get(i).is_some_and(u8::is_ascii_alphabetic) && b.get(i + 1) == Some(&b':')
}

/// `b[i]` is a path separator.
fn sep_at(b: &[u8], i: usize) -> bool {
    b.get(i).is_some_and(|&c| c == b'/' || c == b'\\')
}

/// OSC 7: `file://host/path` (percent-encoded; the host is ignored).
fn file_url_path(url: &[u8]) -> Option<String> {
    let scheme = url.get(..7)?;
    if !scheme.eq_ignore_ascii_case(b"file://") {
        return None;
    }
    let after = url.get(7..)?;
    let slash = after.iter().position(|&c| c == b'/')?;
    folder(percent_decode(after.get(slash..)?))
}

/// OSC 9;9 (ConEmu, Windows Terminal): the path, usually in double quotes.
fn conemu_path(raw: &[u8]) -> Option<String> {
    let unquoted = match raw {
        [b'"', inner @ .., b'"'] => inner,
        _ => raw,
    };
    folder(unquoted.to_vec())
}

/// OSC 633;P;Cwd=… (VS Code shell integration): `\\` is a backslash and `\xHH` a byte.
fn vscode_cwd(raw: &[u8]) -> Option<String> {
    let value = raw.strip_prefix(b"Cwd=")?;
    let mut out = Vec::with_capacity(value.len());
    let mut i = 0;
    while let Some(&b) = value.get(i) {
        if b == b'\\' {
            if value.get(i + 1) == Some(&b'\\') {
                out.push(b'\\');
                i += 2;
                continue;
            }
            if value.get(i + 1) == Some(&b'x') {
                let hi = value.get(i + 2).copied().and_then(hex);
                let lo = value.get(i + 3).copied().and_then(hex);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push(hi * 16 + lo);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(b);
        i += 1;
    }
    folder(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::vt::OSC_CAP;

    fn sniff(chunks: &[&[u8]]) -> Vec<SniffOut> {
        let mut s = Sniffer::new();
        chunks.iter().map(|c| s.feed(c)).collect()
    }

    fn one(b: &[u8]) -> SniffOut {
        Sniffer::new().feed(b)
    }

    /// The folder `seq` reports.
    fn cwd(seq: &str) -> Option<String> {
        one(seq.as_bytes()).cwd
    }

    /// A title as the sniffer reports a set one.
    fn set(t: &str) -> Option<Option<String>> {
        Some(Some(t.to_string()))
    }

    #[test]
    fn titles() {
        // BEL and ST terminators; the last title in the bytes wins.
        let out = one(b"\x1b]0;first\x07x\x1b]2; last; one \x1b\\");
        assert_eq!(out.title, set("last; one"));
        assert_eq!(one(b"\x1b]1;icon only\x07").title, None);
        assert_eq!(one(b"plain text").title, None);
        // An empty (or blank) OSC 0/2 is a clear.
        assert_eq!(one(b"\x1b]2;\x07").title, Some(None));
        assert_eq!(one(b"\x1b]0;  \x1b\\").title, Some(None));
        let long = format!("\x1b]2;{}\x07", "é".repeat(1000));
        let t = one(long.as_bytes()).title.flatten().unwrap();
        assert_eq!(t.encode_utf16().count(), MAX_TITLE_UNITS);
        assert!(t.chars().all(|c| c == 'é'));
    }

    #[test]
    fn titles_are_cleaned() {
        let clean = |s: &str| clean_title(s.as_bytes());
        // Status glyphs: one, with the space after it.
        assert_eq!(clean("\u{2733} Fix Arabic").as_deref(), Some("Fix Arabic"));
        assert_eq!(clean("\u{280B} Fix Arabic").as_deref(), Some("Fix Arabic"));
        assert_eq!(clean("\u{273B} \u{273D} x").as_deref(), Some("\u{273D} x"));
        assert_eq!(clean("*scratch*").as_deref(), Some("*scratch*"));
        assert_eq!(clean("\u{2733}").as_deref(), Some("\u{2733}"));
        // Controls and BiDi controls go; the joiner stays; whitespace collapses.
        let messy = "  a\u{1}\u{7f}\u{9b}b \u{202E}c\u{2066}  \u{200D}d\u{061C}  ";
        assert_eq!(clean(messy).as_deref(), Some("ab c \u{200D}d"));
        assert_eq!(clean("a\tb").as_deref(), Some("ab"));
        assert_eq!(clean(" \u{200E} "), None);
        // 200 UTF-16 units, never half a surrogate pair.
        let emoji = format!("a{}", "\u{1F600}".repeat(100));
        let cut = clean(&emoji).unwrap();
        assert_eq!(cut.encode_utf16().count(), 199);
        assert!(cut.ends_with('\u{1F600}'));
        // Arabic text is kept as sent (logical order).
        let arabic = "\u{0645}\u{0631}\u{062D}\u{0628}\u{0627}";
        assert_eq!(clean(arabic).as_deref(), Some(arabic));
        // Invalid UTF-8 becomes U+FFFD.
        assert_eq!(clean_title(b"x\xffy").as_deref(), Some("x\u{FFFD}y"));
    }

    #[test]
    fn shell_titles_are_not_program_titles() {
        let cmd = r"C:\Windows\SYSTEM32\cmd.exe";
        assert!(is_shell_title(cmd, "cmd.exe"));
        assert!(is_shell_title(
            r"Administrator: C:\Windows\SYSTEM32\cmd.exe",
            "cmd.exe"
        ));
        assert!(is_shell_title(r"c:\tools\Run.BAT", "powershell.exe"));
        assert!(is_shell_title(
            "pwsh",
            r"C:\Program Files\PowerShell\7\pwsh.exe"
        ));
        assert!(is_shell_title("zsh", "/bin/zsh"));
        assert!(!is_shell_title("Fix Arabic", "cmd.exe"));
        assert!(!is_shell_title(
            r"C:\Windows\SYSTEM32\cmd.exe - ping",
            "cmd.exe"
        ));
        assert!(!is_shell_title(r"x: C:\a.exe y", "cmd.exe"));
        assert!(!is_shell_title("vim", ""));
        let git = r"C:\Program Files\Git\bin\bash.exe";
        assert!(is_shell_title("MINGW64:/c/Users/me", git));
        assert!(is_shell_title("MSYS:~", "bash"));
        assert!(!is_shell_title("MINGW64:/c/Users/me", "cmd.exe"));
        assert!(!is_shell_title("MINGW64: build", git));
        assert!(!is_shell_title("vim notes.txt", git));
    }

    #[test]
    fn bell_outside_osc_only() {
        assert!(one(b"done\x07").bell);
        let out = one(b"\x1b]0;title\x07");
        assert!(!out.bell);
        assert_eq!(out.title, set("title"));
        assert!(!one(b"\x1b]7;file:///tmp\x07").bell);
    }

    #[test]
    fn osc_7_paths() {
        let cases: [(&str, Option<&str>); 10] = [
            ("file://host/home/me/a%20b", Some("/home/me/a b")),
            ("FILE:///tmp/x%zz", Some("/tmp/x%zz")),
            ("file://pc/C:/Users/me", Some("C:\\Users\\me")),
            ("file:///D:", Some("D:\\")),
            ("file:///a;b", Some("/a;b")),
            ("file:///caf%C3%A9", Some("/café")),
            ("file:///bad%FF", None),
            ("file://hostonly", None),
            ("file://", None),
            ("http://x/y", None),
        ];
        for (url, want) in cases {
            let bel = format!("\x1b]7;{url}\x07");
            assert_eq!(cwd(&bel).as_deref(), want, "{url}");
            let st = format!("\x1b]7;{url}\x1b\\");
            assert_eq!(cwd(&st).as_deref(), want, "{url}");
        }
    }

    #[test]
    fn osc_9_9_and_633() {
        let cases: [(&str, Option<&str>); 9] = [
            ("9;9;\"C:\\Work\\x\"", Some("C:\\Work\\x")),
            ("9;9;C:\\Work", Some("C:\\Work")),
            ("9;9;\"\"", None),
            ("9;4;1;50", None),
            ("633;P;Cwd=C:\\\\Users\\\\me\\x3bx", Some("C:\\Users\\me;x")),
            ("633;P;Cwd=/home/me", Some("/home/me")),
            ("633;P;Cwd=", None),
            ("633;P;IsWindows=True", None),
            ("633;A", None),
        ];
        for (osc, want) in cases {
            let seq = format!("\x1b]{osc}\x07");
            assert_eq!(cwd(&seq).as_deref(), want, "{osc}");
        }
        // The last folder in the bytes wins.
        let both = "\x1b]7;file:///one\x07\x1b]9;9;/two\x07";
        assert_eq!(cwd(both).as_deref(), Some("/two"));
    }

    #[test]
    fn network_and_relative_folders_are_refused() {
        let cases: [&str; 9] = [
            "7;file:////evil.example/share",
            "7;file://pc/%5C%5Cevil.example%5Cshare",
            "9;9;\"\\\\evil.example\\share\"",
            "9;9;//evil.example/share",
            "9;9;\\\\?\\UNC\\evil.example\\share",
            "633;P;Cwd=\\\\\\\\evil.example\\\\share",
            "9;9;relative\\dir",
            "9;9;C:relative",
            "9;9;\\rooted-without-drive",
        ];
        for osc in cases {
            let seq = format!("\x1b]{osc}\x07");
            assert_eq!(cwd(&seq), None, "{osc}");
        }
        assert_eq!(cwd("\x1b]9;9;D:/work\x07").as_deref(), Some("D:/work"));
        assert_eq!(cwd("\x1b]7;file:///\x07").as_deref(), Some("/"));
    }

    #[test]
    fn an_open_sync_block_times_out_like_the_vt_model() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut s = Sniffer::new();
        assert!(s.feed_at(b"\x1b[?2026hframe", at(0)).sync_open);
        assert!(s.feed_at(b"more", at(100)).sync_open);
        assert!(s.feed_at(b"\x1b[?2026h", at(140)).sync_open, "extended");
        assert!(s.feed_at(b"x", at(280)).sync_open);
        let out = s.feed_at(b"prompt$ ", at(300));
        assert!(!out.sync_open && !out.sync_end, "released as by the VT");
        assert!(s.feed_at(b"\x1b[?2026h", at(400)).sync_open);
        assert!(!s.feed_at(b"\x1b[?2026l", at(410)).sync_open);
    }

    #[test]
    fn an_oversized_osc_is_cut_and_parsing_goes_on() {
        let mut s = Sniffer::new();
        s.feed(b"\x1b]2;");
        let long = s.feed(&vec![b'y'; OSC_CAP + 1]);
        let units = long.title.flatten().map(|t| t.encode_utf16().count());
        assert!(units.is_some_and(|n| n <= MAX_TITLE_UNITS));
        let out = s.feed(b"zz\x07\x1b]2;next\x07");
        assert_eq!(out.title, set("next"));
        assert!(!out.bell, "the BEL ended the dropped string");
    }

    #[test]
    fn sequences_split_across_feeds() {
        let outs = sniff(&[
            b"\x1b]2;sp",
            b"lit\x07",
            b"\x1b]7;file:///",
            b"x\x1b",
            b"\\",
        ]);
        assert_eq!(outs[0].title, None);
        assert_eq!(outs[1].title, set("split"));
        assert_eq!(outs[2].cwd, None);
        // vte ends an OSC string at the ESC of its ST.
        assert_eq!(outs[3].cwd.as_deref(), Some("/x"));
        assert_eq!(outs[4], SniffOut::default());
        assert!(outs.iter().all(|o| !o.bell));
    }

    #[test]
    fn sync_blocks() {
        let outs = sniff(&[
            b"\x1b[?2026hframe",
            b"more",
            b"\x1b[?2026l",
            b"\x1b[?2026h\x1bc",
            b"x",
        ]);
        assert!(outs[0].sync_open && !outs[0].sync_end);
        assert!(outs[1].sync_open && !outs[1].sync_end);
        assert!(!outs[2].sync_open && outs[2].sync_end);
        assert!(!outs[3].sync_open, "RIS ends the block");
        assert_eq!(outs[4], SniffOut::default());
        let o = one(b"\x1b[?2026h\x1b[?2026l\x1b[?2026h");
        assert!(o.sync_open && o.sync_end);
        assert!(!one(b"\x1b[2026h").sync_open, "not the private mode");
        assert!(one(b"\x1b[?25;2026h").sync_open);
    }
}
