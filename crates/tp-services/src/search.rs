// fs.search: file names matched with the clients' glob dialect (`*query*`) against an index of
// every file under the workspace roots. node_modules and .git are skipped; .gitignore is not
// applied (parity with the VS Code extension). The index is rebuilt when the watcher marked it
// dirty, or every 30 s when there is no native watcher.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use walkdir::WalkDir;

use crate::error::{SvcError, SvcResult};
use crate::params::{clamp_int, req_str};
use crate::svccore::{Caller, Core, Workspace};
use crate::util::{display, lock};

const INDEX_CAP: usize = 200_000;
const BUILD_DEADLINE: Duration = Duration::from_secs(20);
const DIRTY_AGE: Duration = Duration::from_secs(2);
const POLL_AGE: Duration = Duration::from_secs(30);
const TIMEOUT_MESSAGE: &str =
    "file search took longer than 20 s (very large folder?): try a more specific name";

/// The files under the workspace roots, as (root index, '/'-joined path relative to the root).
#[derive(Default)]
pub struct FileIndex {
    files: Vec<(usize, String)>,
    built_at: Option<Instant>,
    dirty: bool,
    // Bumped by every mark_dirty, so a change seen while a build runs keeps the index dirty.
    generation: u64,
}

impl FileIndex {
    pub(crate) fn mark_dirty(&mut self) {
        self.dirty = true;
        self.generation = self.generation.wrapping_add(1);
    }

    fn needs_build(&self, polled: bool) -> bool {
        match self.built_at {
            None => true,
            Some(at) => {
                let age = at.elapsed();
                (self.dirty && age >= DIRTY_AGE) || (polled && age >= POLL_AGE)
            }
        }
    }
}

/// `fs.search {ws, query, max?}` → absolute paths of the matching files, in sorted-walk order.
pub fn search(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let polled = crate::watch::mode(&w) != "native";
    search_in(&w, p, polled)
}

fn search_in(w: &Workspace, p: &Value, polled: bool) -> SvcResult {
    let query = req_str(p, "query")?;
    let max = clamp_int(p, "max", 1, 5000, 50);
    let max = usize::try_from(max).unwrap_or(50);
    refresh(w, polled)?;
    Ok(Value::from(find(w, query, max)))
}

/// Rebuilds the index when needed. The walk runs without holding the index lock.
fn refresh(w: &Workspace, polled: bool) -> Result<(), SvcError> {
    let (needed, first, generation) = {
        let index = lock(&w.index);
        let first = index.built_at.is_none();
        (index.needs_build(polled), first, index.generation)
    };
    if !needed {
        return Ok(());
    }
    let built = build(&w.roots, Instant::now() + BUILD_DEADLINE);
    if built.timed_out && built.files.is_empty() && first {
        return Err(SvcError::timeout(TIMEOUT_MESSAGE));
    }
    let mut index = lock(&w.index);
    // A partial index (deadline hit) stays dirty, so the next search tries again.
    index.dirty = built.timed_out || index.generation != generation;
    index.files = built.files;
    index.built_at = Some(Instant::now());
    Ok(())
}

struct Built {
    files: Vec<(usize, String)>,
    timed_out: bool,
}

fn build(roots: &[PathBuf], deadline: Instant) -> Built {
    let mut files: Vec<(usize, String)> = Vec::new();
    let mut timed_out = false;
    let mut until_check: u32 = 0;
    'roots: for (ri, root) in roots.iter().enumerate() {
        let walker = WalkDir::new(root).follow_links(false).sort_by_file_name();
        for item in walker.into_iter().filter_entry(keep_entry) {
            if until_check == 0 {
                until_check = 256;
                if Instant::now() >= deadline {
                    timed_out = true;
                    break 'roots;
                }
            }
            until_check -= 1;
            let entry = match item {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            if !is_file_entry(&entry) {
                continue;
            }
            if files.len() >= INDEX_CAP {
                break 'roots;
            }
            if let Ok(rest) = entry.path().strip_prefix(root) {
                files.push((ri, rel_string(rest)));
            }
        }
    }
    Built { files, timed_out }
}

/// Skips folders named .git or node_modules at any depth (never the root itself).
fn keep_entry(entry: &walkdir::DirEntry) -> bool {
    if entry.depth() == 0 || !entry.file_type().is_dir() {
        return true;
    }
    let name = entry.file_name();
    name != ".git" && name != "node_modules"
}

