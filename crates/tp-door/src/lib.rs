//! tp-door: the engine parts that move from Node to Rust (m67), running in-process in the app
//! host on their own tokio runtime. M6a: the relay client and its data sockets, the Upload/Get
//! transport, relay admin, and the door pipe that the Node engine (still the front door) reaches
//! them through.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod door;
mod doorpipe;
mod jsonfile;
mod lines;
mod log;
pub mod opts;
mod relay;
mod relayadmin;
mod relaycfg;
mod relaysplice;
mod syncnet;
mod syncreq;
mod tls;
mod util;

#[cfg(feature = "test-knobs")]
pub use crate::door::Knobs;
pub use crate::door::{start, Door, DoorConfig, DoorMode, LineFn, LogFn};

/// The door's log redaction patterns (m67 §3.4: keys, tokens, codes) applied to `text`, for what
/// the host logs outside the door (its panic hook).
pub fn redact(text: &str) -> String {
    crate::log::redact_patterns(text)
}
