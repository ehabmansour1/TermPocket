//! Wire types of the terminal-host pipe. Field order is wire order (serde keeps it; plain
//! `serde_json::Value` objects would sort their keys).
//!
//! - [`Meta1`]: the v1 session (`{id,title,shell,cwd,cols,rows,pid,createdAt,exited,exitCode,
//!   mirrorWindowId}`), byte-compatible with `ptycore.js`.
//! - [`Meta2`]: the v1 keys in v1 order, then the v2 keys (PROTOCOL.md §10.18).
//! - [`AttachR`]: the reply of `sub`, `snapshot` and `restore`-then-`sub`.

use serde::{Deserialize, Serialize};

/// An exit code as a host sends it: the `i32` range as is; a Windows exit code past `i32::MAX`
/// (an NTSTATUS such as 3221225786, which node-pty reports unsigned) keeps its 32 bits; anything
/// else is `None`.
pub fn exit_code_of(c: i64) -> Option<i32> {
    if let Ok(code) = i32::try_from(c) {
        return Some(code);
    }
    let unsigned = u32::try_from(c).ok()?;
    Some(i32::from_ne_bytes(unsigned.to_ne_bytes()))
}

/// `exitCode` as a host sends it: any integer, or null ([`exit_code_of`]); a session must never
/// fail to parse over its exit code.
fn exit_code<'de, D>(d: D) -> Result<Option<i32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let code: Option<i64> = Option::deserialize(d)?;
    Ok(code.and_then(exit_code_of))
}

/// A session as v1 sends it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Meta1 {
    pub id: String,
    pub title: String,
    pub shell: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub pid: Option<u32>,
    pub created_at: u64,
    pub exited: bool,
    #[serde(deserialize_with = "exit_code")]
    pub exit_code: Option<i32>,
    pub mirror_window_id: Option<String>,
}

/// A session as v2 sends it: the v1 keys, then the v2 keys.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Meta2 {
    pub id: String,
    pub title: String,
    pub shell: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub pid: Option<u32>,
    pub created_at: u64,
    pub exited: bool,
    #[serde(deserialize_with = "exit_code")]
    pub exit_code: Option<i32>,
    pub mirror_window_id: Option<String>,
    pub uid: String,
    pub started_at: u64,
    pub seq: u64,
    pub dormant: Option<Dormant>,
    pub restored: Option<Restored>,
    pub profile: String,
    pub cwd_now: Option<String>,
    pub attention: bool,
    pub busy: bool,
    pub claude: Option<ClaudeMeta>,
    pub proxied: Option<String>,
    pub signal: Option<i32>,
    /// The title is the user's (a rename, or `userTitle` at create): the program title is not
    /// shown instead (title spec P1).
    pub title_set: bool,
    /// The running program's last OSC 0/2 title, cleaned; never persisted.
    pub program_title: Option<String>,
    /// Windows: the session's ConPTY, `"bundled"` (conpty.dll + OpenConsole.exe shipped with
    /// ptyd) or `"inbox"` (the one built into Windows: no SGR 2, `CSI 25 l`); null when unknown.
    pub conpty: Option<String>,
}

/// Why and when a session stopped, for one that can be restarted (`exited:true, exitCode:null`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Dormant {
    pub ended_at: u64,
    /// `"restart"` or `"crash"`.
    pub reason: String,
    pub restorable: bool,
    pub last_cwd: String,
    pub claude: bool,
}

/// Set by a restore, cleared at the next exit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Restored {
    pub ended_at: u64,
    pub at: u64,
    pub reason: String,
}

/// Claude in the session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClaudeMeta {
    pub running: bool,
    pub session_id: Option<String>,
    /// `"hook"`, `"pidfile"`, `"argv"` or `"profile"`.
    pub source: String,
    /// The Claude config folder of the conversation (where its pid file or transcript is), null
    /// when unknown (ptyd 2.2.0).
    pub config_dir: Option<String>,
    /// Restored with the Claude gate on: the resume waits for the `resume` op (ptyd 2.2.0).
    pub resume_waiting: bool,
    /// Claude's folder, when known (ptyd 2.2.0).
    pub cwd: Option<String>,
    /// The carried flags (PROTOCOL.md §10.18.2), as tokens (ptyd 2.2.0).
    pub args: Vec<String>,
}

/// The cursor of a snapshot (0-based, screen coordinates).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cursor {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
}

/// What a freshly reset xterm.js of `cols × rows` must be fed to show the same screen.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub vt: String,
    pub cols: u16,
    pub rows: u16,
    pub alt: bool,
    pub cursor: Cursor,
    /// History lines included above the screen.
    pub lines: usize,
}

/// The catch-up of `sub` / `snapshot` / `restore`: `mode` is `delta` (`d`), `snapshot`
/// (`snapshot`), `raw` (`d`) or `adopt` (`snapshot` and `d`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AttachR {
    pub session: Meta2,
    pub seq: u64,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Snapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d: Option<String>,
}