/// A file, or a symbolic link to one.
fn is_file_entry(entry: &walkdir::DirEntry) -> bool {
    let kind = entry.file_type();
    if kind.is_file() {
        return true;
    }
    kind.is_symlink() && std::fs::metadata(entry.path()).is_ok_and(|m| m.is_file())
}

fn find(w: &Workspace, query: &str, max: usize) -> Vec<String> {
    let pattern: Vec<char> = format!("*{query}*").chars().collect();
    let whole_path = query.contains('/');
    let mut hits: Vec<(usize, String)> = Vec::new();
    {
        let index = lock(&w.index);
        let mut buf: Vec<char> = Vec::new();
        for (root, rel) in &index.files {
            if hits.len() >= max {
                break;
            }
            if matches_rel(&pattern, rel, whole_path, &mut buf) {
                hits.push((*root, rel.clone()));
            }
        }
    }
    let mut out = Vec::with_capacity(hits.len());
    for (root, rel) in &hits {
        if let Some(base) = w.roots.get(*root) {
            out.push(display(&join_rel(base, rel)));
        }
    }
    out
}

/// The basename, or (when the query holds a '/') any trailing run of whole path segments.
fn matches_rel(pattern: &[char], rel: &str, whole_path: bool, buf: &mut Vec<char>) -> bool {
    if !whole_path {
        let base = rel.rsplit('/').next().unwrap_or(rel);
        buf.clear();
        buf.extend(base.chars());
        return glob_match(pattern, buf);
    }
    let starts = std::iter::once(0).chain(rel.match_indices('/').map(|(i, _)| i + 1));
    for start in starts {
        if let Some(tail) = rel.get(start..) {
            buf.clear();
            buf.extend(tail.chars());
            if glob_match(pattern, buf) {
                return true;
            }
        }
    }
    false
}

/// `base` joined with a '/'-separated relative path, segment by segment (native separators).
pub(crate) fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for segment in rel.split('/') {
        if !segment.is_empty() {
            out.push(segment);
        }
    }
    out
}

/// The components of `path` after the first `base.components().count()`, joined with '/'.
/// Callers check first that `path` is under `base`.
pub(crate) fn rel_after(path: &Path, base: &Path) -> String {
    let skip = base.components().count();
    let mut parts: Vec<String> = Vec::new();
    for c in path.components().skip(skip) {
        parts.push(c.as_os_str().to_string_lossy().into_owned());
    }
    parts.join("/")
}

fn rel_string(rest: &Path) -> String {
    rel_after(rest, Path::new(""))
}

/// Glob match: `*` is any run of characters and `?` one character, neither crossing '/';
/// `[abc]`, `[a-z]`, `[!x]`/`[^x]` are sets (a `]` first in the set is literal; an unterminated
/// `[` is a literal `[`). Iterative, backtracking to the last `*` only.
pub(crate) fn glob_match(pattern: &[char], text: &[char]) -> bool {
    let mut p = 0;
    let mut t = 0;
    let mut star: Option<(usize, usize)> = None;
    while let Some(&c) = text.get(t) {
        if pattern.get(p) == Some(&'*') {
            star = Some((p + 1, t));
            p += 1;
            continue;
        }
        if let Some(next) = match_token(pattern, p, c) {
            p = next;
            t += 1;
            continue;
        }
        match star {
            Some((after, from)) if text.get(from).is_some_and(|ch| *ch != '/') => {
                star = Some((after, from + 1));
                p = after;
                t = from + 1;
            }
            _ => return false,
        }
    }
    let rest = pattern.get(p..).unwrap_or_default();
    rest.iter().all(|ch| *ch == '*')
}

/// The pattern index after the token at `p` when that token matches `c`.
fn match_token(pattern: &[char], p: usize, c: char) -> Option<usize> {
    let token = *pattern.get(p)?;
    if token == '?' {
        return (c != '/').then_some(p + 1);
    }
    if token == '[' {
        if let Some((hit, next)) = match_class(pattern, p, c) {
            return hit.then_some(next);
        }
    }
    (token == c).then_some(p + 1)
}

