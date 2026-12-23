//! Confines paths to the workspace roots (spec §3.6).
//!
//! A `..` segment is refused. Reads are checked lexically, so reading through a symbolic link
//! that points elsewhere (pnpm, monorepos) keeps working. Anything that writes is also checked
//! after resolving links (`Write`: the target or its deepest existing ancestor; `Entry`: the
//! parent, so a link itself can be renamed or deleted).

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::error::SvcError;
use crate::params::req_str;
use crate::svccore::Workspace;
use crate::util::{display, path_starts_with, same_path};

/// How a resolved path will be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Lexical check only.
    Read,
    /// The real path of the target (or its deepest existing ancestor) must be inside a root.
    Write,
    /// The real path of the parent must be inside a root (rename, delete).
    Entry,
}

/// A path inside the workspace.
#[derive(Debug)]
pub struct Resolved {
    /// The root's canonical spelling joined with the remaining components.
    pub path: PathBuf,
    /// The root it is in.
    pub root: PathBuf,
    /// The components below the root joined with `/` ("" = the root itself).
    pub rel: String,
    /// `path` as text.
    pub display: String,
}

/// A root and the components below it.
type Located = (PathBuf, Vec<String>);

/// Resolves `input` (absolute, or relative to the first root) inside the workspace.
pub fn resolve(w: &Workspace, input: &str, access: Access) -> Result<Resolved, SvcError> {
    let absolute = classify(input)?;
    let parts = split(input);
    if parts.contains(&"..") {
        return Err(outside(input, ": '..' is not allowed"));
    }
    let (root, rel) = if absolute {
        locate(w, input)?
    } else {
        relative(w, &parts)?
    };
    if cfg!(windows) && rel.iter().any(|part| !windows_component_ok(part)) {
        return Err(SvcError::bad_param("path"));
    }
    if access != Access::Read && cfg!(windows) {
        check_windows_names(&root, &rel)?;
    }
    let mut path = root.clone();
    for part in &rel {
        path.push(part);
    }
    if !path.starts_with(&root) {
        return Err(outside(input, ""));
    }
    let target = match access {
        Access::Read => None,
        Access::Write => Some(path.as_path()),
        Access::Entry if rel.is_empty() => None,
        Access::Entry => path.parent(),
    };
    if let Some(target) = target {
        check_real(w, input, &root, target)?;
    }
    let shown = display(&path);
    Ok(Resolved {
        path,
        root,
        rel: rel.join("/"),
        display: shown,
    })
}

/// [`resolve`] of the non-empty string parameter `key` (E_BADPARAM when it is missing).
pub fn resolve_param(
    w: &Workspace,
    p: &Value,
    key: &str,
    access: Access,
) -> Result<Resolved, SvcError> {
    let input = req_str(p, key)?;
    resolve(w, input, access)
}

/// `path` is one of the roots.
pub fn is_root(w: &Workspace, path: &Path) -> bool {
    w.roots.iter().any(|root| same_path(root, path))
}

/// `path` is a strict ancestor of a root.
pub fn contains_root(w: &Workspace, path: &Path) -> bool {
    let inside = |root: &PathBuf| path_starts_with(root, path) && !same_path(root, path);
    w.roots.iter().any(inside)
}

/// The deepest root that contains `path` (component-wise, case rules of the OS).
pub fn root_of(w: &Workspace, path: &Path) -> Option<PathBuf> {
    let inside = w.roots.iter().filter(|root| path_starts_with(path, root));
    let best = inside.max_by_key(|root| root.components().count());
    best.cloned()
}

fn outside(input: &str, why: &str) -> SvcError {
    let message = format!("{input} is outside the workspace folder{why}");
    SvcError::new("E_OUTSIDE", message)
}

/// Rejects empty, NUL and (Windows) device or drive-relative inputs; true when absolute.
fn classify(input: &str) -> Result<bool, SvcError> {
    if input.trim().is_empty() || input.contains('\0') {
        return Err(SvcError::bad_param("path"));
    }
    if cfg!(windows) {
        return classify_windows(input);
    }
    Ok(input.starts_with('/'))
}

