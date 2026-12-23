//! `git.log`: the commits of a repository for Source Control's Graph section, with their parents
//! and refs (`git log --topo-order --decorate=full`, argv only). By default HEAD and its upstream
//! (VS Code's "Auto"); `all:true` adds every branch, remote branch and tag.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::git::{self, git_fail, run_git, OnTimeout, RepoLoc, RepoProbe};
use crate::params::{clamp_int, opt_bool, opt_str};
use crate::svccore::{Caller, Core, Workspace};
use crate::util::{display, is_lower_hex};

const LOG_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_LIMIT: i64 = 200;
const MAX_LIMIT: i64 = 2000;
const MAX_SKIP: i64 = 1_000_000;
/// Characters of a subject, a name or an e-mail address kept.
const FIELD_CAP: usize = 500;
/// hash, parents, author name, author e-mail, author time (unix s), refs, subject: unit separators
/// between the fields, a record separator after each commit.
const FORMAT: &str = "--format=%H%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%D%x1f%s%x1e";

/// A ref shown next to a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogRef {
    pub name: String,
    /// `head` (the checked-out branch, or `HEAD` when detached), `branch`, `remote` or `tag`.
    pub kind: &'static str,
}

/// One commit of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogCommit {
    pub hash: String,
    pub parents: Vec<String>,
    pub subject: String,
    pub author: String,
    pub email: String,
    pub date: i64,
    pub refs: Vec<LogRef>,
}

/// `git.log {ws, root?, limit?=200, skip?=0, all?=false}` → `{root, head, branch, upstream,
/// commits, more}`.
pub fn log(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    log_in(&w, p)
}

/// The repository a call is about: `root` when given (as `git.commit`), else that of the first
/// root that is in one.
pub(crate) fn repo_of(w: &Workspace, p: &Value) -> Result<RepoLoc, SvcError> {
    if opt_str(p, "root")?.is_some() {
        return git::pick_repo(w, p, false);
    }
    let mut refused: Option<String> = None;
    for root in &w.roots {
        match git::probe(w, root) {
            RepoProbe::Repo(loc) => return Ok(loc),
            RepoProbe::Refused(msg) => refused = Some(msg),
            RepoProbe::NotARepo => {}
        }
    }
    match refused {
        Some(msg) => Err(git::git_err(msg)),
        None => Err(SvcError::new(
            "E_NOREPO",
            "no Git repository is open in this folder",
        )),
    }
}

pub(crate) fn log_in(w: &Workspace, p: &Value) -> SvcResult {
    let limit = clamp_int(p, "limit", 1, MAX_LIMIT, DEFAULT_LIMIT);
    let skip = clamp_int(p, "skip", 0, MAX_SKIP, 0);
    let all = opt_bool(p, "all", false);
    git::require_git()?;
    let loc = repo_of(w, p)?;
    let top = loc.top.as_path();
    let head = head_commit(top)?;
    let branch = current_branch(top)?;
    let upstream = upstream_ref(top)?;
    let shown_upstream = upstream.as_deref().map(short_remote);
    let mut result = json!({
        "root": display(top), "head": head, "branch": branch, "upstream": shown_upstream,
        "commits": [], "more": false,
    });
    // No commit yet: nothing to show (and `git log` would fail on HEAD).
    if head.is_none() {
        return Ok(result);
    }
    let count = format!("--max-count={}", limit + 1);
    let skip_arg = format!("--skip={skip}");
    let mut args: Vec<&str> = vec![
        "-c",
        "log.showSignature=false",
        "log",
        "--topo-order",
        "--decorate=full",
        FORMAT,
        count.as_str(),
        skip_arg.as_str(),
    ];
    if all {
        args.extend(["--branches", "--remotes", "--tags", "HEAD"]);
    } else {
        args.push("HEAD");
        if let Some(u) = upstream.as_deref() {
            args.push(u);
        }
    }
    // Revisions only: a file named like a branch must not turn into a path.
    args.push("--");
    let out = run_git(top, &args, None, LOG_TIMEOUT, OnTimeout::Kill)?;
    if out.code != 0 {
        return Err(git_fail("log", &out));
    }
    let mut commits = parse_log(&String::from_utf8_lossy(&out.stdout));
    let wanted = usize::try_from(limit).unwrap_or(usize::MAX);
    let more = commits.len() > wanted;
    commits.truncate(wanted);
    let list: Vec<Value> = commits.iter().map(commit_value).collect();
    if let Some(obj) = result.as_object_mut() {
        obj.insert("commits".to_string(), Value::Array(list));
        obj.insert("more".to_string(), Value::Bool(more));
    }
    Ok(result)
}