/// A `[...]` set at `open`: whether `c` is in it, and the index after the closing `]`.
/// `None` when the set is not terminated (the `[` is then a literal).
fn match_class(pattern: &[char], open: usize, c: char) -> Option<(bool, usize)> {
    let mut i = open + 1;
    let negated = matches!(pattern.get(i).copied(), Some('!' | '^'));
    if negated {
        i += 1;
    }
    let first = i;
    if pattern.get(i) == Some(&']') {
        i += 1;
    }
    while *pattern.get(i)? != ']' {
        i += 1;
    }
    let set = pattern.get(first..i)?;
    let mut hit = false;
    let mut k = 0;
    while let Some(&lo) = set.get(k) {
        let hi = match set.get(k + 1).copied() {
            Some('-') => set.get(k + 2).copied(),
            _ => None,
        };
        match hi {
            Some(hi) => {
                hit = hit || (lo..=hi).contains(&c);
                k += 3;
            }
            None => {
                hit = hit || lo == c;
                k += 1;
            }
        }
    }
    Some((c != '/' && hit != negated, i + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn m(pattern: &str, text: &str) -> bool {
        let pattern: Vec<char> = pattern.chars().collect();
        let text: Vec<char> = text.chars().collect();
        glob_match(&pattern, &text)
    }

    #[test]
    fn glob_table() {
        assert!(m("*", "abc"));
        assert!(m("*.rs", "main.rs"));
        assert!(!m("*.rs", "main.rsx"));
        assert!(m("a?c", "abc"));
        assert!(!m("a?c", "a/c"));
        assert!(!m("*", "a/b"));
        assert!(m("*/*", "a/b"));
        assert!(m("*[aA]pp*", "App.tsx"));
        assert!(m("*[aA]pp*", "myapp.js"));
        assert!(!m("*[aA]pp*", "APP.js"));
        assert!(m("[!x]y", "ay"));
        assert!(!m("[!x]y", "xy"));
        assert!(m("[^x]y", "ay"));
        assert!(m("[a-c]", "b"));
        assert!(!m("[a-c]", "d"));
        assert!(m("[]]", "]"));
        assert!(m("[a-]", "-"));
        assert!(m("a[b", "a[b"));
        assert!(!m("a[b", "ab"));
        assert!(m("*a*b*", "xaybz"));
        assert!(!m("*a*b*", "xa/bz"));
        assert!(m("**", ""));
        assert!(!m("?", ""));
    }

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    fn touch(root: &Path, rel: &str) {
        let path = join_rel(root, rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }

    #[test]
    fn search_skips_node_modules_and_git_and_honours_max() {
        let root = temp_root("search");
        for rel in [
            "src/App.tsx",
            "lib/app.ts",
            "node_modules/x/App.js",
            "src/node_modules/App.js",
            ".git/App.txt",
            "docs/a/b.md",
            "README.md",
        ] {
            touch(&root, rel);
        }
        let w = crate::fs::test_workspace(vec![root.clone()]);
        let found = search_in(&w, &json!({"query": "[aA]pp"}), true).unwrap();
        let expected = vec![
            display(&join_rel(&root, "lib/app.ts")),
            display(&join_rel(&root, "src/App.tsx")),
        ];
        assert_eq!(found, json!(expected));

        let one = search_in(&w, &json!({"query": "[aA]pp", "max": 1}), true).unwrap();
        assert_eq!(one.as_array().map(Vec::len), Some(1));

        let nested = search_in(&w, &json!({"query": "a/b"}), true).unwrap();
        assert_eq!(nested, json!([display(&join_rel(&root, "docs/a/b.md"))]));

        let none = search_in(&w, &json!({"query": "zzz"}), true).unwrap();
        assert_eq!(none, json!([]));
        assert!(search_in(&w, &json!({}), true).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_dirty_index_is_rebuilt() {
        let root = temp_root("search-dirty");
        touch(&root, "one.txt");
        let w = crate::fs::test_workspace(vec![root.clone()]);
        let q = json!({"query": "two"});
        assert_eq!(search_in(&w, &q, false).unwrap(), json!([]));
        touch(&root, "two.txt");
        lock(&w.index).mark_dirty();
        // Rebuilt only once the index is 2 s old (a burst of changes costs one walk).
        lock(&w.index).built_at = Instant::now().checked_sub(DIRTY_AGE);
        let found = search_in(&w, &q, false).unwrap();
        assert_eq!(found, json!([display(&root.join("two.txt"))]));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rel_helpers() {
        let base = Path::new("base");
        assert_eq!(rel_after(&join_rel(base, "a/b.txt"), base), "a/b.txt");
        assert_eq!(rel_string(Path::new("x").join("y").as_path()), "x/y");
    }
}
