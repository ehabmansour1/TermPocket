//! Start at login: the host starts with `--background` (tray, engine, no window).
//!
//! - Windows: a per-user scheduled task "TermPocket" created with `schtasks /Create /XML`: at
//!   logon of this user, no time limit, restart on failure 3 times at 1 minute, a second start
//!   while one runs is ignored. The same settings the legacy install-autostart.ps1 used.
//! - macOS: the LaunchAgent `~/Library/LaunchAgents/io.github.ehabmansour1.termpocket.plist`
//!   (RunAtLoad, restarted only after a crash, its process group left alone so terminals
//!   survive), loaded with `launchctl bootstrap gui/<uid>`.
//!
//! It is turned on by the first host run that owns the engine; the tray toggles it.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::hide_window;
use crate::paths::Paths;

/// The scheduled task (Windows).
pub const TASK_NAME: &str = "TermPocket";
/// The LaunchAgent label (macOS): the app identifier.
pub const LAUNCH_AGENT_LABEL: &str = "io.github.ehabmansour1.termpocket";
/// In the data folder once the first host run has turned start at login on.
const MARKER: &str = "autostart.json";

const TASK_TEMPLATE: &str = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Starts TermPocket in the tray at logon: terminals and phone access.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>"{exe}"</Command>
      <Arguments>--background</Arguments>
      <WorkingDirectory>{dir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#;

const PLIST_TEMPLATE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>--background</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>AbandonProcessGroup</key>
  <true/>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>LimitLoadToSessionType</key>
  <string>Aqua</string>
</dict>
</plist>
"#;

/// Text for an XML element or attribute.
pub fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// The scheduled task's XML: start `exe --background` at logon of `user` (`DOMAIN\name`).
pub fn task_xml(exe: &Path, user: &str) -> String {
    let dir = exe.parent().unwrap_or(exe);
    let exe = xml_escape(&exe.to_string_lossy());
    let dir = xml_escape(&dir.to_string_lossy());
    let user = xml_escape(user);
    let xml = TASK_TEMPLATE.replace("{user}", &user);
    let xml = xml.replace("{exe}", &exe);
    xml.replace("{dir}", &dir)
}

/// The LaunchAgent's plist: start `exe --background` at login.
pub fn launch_agent_plist(exe: &Path) -> String {
    let exe = xml_escape(&exe.to_string_lossy());
    let plist = PLIST_TEMPLATE.replace("{label}", LAUNCH_AGENT_LABEL);
    plist.replace("{exe}", &exe)
}

/// Whether `schtasks /Query /XML` output describes an enabled task.
pub fn task_enabled(xml: &str) -> bool {
    let Some(start) = xml.find("<Settings>") else {
        return false;
    };
    let settings = &xml[start..];
    let end = settings.find("</Settings>").unwrap_or(settings.len());
    !settings[..end].contains("<Enabled>false</Enabled>")
}

/// Console program output: UTF-16 (with or without a BOM) or UTF-8 / ANSI.
pub fn decode_output(bytes: &[u8]) -> String {
    let utf16 = bytes.starts_with(&[0xff, 0xfe]) || bytes.get(1) == Some(&0);
    if !utf16 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|c| u16::from_le_bytes(*c)).collect();
    let text = String::from_utf16_lossy(&units);
    text.trim_start_matches('\u{feff}').to_string()
}

/// UTF-16 LE with a BOM: what `schtasks /XML` reads reliably.
pub fn utf16_bom(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xff, 0xfe];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Runs a system tool without a console window; its stdout, or why it failed.
fn run(mut cmd: Command) -> Result<String, String> {
    hide_window(&mut cmd);
    let out = cmd.output().map_err(|e| e.to_string())?;
    let stdout = decode_output(&out.stdout);
    if out.status.success() {
        return Ok(stdout);
    }
    let stderr = decode_output(&out.stderr);
    if stderr.trim().is_empty() {
        return Err(stdout.trim().to_string());
    }
    Err(stderr.trim().to_string())
}

/// The first host run turned start at login on already (later changes are the user's).
pub fn first_run_done(paths: &Paths) -> bool {
    paths.data_dir.join(MARKER).exists()
}