fn commit_value(c: &LogCommit) -> Value {
    let refs: Vec<Value> = c.refs.iter().map(ref_value).collect();
    json!({
        "hash": c.hash, "parents": c.parents, "subject": c.subject, "author": c.author,
        "email": c.email, "date": c.date, "refs": refs,
    })
}

fn ref_value(r: &LogRef) -> Value {
    json!({"name": r.name, "kind": r.kind})
}

/// The commit HEAD points at, or `None` before the first commit.
fn head_commit(top: &Path) -> Result<Option<String>, SvcError> {
    let out = git::git_op(top, &["rev-parse", "-q", "--verify", "HEAD^{commit}"])?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let ok = out.code == 0 && is_hash(&text);
    Ok(ok.then_some(text))
}

/// The checked-out branch, or `None` when HEAD is detached.
pub(crate) fn current_branch(top: &Path) -> Result<Option<String>, SvcError> {
    let out = git::git_op(top, &["symbolic-ref", "--short", "-q", "HEAD"])?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let ok = out.code == 0 && !name.is_empty() && !name.starts_with('-');
    Ok(ok.then_some(name))
}

/// The full name of the branch's upstream (`refs/remotes/origin/main`) when it is set and exists.
fn upstream_ref(top: &Path) -> Result<Option<String>, SvcError> {
    let args = ["rev-parse", "--symbolic-full-name", "@{upstream}"];
    let out = git::git_op(top, &args)?;
    if out.code != 0 {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let name = text.lines().next().unwrap_or_default().trim().to_string();
    let ok = name.starts_with("refs/") && !name.contains("..");
    Ok(ok.then_some(name))
}

/// `refs/remotes/origin/main` → `origin/main`; `refs/heads/x` → `x`.
fn short_remote(full: &str) -> String {
    if let Some(rest) = full.strip_prefix("refs/remotes/") {
        return rest.to_string();
    }
    full.strip_prefix("refs/heads/").unwrap_or(full).to_string()
}

pub(crate) fn is_hash(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(is_lower_hex)
}

fn cap(text: &str) -> String {
    text.chars().take(FIELD_CAP).collect()
}

/// The commits of `git log` with [`FORMAT`]; malformed records are skipped.
pub(crate) fn parse_log(text: &str) -> Vec<LogCommit> {
    let mut out = Vec::new();
    for record in text.split('\u{1e}') {
        let record = record.trim_start_matches(['\n', '\r']);
        if record.is_empty() {
            continue;
        }
        let fields: Vec<&str> = record.splitn(7, '\u{1f}').collect();
        let [hash, parents, author, email, date, refs, subject] = fields.as_slice() else {
            continue;
        };
        if !is_hash(hash) {
            continue;
        }
        let parents: Vec<String> = parents
            .split_whitespace()
            .filter(|p| is_hash(p))
            .map(str::to_string)
            .collect();
        out.push(LogCommit {
            hash: (*hash).to_string(),
            parents,
            subject: cap(subject.trim_end_matches(['\n', '\r'])),
            author: cap(author),
            email: cap(email),
            date: date.trim().parse().unwrap_or(0),
            refs: parse_refs(refs),
        });
    }
    out
}

/// The refs of `%D` with `--decorate=full`: "HEAD -> refs/heads/main, refs/remotes/origin/main,
/// tag: refs/tags/v1". A remote's HEAD, the stash and notes are left out.
pub(crate) fn parse_refs(text: &str) -> Vec<LogRef> {
    let mut out = Vec::new();
    let mut add = |name: &str, kind: &'static str| {
        if !name.is_empty() {
            out.push(LogRef {
                name: cap(name),
                kind,
            });
        }
    };
    for part in text.split(", ") {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(rest) = part.strip_prefix("HEAD -> ") {
            add(rest.strip_prefix("refs/heads/").unwrap_or(rest), "head");
        } else if part == "HEAD" {
            add("HEAD", "head");
        } else if let Some(tag) = part.strip_prefix("tag: ") {
            add(tag.strip_prefix("refs/tags/").unwrap_or(tag), "tag");
        } else if let Some(branch) = part.strip_prefix("refs/heads/") {
            add(branch, "branch");
        } else if let Some(remote) = part.strip_prefix("refs/remotes/") {
            if !remote.ends_with("/HEAD") {
                add(remote, "remote");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::test_workspace;
    use crate::git::{git_op, test_git_env};
    use std::path::PathBuf;

    const H1: &str = "1111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222";
    const H3: &str = "3333333333333333333333333333333333333333";

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = git_op(dir, args).unwrap();
        assert_eq!(out.code, 0, "git {args:?}: {}", out.stderr);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn commit(dir: &Path, file: &str, subject: &str) -> String {
        std::fs::write(dir.join(file), format!("{subject}\n")).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", subject]);
        git(dir, &["rev-parse", "HEAD"])
    }

    fn refs(list: &[(&str, &'static str)]) -> Vec<LogRef> {
        let mut out = Vec::new();
        for &(name, kind) in list {
            let name = name.to_string();
            out.push(LogRef { name, kind });
        }
        out
    }

    fn subjects(r: &Value) -> Vec<String> {
        let mut out = Vec::new();
        for c in r["commits"].as_array().unwrap() {
            out.push(c["subject"].as_str().unwrap().to_string());
        }
        out
    }

    fn commit_of<'a>(r: &'a Value, subject: &str) -> &'a Value {
        let list = r["commits"].as_array().unwrap();
        list.iter().find(|c| c["subject"] == subject).unwrap()
    }

    #[test]
    fn refs_of_a_decoration() {
        let text = "HEAD -> refs/heads/main, refs/remotes/origin/main, refs/remotes/origin/HEAD, \
                    tag: refs/tags/v1.0, refs/heads/side, refs/stash";
        let expected = refs(&[
            ("main", "head"),
            ("origin/main", "remote"),
            ("v1.0", "tag"),
            ("side", "branch"),
        ]);
        assert_eq!(parse_refs(text), expected);
        let detached = refs(&[("HEAD", "head"), ("x", "branch")]);
        assert_eq!(parse_refs("HEAD, refs/heads/x"), detached);
        assert!(parse_refs("").is_empty());
        assert_eq!(short_remote("refs/remotes/origin/main"), "origin/main");
        assert_eq!(short_remote("refs/heads/dev"), "dev");
    }

    #[test]
    fn records_of_a_log() {
        let text = format!(
            "{H3}\u{1f}{H2} {H1}\u{1f}Ann\u{1f}ann@example.com\u{1f}1700000000\u{1f}\
             HEAD -> refs/heads/main\u{1f}Merge side\u{1e}\n\
             {H2}\u{1f}\u{1f}Bob\u{1f}bob@example.com\u{1f}1690000000\u{1f}\u{1f}\
             first: a, b\u{1e}\n\
             not a commit\u{1e}\n"
        );
        let list = parse_log(&text);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].hash, H3);
        assert_eq!(list[0].parents, vec![H2.to_string(), H1.to_string()]);
        assert_eq!(list[0].author, "Ann");
        assert_eq!(list[0].email, "ann@example.com");
        assert_eq!(list[0].date, 1_700_000_000);
        assert_eq!(list[0].refs, refs(&[("main", "head")]));
        assert_eq!(list[1].subject, "first: a, b");
        assert!(list[1].parents.is_empty());
        assert!(list[1].refs.is_empty());
        assert!(is_hash(H1));
        assert!(!is_hash("HEAD"));
    }

    #[test]
    fn the_log_of_a_repository() {
        if !test_git_env() {
            return;
        }
        let dir = temp_root("gitlog");
        let w = test_workspace(vec![dir.clone()]);
        git(&dir, &["init", "-q"]);
        // No commit yet: an empty list.
        let r = log_in(&w, &json!({})).unwrap();
        assert_eq!(r["commits"], json!([]));
        assert_eq!(r["head"], Value::Null);
        assert_eq!(r["branch"], "main");

        let one = commit(&dir, "a.txt", "one");
        git(&dir, &["tag", "v1"]);
        git(&dir, &["checkout", "-q", "-b", "side"]);
        let two = commit(&dir, "b.txt", "two");
        git(&dir, &["checkout", "-q", "main"]);
        let three = commit(&dir, "c.txt", "three");
        git(&dir, &["merge", "-q", "--no-ff", "-m", "merge", "side"]);
        let merge = git(&dir, &["rev-parse", "HEAD"]);
        // A branch HEAD does not reach.
        git(&dir, &["checkout", "-q", "-b", "other", one.as_str()]);
        commit(&dir, "d.txt", "four");
        git(&dir, &["checkout", "-q", "main"]);

        let r = log_in(&w, &json!({})).unwrap();
        assert_eq!(r["root"], display(&dir));
        assert_eq!(r["head"], merge);
        assert_eq!(r["upstream"], Value::Null);
        assert_eq!(r["more"], false);
        let got = subjects(&r);
        assert_eq!(got.len(), 4, "{got:?}");
        assert_eq!(got[0], "merge");
        assert_eq!(got[3], "one");
        let m = commit_of(&r, "merge");
        assert_eq!(m["parents"], json!([three, two]));
        assert_eq!(m["refs"], json!([{"name": "main", "kind": "head"}]));
        assert_eq!(m["author"], "Test");
        assert!(m["date"].as_i64().unwrap() > 1_000_000_000);
        let first = commit_of(&r, "one");
        assert_eq!(first["parents"], json!([]));
        assert_eq!(first["refs"], json!([{"name": "v1", "kind": "tag"}]));
        let side = json!([{"name": "side", "kind": "branch"}]);
        assert_eq!(commit_of(&r, "two")["refs"], side);

        // Every branch: "four" too.
        let all = log_in(&w, &json!({"all": true})).unwrap();
        let got = subjects(&all);
        assert_eq!(got.len(), 5, "{got:?}");
        assert!(got.contains(&"four".to_string()));

        // Pages.
        let page = log_in(&w, &json!({"limit": 2})).unwrap();
        assert_eq!(subjects(&page).len(), 2);
        assert_eq!(page["more"], true);
        let rest = log_in(&w, &json!({"limit": 10, "skip": 2})).unwrap();
        assert_eq!(subjects(&rest).len(), 2);
        assert_eq!(rest["more"], false);

        // Detached: HEAD is a ref of its own.
        git(&dir, &["checkout", "-q", "--detach", one.as_str()]);
        let r = log_in(&w, &json!({"limit": 1})).unwrap();
        assert_eq!(r["branch"], Value::Null);
        let head_refs = r["commits"][0]["refs"].as_array().unwrap().clone();
        let detached = json!({"name": "HEAD", "kind": "head"});
        assert!(head_refs.contains(&detached));

        let p = json!({"root": display(&dir.join("elsewhere"))});
        assert_eq!(log_in(&w, &p).unwrap_err().code, "E_NOREPO");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_repository() {
        if !test_git_env() {
            return;
        }
        let dir = temp_root("gitlog-none");
        let w = test_workspace(vec![dir.clone()]);
        assert_eq!(log_in(&w, &json!({})).unwrap_err().code, "E_NOREPO");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