/// `C:\x` and UNC `\\server\share` are absolute; `\\?\`, `\\.\`, `C:x` and `\x` are refused.
fn classify_windows(input: &str) -> Result<bool, SvcError> {
    let head = input.get(..4).unwrap_or(input).replace('/', "\\");
    if head == r"\\?\" || head == r"\\.\" {
        return Err(SvcError::bad_param("path"));
    }
    let b = input.as_bytes();
    let drive = b.first().is_some_and(u8::is_ascii_alphabetic) && b.get(1) == Some(&b':');
    if drive {
        if is_sep(b, 2) {
            return Ok(true);
        }
        return Err(SvcError::bad_param("path"));
    }
    if !is_sep(b, 0) {
        return Ok(false);
    }
    if is_sep(b, 1) && b.len() > 2 && !is_sep(b, 2) {
        return Ok(true);
    }
    Err(SvcError::bad_param("path"))
}

/// Windows, for every access: no `:` (`C:` or `C:x` makes `PathBuf::push` replace the whole
/// path with a drive-relative one, outside every root), and not only dots and spaces (Win32
/// trims those, so `.. ` would act as `..`).
fn windows_component_ok(part: &str) -> bool {
    !part.contains(':') && !part.trim_end_matches(['.', ' ']).is_empty()
}

fn is_sep(b: &[u8], i: usize) -> bool {
    matches!(b.get(i), Some(b'/' | b'\\'))
}

/// The components of `input`, without "" and ".".
fn split(input: &str) -> Vec<&str> {
    let seps: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    input.split(seps).filter(keep_part).collect()
}

fn keep_part(part: &&str) -> bool {
    !part.is_empty() && *part != "."
}

fn relative(w: &Workspace, parts: &[&str]) -> Result<Located, SvcError> {
    let Some(root) = w.roots.first() else {
        return Err(SvcError::bad_param("ws"));
    };
    let rel = parts.iter().map(|part| part.to_string()).collect();
    Ok((root.clone(), rel))
}

/// The root an absolute input is in: lexically first, then (8.3 names, `/var` →
/// `/private/var`) through the real path of its deepest existing ancestor.
fn locate(w: &Workspace, input: &str) -> Result<Located, SvcError> {
    let path = Path::new(input);
    if let Some(found) = under_root(w, path) {
        return Ok(found);
    }
    if let Some(real) = real_prefix(path) {
        if let Some(found) = under_root(w, &real) {
            return Ok(found);
        }
    }
    Err(outside(input, ""))
}

fn under_root(w: &Workspace, path: &Path) -> Option<Located> {
    let root = root_of(w, path)?;
    let skip = root.components().count();
    let mut rel = Vec::new();
    for component in path.components().skip(skip) {
        let Component::Normal(name) = component else {
            return None;
        };
        rel.push(name.to_string_lossy().into_owned());
    }
    Some((root, rel))
}

/// The real path of the deepest existing ancestor of `path`, with the rest appended.
fn real_prefix(path: &Path) -> Option<PathBuf> {
    let mut base = path;
    let mut tail: Vec<&OsStr> = Vec::new();
    while std::fs::symlink_metadata(base).is_err() {
        tail.push(base.file_name()?);
        base = base.parent()?;
    }
    let mut real = dunce::canonicalize(base).ok()?;
    for part in tail.iter().rev() {
        real.push(part);
    }
    Some(real)
}

/// Windows names that cannot be written: in a new component or the last one, no `:` (alternate
/// streams), no trailing dot or space, none of `<>"|?*`, no device names.
fn check_windows_names(root: &Path, rel: &[String]) -> Result<(), SvcError> {
    let mut path = root.to_path_buf();
    let mut is_new = false;
    let last = rel.len().saturating_sub(1);
    for (i, part) in rel.iter().enumerate() {
        path.push(part);
        if !is_new && std::fs::symlink_metadata(&path).is_err() {
            is_new = true;
        }
        if (is_new || i == last) && !valid_windows_name(part) {
            return Err(SvcError::bad_param("path"));
        }
    }
    Ok(())
}

