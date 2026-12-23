// `git status --porcelain=v2 -z --branch` parsing and VS Code's Source Control grouping. Pure: no
// I/O, so it carries most of the git unit tests.

/// The `# branch.*` headers.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct BranchInfo {
    pub oid: Option<String>,
    pub head: Option<String>,
    pub detached: bool,
    pub upstream: Option<String>,
    pub ahead: Option<i64>,
    pub behind: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Ordinary,
    Renamed,
    Unmerged,
    Untracked,
    Ignored,
}

/// One status record; `path` and `orig` are relative to the repository top, '/'-separated.
/// `sub` (`N...` or `S<c><m><u>`), `mode_h`, `mode_w` (octal) and `oid_h` (the HEAD object; for
/// a rename, of the original path) are "" when the record has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub kind: Kind,
    pub x: char,
    pub y: char,
    pub path: String,
    pub orig: Option<String>,
    pub sub: String,
    pub mode_h: String,
    pub mode_w: String,
    pub oid_h: String,
}

/// One row of the Source Control view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    pub rel: String,
    pub status: char,
    pub staged: bool,
    pub orig: Option<String>,
    pub conflict: bool,
}

/// Parses the NUL-separated porcelain v2 output. Malformed records are skipped.
pub(crate) fn parse_status_v2(out: &[u8]) -> (BranchInfo, Vec<Entry>) {
    let mut branch = BranchInfo::default();
    let mut entries = Vec::new();
    let mut records = out.split(|b| *b == 0);
    while let Some(raw) = records.next() {
        let record = String::from_utf8_lossy(raw);
        if let Some(header) = record.strip_prefix("# ") {
            parse_header(&mut branch, header);
            continue;
        }
        let entry = match record.as_bytes().first() {
            Some(b'1') => parse_ordinary(&record),
            Some(b'2') => {
                // The original path of a rename or copy is the next NUL-separated record.
                let next = records.next();
                let orig = next.map(|o| String::from_utf8_lossy(o).into_owned());
                parse_renamed(&record, orig)
            }
            Some(b'u') => parse_unmerged(&record),
            Some(b'?') => parse_simple(&record, Kind::Untracked, '?'),
            Some(b'!') => parse_simple(&record, Kind::Ignored, '!'),
            _ => None,
        };
        if let Some(entry) = entry {
            entries.push(entry);
        }
    }
    (branch, entries)
}

fn parse_header(branch: &mut BranchInfo, header: &str) {
    let (key, value) = match header.split_once(' ') {
        Some(pair) => pair,
        None => return,
    };
    match key {
        "branch.oid" => branch.oid = (value != "(initial)").then(|| value.to_string()),
        "branch.head" => {
            branch.detached = value == "(detached)";
            branch.head = (!branch.detached).then(|| value.to_string());
        }
        "branch.upstream" => branch.upstream = Some(value.to_string()),
        "branch.ab" => {
            for part in value.split(' ') {
                if let Some(n) = part.strip_prefix('+') {
                    branch.ahead = n.parse().ok();
                } else if let Some(n) = part.strip_prefix('-') {
                    branch.behind = n.parse().ok();
                }
            }
        }
        _ => {}
    }
}

fn xy(field: &str) -> Option<(char, char)> {
    let mut chars = field.chars();
    let x = chars.next()?;
    let y = chars.next()?;
    Some((x, y))
}

/// `<fields…> <path>`: the path is the last of `count` space-separated fields (it may hold
/// spaces). Returns every field.
fn split_record(record: &str, count: usize) -> Option<Vec<&str>> {
    let fields: Vec<&str> = record.splitn(count, ' ').collect();
    if fields.len() != count {
        return None;
    }
    xy(fields.get(1)?)?;
    if fields.get(count - 1)?.is_empty() {
        return None;
    }
    Some(fields)
}

