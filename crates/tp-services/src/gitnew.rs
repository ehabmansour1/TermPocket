//! `git.createRepo`: a new folder `<parent>/<name>` with a repository on branch `main`, its start
//! files and a first commit, opened as a workspace. `git.setIdentity`: git's global user.name and
//! user.email. git runs with argv only (no shell), in the new folder; only a folder this call
//! created is ever removed.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::git::{self, git_fail, run_git_env, GitOut, OnTimeout, RepoProbe, COMMIT_TIMEOUT};
use crate::params::{opt_bool, opt_str, req_str};
use crate::svccore::{Caller, Core};
use crate::util::{display, path_starts_with, same_path};

/// Longest repository name (GitHub's limit).
const MAX_NAME: usize = 100;
/// Longest description, in characters.
const MAX_DESCRIPTION: usize = 300;
const MAX_USER_NAME: usize = 100;
const MAX_EMAIL: usize = 254;
const STEP_TIMEOUT: Duration = Duration::from_secs(20);

const NAME_CHARS: &str = "use only letters, digits, '.', '-' and '_' (at most 100 characters)";
const NAME_END: &str = "a repository name cannot end with .git or .";
const DESCRIPTION_LONG: &str = "the description is too long (at most 300 characters)";
const OWN_FOLDERS: &str = "TermPocket's own folders cannot hold repositories";
const NO_IDENTITY: &str = "Git does not know who you are yet: set your name and email \
                           (git config --global user.name / user.email) before the first commit";
const SIGNING_HINT: &str = " (commit.gpgsign is on and signing failed)";
const SLOW_FIRST_COMMIT: &str = "the first commit is taking longer than 25 s (git hooks or \
                                 signing?): it may still complete, then open the folder";
const ENTER_NAME: &str = "enter a name of at most 100 characters";
const ENTER_EMAIL: &str = "enter an email address like name@example.com";
const FIRST_COMMIT_MESSAGE: &str = "Initial commit\n";
const BRANCH: &str = "main";
const HEAD_REF: &str = "refs/heads/main";