fn valid_windows_name(name: &str) -> bool {
    if name.ends_with(['.', ' ']) {
        return false;
    }
    if name.contains([':', '<', '>', '"', '|', '?', '*']) {
        return false;
    }
    !is_device_name(name)
}

/// CON PRN AUX NUL COM1-9 LPT1-9, in any case, also with an extension.
fn is_device_name(name: &str) -> bool {
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end().to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let com = stem.strip_prefix("COM");
    let Some(port) = com.or_else(|| stem.strip_prefix("LPT")) else {
        return false;
    };
    port.len() == 1 && port.bytes().all(|b| (b'1'..=b'9').contains(&b))
}

/// The real path of `target` (or its deepest existing ancestor) must be inside a root.
fn check_real(w: &Workspace, input: &str, root: &Path, target: &Path) -> Result<(), SvcError> {
    if std::fs::symlink_metadata(root).is_err() {
        return Err(SvcError::not_found(input));
    }
    let existing = deepest_existing(target);
    let real = match dunce::canonicalize(existing) {
        Ok(real) => real,
        Err(e) => return Err(SvcError::io("resolve", input, &e)),
    };
    if w.roots.iter().any(|r| path_starts_with(&real, r)) {
        return Ok(());
    }
    Err(outside(input, " (through a symbolic link)"))
}