/// An entry from split fields: XY at 1, the path last, the other fields by index.
fn entry_of(
    fields: &[&str],
    kind: Kind,
    idx: [Option<usize>; 4],
    orig: Option<String>,
) -> Option<Entry> {
    let (x, y) = xy(fields.get(1)?)?;
    let path = fields.last()?.to_string();
    let field = |i: Option<usize>| {
        let found = i.and_then(|i| fields.get(i));
        found.map_or(String::new(), |f| f.to_string())
    };
    let [sub, mode_h, mode_w, oid_h] = idx;
    Some(Entry {
        kind,
        x,
        y,
        path,
        orig,
        sub: field(sub),
        mode_h: field(mode_h),
        mode_w: field(mode_w),
        oid_h: field(oid_h),
    })
}

// 1 XY sub mH mI mW hH hI <path>
fn parse_ordinary(record: &str) -> Option<Entry> {
    let fields = split_record(record, 9)?;
    let idx = [Some(2), Some(3), Some(5), Some(6)];
    entry_of(&fields, Kind::Ordinary, idx, None)
}

// 2 XY sub mH mI mW hH hI Xscore <path>, then <orig> as the next record
fn parse_renamed(record: &str, orig: Option<String>) -> Option<Entry> {
    let fields = split_record(record, 10)?;
    let idx = [Some(2), Some(3), Some(5), Some(6)];
    entry_of(&fields, Kind::Renamed, idx, orig)
}

// u XY sub m1 m2 m3 mW h1 h2 h3 <path>
fn parse_unmerged(record: &str) -> Option<Entry> {
    let fields = split_record(record, 11)?;
    let idx = [Some(2), None, Some(6), None];
    entry_of(&fields, Kind::Unmerged, idx, None)
}

// ? <path> and ! <path>
fn parse_simple(record: &str, kind: Kind, tag: char) -> Option<Entry> {
    let path = record.get(2..)?;
    if path.is_empty() {
        return None;
    }
    Some(Entry {
        kind,
        x: tag,
        y: tag,
        path: path.to_string(),
        orig: None,
        sub: String::new(),
        mode_h: String::new(),
        mode_w: String::new(),
        oid_h: String::new(),
    })
}

/// VS Code's order: merge changes, then index changes, then working-tree changes, then
/// untracked files. A file that is both staged and modified appears twice.
pub(crate) fn changes(entries: &[Entry]) -> Vec<Change> {
    let mut merge = Vec::new();
    let mut index = Vec::new();
    let mut work = Vec::new();
    let mut untracked = Vec::new();
    for e in entries {
        match e.kind {
            Kind::Ignored => {}
            Kind::Untracked => untracked.push(change(e, 'U', false, None)),
            Kind::Unmerged => merge.push(conflict(e)),
            Kind::Ordinary | Kind::Renamed if is_conflict(e.x, e.y) => merge.push(conflict(e)),
            Kind::Ordinary | Kind::Renamed => {
                if e.x != '.' {
                    let letter = index_letter(e.x);
                    index.push(change(e, letter, true, orig_for(e, letter)));
                }
                if e.y != '.' {
                    let letter = work_letter(e.y);
                    work.push(change(e, letter, false, orig_for(e, letter)));
                }
            }
        }
    }
    merge.extend(index);
    merge.extend(work);
    merge.extend(untracked);
    merge
}

fn change(e: &Entry, status: char, staged: bool, orig: Option<String>) -> Change {
    Change {
        rel: e.path.clone(),
        status,
        staged,
        orig,
        conflict: false,
    }
}

fn conflict(e: &Entry) -> Change {
    Change {
        rel: e.path.clone(),
        status: '!',
        staged: false,
        orig: None,
        conflict: true,
    }
}

fn is_conflict(x: char, y: char) -> bool {
    matches!(
        (x, y),
        ('D', 'D') | ('A', 'U') | ('U', 'D') | ('U', 'A') | ('D', 'U') | ('A', 'A') | ('U', 'U')
    )
}

/// Index column: M A D R C as such; T (type change) and anything else as M.
fn index_letter(x: char) -> char {
    match x {
        'A' | 'D' | 'R' | 'C' => x,
        _ => 'M',
    }
}

