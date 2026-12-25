//! Claude conversations (2.4, C9, C10): each conversation's transcript and lease in one sealed
//! vault ref, uploaded while it grows, fetched and installed on the computer that continues it.
//! Step 0 stubs.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::error::SvcError;
use crate::svccore::Core;

/// Starts the conversation worker once.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn start(_core: &Arc<Core>) {}

/// The conversations' state for `sync.handoff.get` (`claude`).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn status(_core: &Arc<Core>) -> Value {
    Value::Null
}

/// Quit, exit, end of session, sleep: the transcript tails, waiting at most `budget` (C4.4).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn flush(_core: &Arc<Core>, _budget: Duration) {}

/// A conversation ref (C9): its version, holder (machineId, name), lease and transcript facts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) struct Conv {
    pub ver: u64,
    pub holder: (String, String),
    pub term: String,
    pub live: bool,
    pub beat: u64,
    pub closed: Option<(u64, String)>,
    pub trusted: bool,
    pub cfg_name: String,
    pub cwd: String,
    pub last_cwd: Option<String>,
    pub size: u64,
}

/// The ref of conversation `sid` (`fresh`: read from the relay, not the cache).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn conv_of(
    _core: &Arc<Core>,
    _sid: &str,
    _fresh: bool,
) -> Result<Option<Conv>, SvcError> {
    Ok(None)
}

/// A transcript downloaded to a temporary file, not installed yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) struct Fetched {
    pub tmp: PathBuf,
    pub size: u64,
    pub sha: String,
    pub conv: Conv,
}

/// Downloads conversation `sid` next to `target` (progress events).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn fetch(_core: &Arc<Core>, _sid: &str, _target: &Path) -> Result<Fetched, SvcError> {
    Ok(Fetched::default())
}

/// Takes the lease of `sid` from `from` for terminal `term` (compare-and-set; `E_LEASE`).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn take(
    _core: &Arc<Core>,
    _sid: &str,
    _from: &Conv,
    _term: &str,
) -> Result<Conv, SvcError> {
    Ok(Conv::default())
}

/// Writes the lease of `sid` back to `back_to`.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn release(_core: &Arc<Core>, _sid: &str, _back_to: &Conv) -> Result<(), SvcError> {
    Ok(())
}

/// How a fetched transcript was installed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) enum Installed {
    #[default]
    Written,
    Appended,
    ReplacedTail {
        saved: PathBuf,
        lines: u32,
    },
}

/// Installs `f` as `target` (`E_TX_BUSY`, `E_TX_DIVERGED {saved}`).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn install(
    _core: &Arc<Core>,
    _f: &Fetched,
    _target: &Path,
) -> Result<Installed, SvcError> {
    Ok(Installed::default())
}

/// Claude's project folder name for `path`.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn project_dir_name(_path: &str) -> Option<String> {
    None
}

/// Whether a live Claude in one of the config dirs `cfgs` runs conversation `sid`.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn sessions_busy(_cfgs: &[PathBuf], _sid: &str) -> bool {
    false
}

/// Claude's last folders on this computer (C10.6).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn last_cwds(_core: &Core) -> Vec<PathBuf> {
    Vec::new()
}

/// Asks computer `machine` to hand conversation `sid` over (`leasereq`).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn ask(_core: &Arc<Core>, _machine: &str, _sid: &str) -> Result<(), SvcError> {
    Ok(())
}

/// Answers a hand-over request for `sid` (`give`: hand it over).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn answer(_core: &Arc<Core>, _sid: &str, _give: bool) -> Result<(), SvcError> {
    Ok(())
}