fn deepest_existing(path: &Path) -> &Path {
    let mut p = path;
    while std::fs::symlink_metadata(p).is_err() {
        let Some(parent) = p.parent() else {
            break;
        };
        p = parent;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Setup {
        base: PathBuf,
        root: PathBuf,
        w: Workspace,
    }

    fn setup(name: &str) -> Setup {
        let base = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("proj").join("src")).unwrap();
        std::fs::create_dir_all(base.join("proj2")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        let base = dunce::canonicalize(&base).unwrap();
        let root = base.join("proj");
        let w = Workspace::new(
            "0123456789abcdef".to_string(),
            vec![root.clone()],
            "proj".to_string(),
            "m".to_string(),
            base.join("meta"),
        );
        Setup { base, root, w }
    }

    fn code(r: Result<Resolved, SvcError>) -> &'static str {
        match r {
            Ok(_) => "ok",
            Err(e) => e.code,
        }
    }

    fn check(w: &Workspace, input: &str, access: Access) -> &'static str {
        code(resolve(w, input, access))
    }

    #[test]
    fn relative_and_absolute_inside() {
        let s = setup("pathsafe-inside");
        let r = resolve(&s.w, "src/a.ts", Access::Read).unwrap();
        assert_eq!(r.rel, "src/a.ts");
        assert_eq!(r.path, s.root.join("src").join("a.ts"));
        assert_eq!(r.root, s.root);
        let abs = display(&s.root.join("src").join("a.ts"));
        let r = resolve(&s.w, &abs, Access::Write).unwrap();
        assert_eq!(r.rel, "src/a.ts");
        assert_eq!(r.display, abs);
        let r = resolve(&s.w, "./src/./b.ts", Access::Entry).unwrap();
        assert_eq!(r.rel, "src/b.ts");
        let r = resolve(&s.w, &display(&s.root), Access::Entry).unwrap();
        assert_eq!(r.rel, "");
        assert!(is_root(&s.w, &r.path));
        assert!(contains_root(&s.w, &s.base));
        assert!(!contains_root(&s.w, &s.root));
        std::fs::remove_dir_all(&s.base).unwrap();
    }

    #[test]
    fn dot_dot_and_siblings_are_outside() {
        let s = setup("pathsafe-outside");
        assert_eq!(check(&s.w, "src/../../x", Access::Read), "E_OUTSIDE");
        assert_eq!(check(&s.w, "..", Access::Read), "E_OUTSIDE");
        let sibling = display(&s.base.join("proj2").join("a.txt"));
        assert_eq!(check(&s.w, &sibling, Access::Read), "E_OUTSIDE");
        let missing = display(&s.base.join("proj-nope").join("a.txt"));
        assert_eq!(check(&s.w, &missing, Access::Read), "E_OUTSIDE");
        assert_eq!(check(&s.w, "", Access::Read), "E_BADPARAM");
        assert_eq!(check(&s.w, "a\0b", Access::Read), "E_BADPARAM");
        std::fs::remove_dir_all(&s.base).unwrap();
    }

    #[test]
    fn case_insensitive_on_windows_and_macos() {
        let s = setup("pathsafe-case");
        let upper = display(&s.root.join("src")).to_uppercase();
        let r = resolve(&s.w, &upper, Access::Read);
        if cfg!(any(windows, target_os = "macos")) {
            let r = r.unwrap();
            assert_eq!(r.root, s.root);
            assert!(r.path.starts_with(&s.root));
        } else {
            assert_eq!(code(r), "E_OUTSIDE");
        }
        std::fs::remove_dir_all(&s.base).unwrap();
    }

    #[test]
    fn windows_only_refusals() {
        if !cfg!(windows) {
            return;
        }
        let s = setup("pathsafe-windows");
        let drive = display(&s.root).chars().next().unwrap();
        let rel_drive = format!("{drive}:x");
        assert_eq!(check(&s.w, &rel_drive, Access::Read), "E_BADPARAM");
        assert_eq!(check(&s.w, r"\x\y", Access::Read), "E_BADPARAM");
        assert_eq!(check(&s.w, r"\\?\C:\x", Access::Read), "E_BADPARAM");
        assert_eq!(check(&s.w, r"\\.\pipe\x", Access::Read), "E_BADPARAM");
        for bad in ["nul", "CON.txt", "com1", "x.", "x ", "a?b"] {
            assert_eq!(check(&s.w, bad, Access::Write), "E_BADPARAM", "{bad}");
            assert_eq!(check(&s.w, bad, Access::Read), "ok", "{bad}");
        }
        assert_eq!(check(&s.w, "com10.txt", Access::Write), "ok");
        // A drive in a component would make the path drive-relative (outside every root), and
        // Win32 trims trailing dots and spaces (`.. ` would act as `..`).
        let inner = format!("src/{drive}:/Windows/win.ini");
        let abs = format!(r"{}\{drive}:x", display(&s.root));
        let refused = [
            "a.txt:s",
            "src/c:x",
            inner.as_str(),
            abs.as_str(),
            ".. ",
            "src/...",
        ];
        for bad in refused {
            assert_eq!(check(&s.w, bad, Access::Read), "E_BADPARAM", "{bad}");
            assert_eq!(check(&s.w, bad, Access::Write), "E_BADPARAM", "{bad}");
        }
        std::fs::remove_dir_all(&s.base).unwrap();
    }

    #[cfg(unix)]
    fn link_dir(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn link_dir(target: &Path, link: &Path) -> bool {
        std::os::windows::fs::symlink_dir(target, link).is_ok()
    }

    #[test]
    fn a_link_to_outside_reads_but_never_writes() {
        let s = setup("pathsafe-link");
        let link = s.root.join("out");
        if !link_dir(&s.base.join("outside"), &link) {
            eprintln!("skipped: no permission to create symbolic links");
            std::fs::remove_dir_all(&s.base).unwrap();
            return;
        }
        assert_eq!(check(&s.w, "out/a.txt", Access::Read), "ok");
        assert_eq!(check(&s.w, "out/a.txt", Access::Write), "E_OUTSIDE");
        assert_eq!(check(&s.w, "out/new/b.txt", Access::Write), "E_OUTSIDE");
        assert_eq!(check(&s.w, "out", Access::Entry), "ok");
        assert_eq!(check(&s.w, "out/a.txt", Access::Entry), "E_OUTSIDE");
        let through = display(&s.base.join("outside").join("a.txt"));
        assert_eq!(check(&s.w, &through, Access::Read), "E_OUTSIDE");
        std::fs::remove_dir_all(&s.base).unwrap();
    }
}