/// The v1 view of a v2 session.
pub fn meta1_of(m: &Meta2) -> Meta1 {
    Meta1 {
        id: m.id.clone(),
        title: m.title.clone(),
        shell: m.shell.clone(),
        cwd: m.cwd.clone(),
        cols: m.cols,
        rows: m.rows,
        pid: m.pid,
        created_at: m.created_at,
        exited: m.exited,
        exit_code: m.exit_code,
        mirror_window_id: m.mirror_window_id.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Meta2 {
        Meta2 {
            id: "p7".to_string(),
            title: "PowerShell".to_string(),
            shell: "powershell.exe".to_string(),
            cwd: r"C:\proj".to_string(),
            cols: 120,
            rows: 30,
            pid: Some(4120),
            created_at: 1,
            uid: "u".to_string(),
            started_at: 2,
            seq: 3,
            profile: "shell".to_string(),
            ..Meta2::default()
        }
    }

    #[test]
    fn meta1_key_order() {
        let text = serde_json::to_string(&meta1_of(&sample())).unwrap();
        let want = r#"{"id":"p7","title":"PowerShell","shell":"powershell.exe","cwd":"C:\\proj","cols":120,"rows":30,"pid":4120,"createdAt":1,"exited":false,"exitCode":null,"mirrorWindowId":null}"#;
        assert_eq!(text, want);
        let back: Meta1 = serde_json::from_str(want).unwrap();
        assert_eq!(back, meta1_of(&sample()));
    }

    #[test]
    fn meta2_key_order() {
        let text = serde_json::to_string(&sample()).unwrap();
        let v1 = serde_json::to_string(&meta1_of(&sample())).unwrap();
        let head = v1.strip_suffix('}').unwrap();
        assert!(text.starts_with(head));
        let tail = r#","uid":"u","startedAt":2,"seq":3,"dormant":null,"restored":null,"profile":"shell","cwdNow":null,"attention":false,"busy":false,"claude":null,"proxied":null,"signal":null,"titleSet":false,"programTitle":null,"conpty":null}"#;
        assert_eq!(text.strip_prefix(head).unwrap(), tail);
    }

    #[test]
    fn claude_meta_new_keys_default() {
        // As ptyd 2.1.2 sends it: the 2.2.0 keys default.
        let old: ClaudeMeta =
            serde_json::from_str(r#"{"running":true,"sessionId":"s","source":"argv"}"#).unwrap();
        assert_eq!(old.config_dir, None);
        assert!(!old.resume_waiting);
        assert_eq!(old.cwd, None);
        assert!(old.args.is_empty());
        assert!(old.running && old.source == "argv");
        let new = ClaudeMeta {
            config_dir: Some("/u/.claude-a".to_string()),
            resume_waiting: true,
            args: vec!["--model".to_string(), "opus".to_string()],
            ..old
        };
        let text = serde_json::to_string(&new).unwrap();
        let want = r#"{"running":true,"sessionId":"s","source":"argv","configDir":"/u/.claude-a","resumeWaiting":true,"cwd":null,"args":["--model","opus"]}"#;
        assert_eq!(text, want);
        assert_eq!(serde_json::from_str::<ClaudeMeta>(want).unwrap(), new);
    }

    #[test]
    fn unsigned_windows_exit_codes_parse() {
        let m: Meta1 = serde_json::from_str(r#"{"id":"p1","exitCode":3221225786}"#).unwrap();
        assert_eq!(m.exit_code, Some(-1_073_741_510));
        let m: Meta1 = serde_json::from_str(r#"{"id":"p1","exitCode":-1}"#).unwrap();
        assert_eq!(m.exit_code, Some(-1));
        let m: Meta2 = serde_json::from_str(r#"{"id":"p1","exitCode":null}"#).unwrap();
        assert_eq!(m.exit_code, None);
        let m: Meta2 = serde_json::from_str(r#"{"id":"p1"}"#).unwrap();
        assert_eq!(m.exit_code, None);
        let m: Meta1 = serde_json::from_str(r#"{"id":"p1","exitCode":99999999999}"#).unwrap();
        assert_eq!(m.exit_code, None);
    }

    #[test]
    fn attach_shapes() {
        let delta = AttachR {
            session: sample(),
            seq: 9,
            mode: "delta".to_string(),
            snapshot: None,
            d: Some("x".to_string()),
        };
        let text = serde_json::to_string(&delta).unwrap();
        assert!(text.ends_with(r#""seq":9,"mode":"delta","d":"x"}"#));
        let adopt = AttachR {
            mode: "adopt".to_string(),
            snapshot: Some(Snapshot::default()),
            ..delta
        };
        let text = serde_json::to_string(&adopt).unwrap();
        let want = r#""mode":"adopt","snapshot":{"vt":"","cols":0,"rows":0,"alt":false,"cursor":{"x":0,"y":0,"visible":false},"lines":0},"d":"x"}"#;
        assert!(text.ends_with(want));
    }
}