/// Working-tree column: D, A (intent to add), R (intent to rename); T and anything else as M.
fn work_letter(y: char) -> char {
    match y {
        'D' | 'A' | 'R' => y,
        _ => 'M',
    }
}

fn orig_for(e: &Entry, letter: char) -> Option<String> {
    if letter == 'R' || letter == 'C' {
        e.orig.clone()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn z(records: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for r in records {
            out.extend_from_slice(r.as_bytes());
            out.push(0);
        }
        out
    }

    const H: &str = "N... 100644 100644 100644 0123456789abcdef0123456789abcdef01234567 \
                     0123456789abcdef0123456789abcdef01234567";

    fn ordinary(xy: &str, path: &str) -> String {
        format!("1 {xy} {H} {path}")
    }

    #[test]
    fn branch_headers() {
        let out = z(&[
            "# branch.oid 0123456789abcdef",
            "# branch.head main",
            "# branch.upstream origin/main",
            "# branch.ab +2 -1",
        ]);
        let (b, entries) = parse_status_v2(&out);
        assert!(entries.is_empty());
        assert_eq!(b.oid.as_deref(), Some("0123456789abcdef"));
        assert_eq!(b.head.as_deref(), Some("main"));
        assert!(!b.detached);
        assert_eq!(b.upstream.as_deref(), Some("origin/main"));
        assert_eq!((b.ahead, b.behind), (Some(2), Some(1)));

        let (b, _) = parse_status_v2(&z(&["# branch.oid (initial)", "# branch.head main"]));
        assert_eq!(b.oid, None);
        assert_eq!(b.head.as_deref(), Some("main"));
        assert_eq!((b.upstream.clone(), b.ahead), (None, None));

        let detached = z(&["# branch.oid abcdef0123", "# branch.head (detached)"]);
        let (b, _) = parse_status_v2(&detached);
        assert!(b.detached);
        assert_eq!(b.head, None);
    }

    #[test]
    fn record_types() {
        let renamed = format!("2 R. {H} R100 new name.js");
        let unmerged = "u UU N... 100644 100644 100644 100644 a b c both.txt";
        let one = ordinary(".M", "dir/with space.txt");
        let out = z(&[
            &one,
            &renamed,
            "old name.js",
            unmerged,
            "? new.txt",
            "! ignored.log",
        ]);
        let (_, entries) = parse_status_v2(&out);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].kind, Kind::Ordinary);
        assert_eq!((entries[0].x, entries[0].y), ('.', 'M'));
        assert_eq!(entries[0].path, "dir/with space.txt");
        assert_eq!(entries[1].kind, Kind::Renamed);
        assert_eq!(entries[1].path, "new name.js");
        assert_eq!(entries[1].orig.as_deref(), Some("old name.js"));
        assert_eq!(entries[2].kind, Kind::Unmerged);
        assert_eq!(entries[2].path, "both.txt");
        assert_eq!(entries[3].kind, Kind::Untracked);
        assert_eq!(entries[3].path, "new.txt");
        assert_eq!(entries[4].kind, Kind::Ignored);
    }

    #[test]
    fn modes_oids_and_submodule_fields() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let index = "89abcdef0123456789abcdef0123456789abcdef";
        let plain = format!("1 .M N... 100644 100644 100755 {head} {index} run.sh");
        let renamed = format!("2 R. N... 100644 100644 100644 {head} {index} R87 new.txt");
        let module = format!("1 .M SC.. 160000 160000 160000 {head} {head} lib/dep");
        let unmerged = "u UU N... 100644 100644 100644 100644 a b c both.txt";
        let mut lines = vec![plain.as_str(), renamed.as_str(), "old.txt"];
        lines.extend([module.as_str(), unmerged, "? new dir/"]);
        let out = z(&lines);
        let (_, e) = parse_status_v2(&out);
        assert_eq!(e.len(), 5);
        assert_eq!(e[0].sub, "N...");
        assert_eq!(e[0].mode_h, "100644");
        assert_eq!(e[0].mode_w, "100755");
        assert_eq!(e[0].oid_h, head);
        assert_eq!(e[0].path, "run.sh");
        assert_eq!(e[1].oid_h, head, "hH of a rename");
        assert_eq!(e[1].orig.as_deref(), Some("old.txt"));
        assert_eq!(e[1].path, "new.txt");
        assert!(e[2].sub.starts_with('S'));
        assert_eq!(e[2].mode_w, "160000");
        assert_eq!(e[3].mode_w, "100644");
        assert_eq!((e[3].mode_h.as_str(), e[3].oid_h.as_str()), ("", ""));
        assert_eq!(e[4].kind, Kind::Untracked);
        assert_eq!(e[4].path, "new dir/");
        assert_eq!((e[4].sub.as_str(), e[4].mode_w.as_str()), ("", ""));
    }

    #[test]
    fn malformed_records_are_skipped() {
        let (_, entries) = parse_status_v2(&z(&["1 M", "?", "x y", "1 .M short"]));
        assert!(entries.is_empty());
    }

    fn rows(changes: &[Change]) -> Vec<(String, char, bool)> {
        changes
            .iter()
            .map(|c| (c.rel.clone(), c.status, c.staged))
            .collect()
    }

    #[test]
    fn vscode_grouping_vector() {
        // workbench.test.js: index (staged, rename, added), then working tree, then untracked.
        let renamed = format!("2 R. {H} R100 new-name.js");
        let out = z(&[
            "# branch.oid 0123456789abcdef",
            "# branch.head main",
            &ordinary(".M", "mod.js"),
            &ordinary(".D", "gone.js"),
            &ordinary("MM", "staged.js"),
            &renamed,
            "old-name.js",
            &ordinary("A.", "added.js"),
            "? untracked.txt",
        ]);
        let (_, entries) = parse_status_v2(&out);
        let list = changes(&entries);
        let expected = vec![
            ("staged.js".to_string(), 'M', true),
            ("new-name.js".to_string(), 'R', true),
            ("added.js".to_string(), 'A', true),
            ("mod.js".to_string(), 'M', false),
            ("gone.js".to_string(), 'D', false),
            ("staged.js".to_string(), 'M', false),
            ("untracked.txt".to_string(), 'U', false),
        ];
        assert_eq!(rows(&list), expected);
        assert_eq!(list[1].orig.as_deref(), Some("old-name.js"));
        assert!(list.iter().all(|c| !c.conflict));
    }

    #[test]
    fn conflicts_only_in_the_merge_group() {
        let unmerged = "u UU N... 100644 100644 100644 100644 a b c both.txt";
        let staged = ordinary("M.", "a.txt");
        let both_added = ordinary("AA", "aa.txt");
        let out = z(&[&staged, unmerged, &both_added]);
        let (_, entries) = parse_status_v2(&out);
        let list = changes(&entries);
        assert_eq!(list.len(), 3);
        assert_eq!((list[0].rel.as_str(), list[0].status), ("both.txt", '!'));
        assert!(list[0].conflict && !list[0].staged);
        assert_eq!((list[1].rel.as_str(), list[1].status), ("aa.txt", '!'));
        assert!(list[1].conflict);
        assert_eq!((list[2].rel.as_str(), list[2].status), ("a.txt", 'M'));
        assert!(!list[2].conflict && list[2].staged);
    }

    #[test]
    fn type_changes_intent_to_add_and_ignored() {
        let out = z(&[
            &ordinary("T.", "t1"),
            &ordinary(".T", "t2"),
            &ordinary(".A", "ita.txt"),
            "! build/out.o",
        ]);
        let (_, entries) = parse_status_v2(&out);
        let list = changes(&entries);
        let expected = vec![
            ("t1".to_string(), 'M', true),
            ("t2".to_string(), 'M', false),
            ("ita.txt".to_string(), 'A', false),
        ];
        assert_eq!(rows(&list), expected);
    }
}
