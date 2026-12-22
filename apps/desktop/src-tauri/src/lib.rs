//! TermPocket Desktop's logic that needs no window.
//!
//! Saved PCs (hosts.json) and finding the local agent. Kept apart from main.rs so `cargo test`
//! never links the webview.

pub mod hosts;
pub mod local_agent;
