//! Keep working when a computer is off (2.4, feature `handoff`; C2, C3, C11.1, C12, C13): the
//! settings, what is published, a peer's folder mapped to one here, "While you were away", the
//! seeding gate and the daily budgets. Step 0 stubs: they answer as 2.3 behaves (no
//! `handoff.json`, no gate, no budget).

use std::path::PathBuf;
use std::sync::Arc;

use crate::svccore::Core;

/// `handoff.json` as the services read it; `configured` = the file exists.
#[derive(Clone, Copy, Debug, Default)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) struct HandoffFlags {
    pub configured: bool,
    pub on: bool,
    pub terminals: bool,
    pub claude: bool,
    pub consent_at: Option<u64>,
    pub copy_all: bool,
}

/// The handoff settings now.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn flags(_core: &Core) -> HandoffFlags {
    HandoffFlags::default()
}

/// A peer's folder mapped to a checkout here (C11.1): `how` is "exact", "repo", "worktree" or
/// "none".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) struct Mapped {
    pub ws: String,
    pub path: PathBuf,
    pub top: PathBuf,
    pub wt: String,
    pub how: &'static str,
    pub caught_up: bool,
}

/// The checkout here of folder `path` on computer `machine`.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn map_path(_core: &Arc<Core>, _machine: &str, _path: &str) -> Option<Mapped> {
    None
}

/// An item of "While you were away" (C12).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) enum AwayItem {
    Conversation {
        sid: String,
        title: String,
        holder: String,
        name: String,
        live: bool,
    },
}

/// Notes an item for "While you were away".
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn away_note(_core: &Core, _item: AwayItem) {}

/// The paired computers: (machineId, name, online, lastSeen).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn peers_online(_core: &Arc<Core>) -> Vec<(String, String, bool, u64)> {
    Vec::new()
}

/// The command that starts Claude for config dir `cfg_name` here (`claudeLaunch`).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn launch_cmd(_core: &Core, _cfg_name: &str) -> Option<String> {
    None
}

/// Lets one unseeded checkout upload; dropping it lets the next one go (C3).
#[derive(Debug)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) struct SeedTicket {}

/// A seeding turn, or `None` while another checkout seeds. The stub never makes one wait.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn seed_gate(_core: &Arc<Core>) -> Option<SeedTicket> {
    Some(SeedTicket {})
}

/// Whether `bytes` more of `class` ("claude" or "fullvt") fit today's budget (C13). The stub has
/// no budget.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn budget_ok(_core: &Core, _class: &str, _bytes: u64) -> bool {
    true
}

/// Unseeded checkouts plus links with changes not uploaded yet (`Services::handoff_pending`).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn pending(_core: &Core) -> u32 {
    0
}