pub fn mark_first_run(paths: &Paths) {
    let file = paths.data_dir.join(MARKER);
    let _ = fs::write(file, "{\"initialized\": true}\n");
}

/// Whether the host starts at login.
pub fn is_enabled() -> bool {
    platform::is_enabled()
}

/// Starts the host (`exe --background`) at login from now on.
pub fn enable(exe: &Path) -> Result<(), String> {
    platform::enable(exe)
}

/// Stops starting the host at login. A host that runs keeps running.
pub fn disable() -> Result<(), String> {
    platform::disable()
}

#[cfg(windows)]
mod platform {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use super::{run, task_enabled, task_xml, utf16_bom, TASK_NAME};

    fn schtasks() -> Command {
        let root = std::env::var_os("SystemRoot");
        let root = root.unwrap_or_else(|| r"C:\Windows".into());
        Command::new(Path::new(&root).join("System32").join("schtasks.exe"))
    }

    /// `DOMAIN\user`, as install-autostart.ps1 registered it.
    fn user() -> String {
        let name = std::env::var("USERNAME").unwrap_or_default();
        match std::env::var("USERDOMAIN") {
            Ok(domain) if !domain.is_empty() => format!("{domain}\\{name}"),
            _ => name,
        }
    }

    fn query() -> Result<String, String> {
        let mut cmd = schtasks();
        cmd.args(["/Query", "/TN", TASK_NAME, "/XML"]);
        run(cmd)
    }

    pub fn is_enabled() -> bool {
        query().is_ok_and(|xml| task_enabled(&xml))
    }

    pub fn enable(exe: &Path) -> Result<(), String> {
        let xml = task_xml(exe, &user());
        let name = format!("termpocket-task-{}.xml", std::process::id());
        let file = std::env::temp_dir().join(name);
        let bytes = utf16_bom(&xml);
        fs::write(&file, bytes).map_err(|e| e.to_string())?;
        let mut cmd = schtasks();
        cmd.args(["/Create", "/TN", TASK_NAME, "/F", "/XML"]);
        cmd.arg(&file);
        let created = run(cmd);
        let _ = fs::remove_file(file);
        created.map(|_| ())
    }

    pub fn disable() -> Result<(), String> {
        if query().is_err() {
            return Ok(());
        }
        let mut cmd = schtasks();
        cmd.args(["/Delete", "/TN", TASK_NAME, "/F"]);
        run(cmd).map(|_| ())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::{launch_agent_plist, run, LAUNCH_AGENT_LABEL};

    fn plist_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
        let agents = PathBuf::from(home).join("Library").join("LaunchAgents");
        Some(agents.join(format!("{LAUNCH_AGENT_LABEL}.plist")))
    }

    /// `gui/<uid>`: this user's login session domain.
    fn domain() -> Result<String, String> {
        let mut cmd = Command::new("/usr/bin/id");
        cmd.arg("-u");
        let uid = run(cmd)?;
        Ok(format!("gui/{}", uid.trim()))
    }

    fn launchctl(args: &[&str]) -> Result<String, String> {
        let mut cmd = Command::new("/bin/launchctl");
        cmd.args(args);
        run(cmd)
    }

    pub fn is_enabled() -> bool {
        plist_path().is_some_and(|p| p.is_file())
    }

    pub fn enable(exe: &Path) -> Result<(), String> {
        let plist = plist_path().ok_or("No home folder")?;
        if let Some(dir) = plist.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let text = launch_agent_plist(exe);
        fs::write(&plist, text).map_err(|e| e.to_string())?;
        let domain = domain()?;
        let service = format!("{domain}/{LAUNCH_AGENT_LABEL}");
        // Clears an earlier `disable`; bootstrap fails harmlessly when it is loaded already. A
        // second `--background` start hands over to the running host and exits with 0, which
        // KeepAlive {SuccessfulExit: false} does not restart.
        let _ = launchctl(&["enable", &service]);
        let path = plist.to_string_lossy();
        let _ = launchctl(&["bootstrap", &domain, &path]);
        Ok(())
    }

