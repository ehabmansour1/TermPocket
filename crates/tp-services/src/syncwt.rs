//! Worktrees (2.4, C6): the checkouts (main and linked worktrees) this computer knows, kept in
//! `checkouts.json`. Step 0 stubs.

use serde::{Deserialize, Serialize};

use crate::svccore::Core;

/// One known checkout of a repository.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) struct CheckoutEntry {
    pub repo_key: String,
    pub wt: String,
    pub main: bool,
    pub main_wt: String,
    pub top: String,
    pub rel: Option<String>,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub detached: bool,
    pub tags: Vec<String>,
    pub wt_tag: Option<String>,
    pub origin: Option<(String, String)>,
    pub hash: String,
    pub ws: String,
    pub last_seen: u64,
    pub changes: u32,
    pub unpushed: u32,
}

/// Remembers a checkout (C6.2).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn note_checkout(_core: &Core, _ck: CheckoutEntry) {}

/// Every known checkout.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn known_checkouts(_core: &Core) -> Vec<CheckoutEntry> {
    Vec::new()
}

/// The known checkout of worktree `wt`.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn checkout(_core: &Core, _wt: &str) -> Option<CheckoutEntry> {
    None
}