/// The `.gitignore` templates, one per line: `<kind> <entries…>`. Each also gets `.DS_Store`.
const GITIGNORES: &str = "\
node node_modules/ dist/ build/ coverage/ .env .env.* !.env.example npm-debug.log* yarn-error.log*
python __pycache__/ *.py[cod] .venv/ venv/ build/ dist/ *.egg-info/ .pytest_cache/ .mypy_cache/ .env
rust /target/ **/*.rs.bk
go /bin/ *.exe *.test *.out .env
java target/ build/ out/ .gradle/ *.class *.jar .idea/ *.iml
dotnet bin/ obj/ .vs/ *.user *.suo TestResults/
";

// ---- names, descriptions and start files ---------------------------------------------------

/// A name GitHub accepts that is also a safe folder name everywhere: `[A-Za-z0-9._-]{1,100}`,
/// not ending with `.` or `.git`, and no Windows device name before the first `.`.
pub(crate) fn valid_repo_name(name: &str) -> Result<(), SvcError> {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
    if name.is_empty() || name.len() > MAX_NAME || !name.bytes().all(allowed) {
        return Err(SvcError::new("E_BADPARAM", NAME_CHARS));
    }
    let lower = name.to_ascii_lowercase();
    if name.ends_with('.') || lower.ends_with(".git") {
        return Err(SvcError::new("E_BADPARAM", NAME_END));
    }
    let base = name.split('.').next().unwrap_or_default();
    if is_device_name(base) {
        let msg = format!("\"{base}\" is reserved on Windows: choose another name");
        return Err(SvcError::new("E_BADPARAM", msg));
    }
    Ok(())
}

/// CON, PRN, AUX, NUL, COM1-COM9 and LPT1-LPT9, in any case.
fn is_device_name(base: &str) -> bool {
    let upper = base.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let com = upper.strip_prefix("COM");
    let Some(digit) = com.or_else(|| upper.strip_prefix("LPT")) else {
        return false;
    };
    digit.len() == 1 && digit != "0" && digit.bytes().all(|b| b.is_ascii_digit())
}

/// Control characters become spaces, then the text is trimmed: at most 300 characters.
pub(crate) fn clean_description(raw: &str) -> Result<String, SvcError> {
    let spaced: String = raw.chars().map(space_control).collect();
    let cleaned = spaced.trim().to_string();
    if cleaned.chars().count() > MAX_DESCRIPTION {
        return Err(SvcError::new("E_BADPARAM", DESCRIPTION_LONG));
    }
    Ok(cleaned)
}

fn space_control(c: char) -> char {
    if c.is_control() {
        ' '
    } else {
        c
    }
}

/// The `.gitignore` of a template: `None` for "none", E_BADPARAM for an unknown one.
fn gitignore_text(kind: &str) -> Result<Option<String>, SvcError> {
    if kind == "none" {
        return Ok(None);
    }
    for line in GITIGNORES.lines() {
        let mut words = line.split_whitespace();
        if words.next() != Some(kind) {
            continue;
        }
        let mut text = String::new();
        for entry in words.chain([".DS_Store"]) {
            text.push_str(entry);
            text.push('\n');
        }
        return Ok(Some(text));
    }
    Err(SvcError::bad_param("gitignore"))
}

/// `# <name>`, then the description as a paragraph of its own.
fn readme_text(name: &str, description: &str) -> String {
    if description.is_empty() {
        return format!("# {name}\n");
    }
    format!("# {name}\n\n{description}\n")
}

// ---- git.createRepo ------------------------------------------------------------------------

/// What `git.createRepo` makes.
struct Plan {
    name: String,
    readme: bool,
    gitignore: Option<String>,
    description: String,
    nested: bool,
}

impl Plan {
    fn read(p: &Value) -> Result<Plan, SvcError> {
        let name = req_str(p, "name")?;
        valid_repo_name(name)?;
        let raw = opt_str(p, "description")?.unwrap_or_default();
        let kind = opt_str(p, "gitignore")?.unwrap_or("none");
        Ok(Plan {
            name: name.to_string(),
            readme: opt_bool(p, "readme", true),
            gitignore: gitignore_text(kind)?,
            description: clean_description(raw)?,
            nested: opt_bool(p, "nested", false),
        })
    }
}

/// Test hooks: a step that fails once the folder exists, and git environment for the identity
/// probe. Both are empty outside the tests.
#[derive(Default)]
struct Hooks<'a> {
    fail_at: Option<&'a str>,
    env: &'a [(&'a str, &'a OsStr)],
}

/// A failure once the folder exists, and whether the folder goes with it.
enum After {
    Remove(SvcError),
    Keep(SvcError),
}

impl From<SvcError> for After {
    fn from(e: SvcError) -> After {
        After::Remove(e)
    }
}

/// `git.createRepo {parent, name, readme?=true, gitignore?="none", description?="",
/// nested?=false}` → `{path, ws, info, branch:"main", commit}`. The new folder is opened as a
/// workspace (so it is on top of Recent); the caller joins no room.
pub fn create_repo(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    create_with(core, p, &Hooks::default())
}

fn create_with(core: &Arc<Core>, p: &Value, hooks: &Hooks) -> SvcResult {
    let plan = Plan::read(p)?;
    let parent = parent_dir(core, req_str(p, "parent")?)?;
    git::require_git()?;
    // The workspace is opened at the end: fail before anything is created.
    core.machine_id()?;
    if !plan.nested {
        refuse_in_repo(&parent)?;
    }
    let target = make_folder(&parent, &plan.name)?;
    match fill(core, &target, &plan, hooks) {
        Ok(result) => Ok(result),
        Err(After::Keep(e)) => Err(e),
        Err(After::Remove(e)) => {
            remove_new(core, &target);
            Err(e)
        }
    }
}

/// The parent folder: absolute, existing, canonical, a folder, and not under TermPocket's own
/// config or data folders (the rules of `workspace.open` and the folder browser).
fn parent_dir(core: &Core, input: &str) -> Result<PathBuf, SvcError> {
    let raw = Path::new(input);
    if input.trim().is_empty() || input.contains('\0') || !raw.is_absolute() {
        return Err(SvcError::bad_param("parent"));
    }
    let canon = dunce::canonicalize(raw).map_err(|e| SvcError::io("open", input, &e))?;
    if !canon.is_dir() {
        let msg = format!("{input} is not a folder");
        return Err(SvcError::new("E_NOTDIR", msg));
    }
    for own in core.data_paths() {
        let own = dunce::canonicalize(own).unwrap_or_else(|_| own.to_path_buf());
        if path_starts_with(&canon, &own) {
            return Err(SvcError::new("E_REFUSED", OWN_FOLDERS));
        }
    }
    Ok(canon)
}

/// E_INREPO when `parent` is inside a repository; `data.repo` is its top folder.
fn refuse_in_repo(parent: &Path) -> Result<(), SvcError> {
    let RepoProbe::Repo(loc) = git::repo_loc(parent) else {
        return Ok(());
    };
    let top = display(&loc.top);
    let shown = display(parent);
    let msg = format!("{shown} is inside the Git repository {top}");
    let e = SvcError::new("E_INREPO", msg);
    Err(e.with_data(json!({ "repo": top })))
}

/// Creates `<parent>/<name>` (never an existing one) and checks that it is where it was meant
/// to be (a junction swapped in meanwhile would put it elsewhere).
fn make_folder(parent: &Path, name: &str) -> Result<PathBuf, SvcError> {
    let target = parent.join(name);
    let shown = display(&target);
    if let Err(e) = std::fs::create_dir(&target) {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(SvcError::exists(&shown));
        }
        return Err(SvcError::io("create", &shown, &e));
    }
    let canon = dunce::canonicalize(&target).ok();
    let up = canon.as_deref().and_then(Path::parent);
    let in_place = up.is_some_and(|up| same_path(up, parent));
    match canon {
        Some(canon) if in_place => Ok(canon),
        _ => {
            // Still empty: remove_dir never takes anything else with it.
            let _ = std::fs::remove_dir(&target);
            let msg = format!("{shown} changed while it was being created");
            Err(SvcError::new("E_REFUSED", msg))
        }
    }
}

/// Removes the folder this call created, after a failure.
fn remove_new(core: &Core, target: &Path) {
    if let Err(why) = std::fs::remove_dir_all(target) {
        let shown = display(target);
        core.log(&format!(
            "could not remove {shown} after a failed create: {why}"
        ));
    }
}

fn fail_here(hooks: &Hooks, step: &str) -> Result<(), SvcError> {
    if hooks.fail_at == Some(step) {
        return Err(SvcError::new("E_IO", format!("test failure at {step}")));
    }
    Ok(())
}

/// init, the branch, the identity check, the files, add, the first commit, then open.
fn fill(core: &Arc<Core>, target: &Path, plan: &Plan, hooks: &Hooks) -> Result<Value, After> {
    run_step(target, &["init", "-q"], "init")?;
    fail_here(hooks, "init")?;
    let branch = ["symbolic-ref", "HEAD", HEAD_REF];
    run_step(target, &branch, "symbolic-ref")?;
    let (name, email) = identity(target, hooks.env)?;
    if name.is_none() || email.is_none() {
        let e = SvcError::new("E_GIT_IDENTITY", NO_IDENTITY);
        let data = json!({"name": name, "email": email});
        return Err(After::Remove(e.with_data(data)));
    }
    let wrote = write_files(target, plan)?;
    fail_here(hooks, "files")?;
    run_step(target, &["add", "-A"], "add")?;
    first_commit(target, !wrote)?;
    let commit = head_commit(target);
    fail_here(hooks, "open")?;
    let info = crate::workspace::open_folder(core, target)?;
    let ws = info.get("ws").cloned().unwrap_or(Value::Null);
    Ok(json!({
        "path": display(target), "ws": ws, "info": info, "branch": BRANCH, "commit": commit,
    }))
}

fn run_step(target: &Path, args: &[&str], sub: &str) -> Result<(), SvcError> {
    let out = git::git_op(target, args)?;
    if out.code != 0 {
        return Err(git_fail(sub, &out));
    }
    Ok(())
}

/// user.name and user.email as git sees them in `target` (so `includeIf` applies).
fn identity(
    target: &Path,
    env: &[(&str, &OsStr)],
) -> Result<(Option<String>, Option<String>), SvcError> {
    let name = config_value(target, "user.name", env)?;
    let email = config_value(target, "user.email", env)?;
    Ok((name, email))
}

fn config_value(
    target: &Path,
    key: &str,
    env: &[(&str, &OsStr)],
) -> Result<Option<String>, SvcError> {
    let args = ["config", "--get", key];
    let out = run_git_env(target, &args, None, STEP_TIMEOUT, OnTimeout::Kill, env)?;
    Ok(config_text(&out))
}

/// The value a `git config --get` printed: `None` when unset (exit 1) or blank.
fn config_text(out: &GitOut) -> Option<String> {
    if out.code != 0 {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// README.md and .gitignore, with LF line ends. True when a file was written.
fn write_files(target: &Path, plan: &Plan) -> Result<bool, SvcError> {
    let mut files: Vec<(&str, String)> = Vec::new();
    if plan.readme {
        let text = readme_text(&plan.name, &plan.description);
        files.push(("README.md", text));
    }
    if let Some(text) = &plan.gitignore {
        files.push((".gitignore", text.clone()));
    }
    for (file, text) in &files {
        let path = target.join(file);
        if let Err(e) = std::fs::write(&path, text) {
            return Err(SvcError::io("write", &display(&path), &e));
        }
    }
    Ok(!files.is_empty())
}

/// The first commit (empty when no file was written). One still running at 25 s is left to
/// finish, and the folder is kept.
fn first_commit(target: &Path, empty: bool) -> Result<(), After> {
    let mut args = vec!["commit", "-q"];
    if empty {
        args.push("--allow-empty");
    }
    args.extend(["-F", "-"]);
    let message = Some(FIRST_COMMIT_MESSAGE.as_bytes());
    let run = git::run_git(target, &args, message, COMMIT_TIMEOUT, OnTimeout::Leave);
    let out = match run {
        Ok(out) => out,
        Err(e) if e.code == "E_TIMEOUT" => return Err(After::Keep(slow_first_commit())),
        Err(e) => return Err(After::Remove(e)),
    };
    if out.code != 0 {
        let mut e = git_fail("commit", &out);
        let lower = out.stderr.to_lowercase();
        if lower.contains("gpg") || lower.contains("signing") {
            e.message.push_str(SIGNING_HINT);
        }
        return Err(After::Remove(e));
    }
    Ok(())
}

fn slow_first_commit() -> SvcError {
    SvcError::timeout(SLOW_FIRST_COMMIT)
}

fn head_commit(target: &Path) -> Option<String> {
    let out = git::git_op(target, &["rev-parse", "HEAD"]).ok()?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.code == 0 && !sha.is_empty()).then_some(sha)
}

// ---- git.setIdentity -----------------------------------------------------------------------

/// `git.setIdentity {name, email}` → `{name, email}`: `git config --global` for both.
pub fn set_identity(_core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    set_identity_env(p, &[])
}

fn set_identity_env(p: &Value, env: &[(&str, &OsStr)]) -> SvcResult {
    let name = user_name(opt_str(p, "name")?.unwrap_or_default())?;
    let email = user_email(opt_str(p, "email")?.unwrap_or_default())?;
    git::require_git()?;
    let cwd = std::env::temp_dir();
    for (key, value) in [("user.name", &name), ("user.email", &email)] {
        // `--` ends the options: a value that starts with '-' stays a value.
        let args = ["config", "--global", "--", key, value.as_str()];
        let out = run_git_env(&cwd, &args, None, STEP_TIMEOUT, OnTimeout::Kill, env)?;
        if out.code != 0 {
            return Err(git_fail("config", &out));
        }
    }
    Ok(json!({"name": name, "email": email}))
}

/// 1..=100 characters after trimming, no control characters.
fn user_name(raw: &str) -> Result<String, SvcError> {
    let name = raw.trim();
    let len = name.chars().count();
    if len == 0 || len > MAX_USER_NAME || name.chars().any(char::is_control) {
        return Err(SvcError::new("E_BADPARAM", ENTER_NAME));
    }
    Ok(name.to_string())
}

/// 3..=254 characters, exactly one '@', no whitespace, control characters, '<' or '>'.
fn user_email(raw: &str) -> Result<String, SvcError> {
    let email = raw.trim();
    let len = email.chars().count();
    let ats = email.matches('@').count();
    let odd = |c: char| c.is_whitespace() || c.is_control() || c == '<' || c == '>';
    if !(3..=MAX_EMAIL).contains(&len) || ats != 1 || email.chars().any(odd) {
        return Err(SvcError::new("E_BADPARAM", ENTER_EMAIL));
    }
    Ok(email.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_git_env;
    use crate::svccore::test_core;

    fn code(r: SvcResult) -> &'static str {
        match r {
            Ok(v) => panic!("expected an error, got {v}"),
            Err(e) => e.code,
        }
    }

    fn git_text(dir: &Path, args: &[&str]) -> String {
        let out = git::git_op(dir, args).unwrap();
        assert_eq!(out.code, 0, "git {args:?}: {}", out.stderr);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// `<base>/work`: outside the core's config and data folders.
    fn work(base: &Path) -> PathBuf {
        let dir = base.join("work");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn params(parent: &Path, name: &str) -> Value {
        json!({"parent": display(parent), "name": name})
    }

    fn out(code: i32, stdout: &str) -> GitOut {
        GitOut {
            code,
            stdout: stdout.as_bytes().to_vec(),
            stderr: String::new(),
        }
    }

    #[test]
    fn repository_names() {
        for good in "demo my-app_2 a.b x .hidden con-tools COM0 LPT10".split(' ') {
            assert!(valid_repo_name(good).is_ok(), "{good}");
        }
        assert!(valid_repo_name(&"a".repeat(100)).is_ok());
        let long = "a".repeat(101);
        let bad = ["", "a b", "a/b", "a\\b", "ä", "x:y", long.as_str()];
        for name in bad {
            let e = valid_repo_name(name).unwrap_err();
            assert_eq!((e.code, e.message.as_str()), ("E_BADPARAM", NAME_CHARS));
        }
        for name in ". .. x. demo.git demo.GIT .git con.git".split(' ') {
            assert_eq!(valid_repo_name(name).unwrap_err().message, NAME_END);
        }
        for (name, base) in [("con", "con"), ("NUL.txt", "NUL"), ("com1", "com1")] {
            let e = valid_repo_name(name).unwrap_err();
            let expected = format!("\"{base}\" is reserved on Windows: choose another name");
            assert_eq!(e.message, expected);
        }
        assert!(valid_repo_name("Lpt9.x").is_err());
    }

    #[test]
    fn descriptions_and_templates() {
        assert_eq!(clean_description("  a\tb\nc \u{7}").unwrap(), "a b c");
        assert_eq!(clean_description("").unwrap(), "");
        assert!(clean_description(&"é".repeat(300)).is_ok());
        let e = clean_description(&"x".repeat(301)).unwrap_err();
        assert_eq!(e.message, DESCRIPTION_LONG);
        assert_eq!(gitignore_text("none").unwrap(), None);
        for kind in "node python rust go java dotnet".split(' ') {
            let text = gitignore_text(kind).unwrap().unwrap();
            assert!(text.ends_with("\n.DS_Store\n"), "{kind}");
            assert!(!text.contains('\r') && !text.contains(' '), "{kind}");
        }
        let node = gitignore_text("node").unwrap().unwrap();
        assert!(node.starts_with("node_modules/\n"));
        assert!(node.contains("\n!.env.example\n"));
        let e = gitignore_text("cobol").unwrap_err();
        assert_eq!(e.code, "E_BADPARAM");
        assert_eq!(readme_text("demo", ""), "# demo\n");
        assert_eq!(readme_text("demo", "A tool."), "# demo\n\nA tool.\n");
    }

    #[test]
    fn identity_values_and_checks() {
        let set = config_text(&out(0, "  Some Body \n"));
        assert_eq!(set.as_deref(), Some("Some Body"));
        assert_eq!(config_text(&out(1, "")), None);
        assert_eq!(config_text(&out(0, " \n")), None);
        assert_eq!(user_name("  A B ").unwrap(), "A B");
        assert!(user_name(" ").is_err());
        assert!(user_name("a\u{1}b").is_err());
        assert!(user_name(&"n".repeat(101)).is_err());
        assert_eq!(user_email(" a@b.c ").unwrap(), "a@b.c");
        for bad in ["", "a@", "ab", "a@b@c", "a b@c", "<a@b>", "a@b\u{0}"] {
            assert!(user_email(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn create_a_repository_with_files() {
        if !test_git_env() {
            return;
        }
        let (core, base) = test_core("gitnew-create");
        let parent = work(&base);
        let mut p = params(&parent, "demo");
        p["gitignore"] = json!("node");
        p["description"] = json!(" A demo\n");
        let r = create_with(&core, &p, &Hooks::default()).unwrap();
        let dir = parent.join("demo");
        assert_eq!(r["path"], display(&dir));
        assert_eq!(r["branch"], "main");
        assert_eq!(r["info"]["isGit"], true);
        assert_eq!(r["ws"], r["info"]["ws"]);
        let head = git_text(&dir, &["rev-parse", "HEAD"]);
        assert_eq!(r["commit"], head);
        let branch = git_text(&dir, &["symbolic-ref", "--short", "HEAD"]);
        assert_eq!(branch, "main");
        assert_eq!(git_text(&dir, &["rev-list", "--count", "HEAD"]), "1");
        let subject = git_text(&dir, &["log", "-1", "--format=%s"]);
        assert_eq!(subject, "Initial commit");
        assert_eq!(git_text(&dir, &["ls-files"]), ".gitignore\nREADME.md");
        let readme = std::fs::read_to_string(dir.join("README.md")).unwrap();
        assert_eq!(readme, "# demo\n\nA demo\n");
        let ignore = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert!(ignore.starts_with("node_modules/\n"));
        // The workspace is known (in Recent) and no room was joined.
        let ws = r["ws"].as_str().unwrap();
        assert!(core.workspace_by_id(ws).is_ok());
        assert_eq!(core.room_size(ws), 0);
        // Again: the folder exists now.
        let again = create_with(&core, &params(&parent, "demo"), &Hooks::default());
        let e = again.unwrap_err();
        assert_eq!(e.code, "E_EXISTS");
        assert!(e.message.ends_with("already exists"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_empty_first_commit() {
        if !test_git_env() {
            return;
        }
        let (core, base) = test_core("gitnew-empty");
        let parent = work(&base);
        let mut p = params(&parent, "bare-start");
        p["readme"] = json!(false);
        let r = create_with(&core, &p, &Hooks::default()).unwrap();
        let dir = parent.join("bare-start");
        assert!(r["commit"].is_string());
        assert_eq!(git_text(&dir, &["ls-files"]), "");
        assert_eq!(git_text(&dir, &["rev-list", "--count", "HEAD"]), "1");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bad_parameters_create_nothing() {
        let (core, base) = test_core("gitnew-bad");
        let parent = work(&base);
        let none = Hooks::default();
        let slash = params(&parent, "a/b");
        assert_eq!(code(create_with(&core, &slash, &none)), "E_BADPARAM");
        let mut p = params(&parent, "ok");
        p["gitignore"] = json!("cobol");
        assert_eq!(code(create_with(&core, &p, &none)), "E_BADPARAM");
        let relative = json!({"parent": "relative/dir", "name": "ok"});
        assert_eq!(code(create_with(&core, &relative, &none)), "E_BADPARAM");
        let missing = params(&parent.join("missing"), "ok");
        assert_eq!(code(create_with(&core, &missing, &none)), "E_NOTFOUND");
        let file = parent.join("file.txt");
        std::fs::write(&file, "x").unwrap();
        let in_file = params(&file, "ok");
        assert_eq!(code(create_with(&core, &in_file, &none)), "E_NOTDIR");
        // TermPocket's own folders.
        let own = core.data_dir.join("inside");
        std::fs::create_dir_all(&own).unwrap();
        let e = create_with(&core, &params(&own, "ok"), &none).unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("E_REFUSED", OWN_FOLDERS));
        let config = params(&core.config_dir, "ok");
        assert_eq!(code(create_with(&core, &config, &none)), "E_REFUSED");
        assert!(!parent.join("ok").exists());
        assert!(!own.join("ok").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inside_another_repository() {
        if !test_git_env() {
            return;
        }
        let (core, base) = test_core("gitnew-nested");
        let outer = work(&base).join("outer");
        std::fs::create_dir_all(&outer).unwrap();
        git_text(&outer, &["init", "-q"]);
        let mut p = params(&outer, "inner");
        let e = create_with(&core, &p, &Hooks::default()).unwrap_err();
        assert_eq!(e.code, "E_INREPO");
        assert!(e.message.contains(" is inside the Git repository "));
        let data = e.data.unwrap();
        let repo = PathBuf::from(data["repo"].as_str().unwrap());
        assert!(same_path(&repo, &outer));
        assert!(!outer.join("inner").exists());
        p["nested"] = json!(true);
        let r = create_with(&core, &p, &Hooks::default()).unwrap();
        let inner = outer.join("inner");
        assert_eq!(r["path"], display(&inner));
        let top = git_text(&inner, &["rev-parse", "--show-toplevel"]);
        assert!(same_path(&dunce::canonicalize(top).unwrap(), &inner));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_failed_step_removes_the_new_folder() {
        if !test_git_env() {
            return;
        }
        let (core, base) = test_core("gitnew-rollback");
        let parent = work(&base);
        let p = params(&parent, "gone");
        for step in ["init", "files", "open"] {
            let hooks = Hooks {
                fail_at: Some(step),
                env: &[],
            };
            let e = create_with(&core, &p, &hooks).unwrap_err();
            assert_eq!(e.message, format!("test failure at {step}"));
            assert!(!parent.join("gone").exists(), "{step}");
        }
        // A folder that was there before is never touched.
        let kept = parent.join("kept");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("f.txt"), "x").unwrap();
        let p = params(&parent, "kept");
        let e = create_with(&core, &p, &Hooks::default()).unwrap_err();
        assert_eq!(e.code, "E_EXISTS");
        assert!(kept.join("f.txt").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn no_identity_stops_before_the_files() {
        if !test_git_env() {
            return;
        }
        let (core, base) = test_core("gitnew-identity");
        let parent = work(&base);
        let empty = base.join("empty-gitconfig");
        std::fs::write(&empty, "").unwrap();
        let env = [
            ("GIT_CONFIG_GLOBAL", empty.as_os_str()),
            ("GIT_CONFIG_NOSYSTEM", OsStr::new("1")),
        ];
        // The probe on its own.
        let probe = parent.join("probe");
        std::fs::create_dir_all(&probe).unwrap();
        git_text(&probe, &["init", "-q"]);
        assert_eq!(identity(&probe, &env).unwrap(), (None, None));
        let (name, email) = identity(&probe, &[]).unwrap();
        assert_eq!(name.as_deref(), Some("Test"));
        assert_eq!(email.as_deref(), Some("test@example.com"));
        // Through createRepo: E_GIT_IDENTITY with what git knows, and the folder is gone.
        let hooks = Hooks {
            fail_at: None,
            env: &env,
        };
        let e = create_with(&core, &params(&parent, "who"), &hooks).unwrap_err();
        assert_eq!(e.code, "E_GIT_IDENTITY");
        assert_eq!(e.message, NO_IDENTITY);
        assert_eq!(e.data, Some(json!({"name": null, "email": null})));
        assert!(!parent.join("who").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn set_identity_writes_the_global_config_it_is_given() {
        if !test_git_env() {
            return;
        }
        let (_core, base) = test_core("gitnew-set-identity");
        let file = base.join("gitconfig");
        std::fs::write(&file, "").unwrap();
        let env = [("GIT_CONFIG_GLOBAL", file.as_os_str())];
        let p = json!({"name": "  -Dash Name ", "email": " someone@example.com "});
        let r = set_identity_env(&p, &env).unwrap();
        let expected = json!({"name": "-Dash Name", "email": "someone@example.com"});
        assert_eq!(r, expected);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("name = -Dash Name"), "{text}");
        assert!(text.contains("email = someone@example.com"), "{text}");
        let bad = json!({"name": "x", "email": "nope"});
        assert_eq!(code(set_identity_env(&bad, &env)), "E_BADPARAM");
        let no_name = json!({"email": "a@b.c"});
        assert_eq!(code(set_identity_env(&no_name, &env)), "E_BADPARAM");
        let _ = std::fs::remove_dir_all(&base);
    }
}