    pub fn disable() -> Result<(), String> {
        // `disable`, not `bootout`: bootout would also end the running host.
        let domain = domain()?;
        let service = format!("{domain}/{LAUNCH_AGENT_LABEL}");
        let _ = launchctl(&["disable", &service]);
        let Some(plist) = plist_path() else {
            return Ok(());
        };
        match fs::remove_file(plist) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use std::path::Path;

    pub fn is_enabled() -> bool {
        false
    }

    pub fn enable(_exe: &Path) -> Result<(), String> {
        Err("Start at login is not supported on this system".into())
    }

    pub fn disable() -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    #[test]
    fn task_xml_has_the_legacy_settings() {
        let exe = PathBuf::from(r"C:\Users\A & B\AppData\Local\TermPocket\TermPocket.exe");
        let xml = task_xml(&exe, r"PC\a&b");
        assert!(xml.contains("<UserId>PC\\a&amp;b</UserId>"));
        let command = r#"<Command>"C:\Users\A &amp; B\AppData\Local\TermPocket\TermPocket.exe""#;
        assert!(xml.contains(command));
        assert!(xml.contains("<Arguments>--background</Arguments>"));
        let forever = "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>";
        assert!(xml.contains(forever));
        let single = "<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>";
        assert!(xml.contains(single));
        let restart = "<RestartOnFailure>\n      <Interval>PT1M</Interval>\n      <Count>3</Count>";
        assert!(xml.contains(restart));
        assert!(xml.contains("<LogonTrigger>"));
        assert!(!xml.contains('{'));
        assert!(task_enabled(&xml));
    }

    #[test]
    fn reads_task_state() {
        let disabled = "<Task><Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger>\
            </Triggers><Settings><Enabled>false</Enabled></Settings></Task>";
        assert!(!task_enabled(disabled));
        let trigger_off = "<Task><Triggers><Enabled>false</Enabled></Triggers>\
            <Settings><Enabled>true</Enabled></Settings></Task>";
        assert!(task_enabled(trigger_off));
        let missing = "ERROR: The system cannot find the file specified.";
        assert!(!task_enabled(missing));
    }

    #[test]
    fn decodes_console_output() {
        assert_eq!(decode_output(b"ok\r\n"), "ok\r\n");
        let wide = utf16_bom("<Task/>");
        assert_eq!(&wide[..2], &[0xff, 0xfe]);
        assert_eq!(decode_output(&wide), "<Task/>");
        let no_bom: Vec<u8> = "ab".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode_output(&no_bom), "ab");
    }

    #[test]
    fn plist_starts_in_the_background() {
        let exe = PathBuf::from("/Applications/TermPocket.app/Contents/MacOS/TermPocket");
        let plist = launch_agent_plist(&exe);
        let label = format!("<string>{LAUNCH_AGENT_LABEL}</string>");
        assert!(plist.contains(&label));
        let args = "<string>/Applications/TermPocket.app/Contents/MacOS/TermPocket</string>\n    \
            <string>--background</string>";
        assert!(plist.contains(args));
        let at_load = "<key>RunAtLoad</key>\n  <true/>";
        assert!(plist.contains(at_load));
        let after_crash = "<key>SuccessfulExit</key>\n    <false/>";
        assert!(plist.contains(after_crash));
        let detached = "<key>AbandonProcessGroup</key>\n  <true/>";
        assert!(plist.contains(detached));
        assert!(!plist.contains("{exe}"));
    }

    #[test]
    fn escapes_xml() {
        let escaped = xml_escape(r#"a<b>&"c'"#);
        assert_eq!(escaped, "a&lt;b&gt;&amp;&quot;c&apos;");
    }

    #[test]
    fn first_run_marker() {
        let name = format!("termpocket-autostart-test-{}", std::process::id());
        let root = std::env::temp_dir().join(name);
        let paths = Paths::under(&root);
        paths.ensure().unwrap();
        assert!(!first_run_done(&paths));
        mark_first_run(&paths);
        assert!(first_run_done(&paths));
        let _ = fs::remove_dir_all(root);
    }
}
