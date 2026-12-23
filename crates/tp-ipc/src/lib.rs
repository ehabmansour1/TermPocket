//! TermPocket local IPC, shared by the terminal host (`termpocket-ptyd`) and the app's services.
//!
//! - [`auth`]: the HMAC challenge-response of the terminal-host pipe (labels `termpocket-ptyhost`
//!   and `termpocket-ptyclient`, byte-compatible with `agent/src/ptyhost.js`).
//! - [`frame`]: JSON-line framing with the pre-auth and post-auth caps.
//! - [`pipe`]: named pipes (Windows, per-user DACL) and Unix sockets (0600).
//! - [`client`]: the client side of the handshake.
//! - [`names`]: pipe, info and lock names, including the name old Node clients compute.
//! - [`info`]: the ptyd info file and the Node-format `ptyhost.json`.
//! - [`proto`]: wire types (Meta1, Meta2, attach replies), serialised in wire key order.
//! - [`util`]: hashing, encodings, atomic writes, process probes, the single-instance lock.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod auth;
pub mod client;
pub mod frame;
pub mod info;
pub mod names;
pub mod pipe;
pub mod proto;
pub mod util;
