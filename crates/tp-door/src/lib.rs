//! tp-door: the engine parts that move from Node to Rust (m67), running in-process in the app
//! host on their own tokio runtime. M6a: the relay client and its data sockets, the Upload/Get
//! transport, relay admin, and the door pipe that the Node engine (still the front door) reaches
//! them through. M6b: the windows helper supervisor and the system, screen and input methods.
//! M7: the front door (HTTP, WebSocket, auth, devices, pairing, monitor) replaces Node.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod demo;
mod door;
mod doorpipe;
mod helper;
#[cfg(windows)]
mod helperjob;
mod input;
mod jsonfile;
mod keys;
mod lines;
mod log;
pub mod opts;
mod params;
mod power;
mod relay;
mod relayadmin;
mod relaycfg;
mod relaysplice;
mod screen;
mod syncnet;
mod syncreq;
mod sysinfo;
mod system;
mod tls;
mod util;

// M7 front door (m67 §6), declared unconditionally: a module whose file is missing fails the
// build with "file not found for module", never silently.
// WP5: transport, auth, dispatch, the bus, the relay bridge.
mod bus;
mod clients;
mod conn;
mod gate;
mod http;
mod limiter;
mod methods;
mod peer;
mod policy;
mod relaybridge;
mod statics;
mod wscodec;
mod wsdeflate;
// WP6: identity, devices, pairing, monitor, VS Code hub, pty facade, orchestration.
mod config;
mod devices;
mod managed;
mod monitor;
mod pairing;
mod pairpage;
mod ptyfacade;
mod routes;
mod selftest;
mod tailscale;
mod vscodehub;

#[cfg(feature = "test-knobs")]
pub use crate::door::Knobs;
pub use crate::door::{start, Door, DoorConfig, DoorMode, LineFn, LogFn};
/// `tp-door --as-fake-helper`: the scripted windows helper of the tests (test-knobs only).
#[cfg(feature = "test-knobs")]
pub use crate::helper::run_fake_helper;

/// The door's log redaction patterns (m67 §3.4: keys, tokens, codes) applied to `text`, for what
/// the host logs outside the door (its panic hook).
pub fn redact(text: &str) -> String {
    crate::log::redact_patterns(text)
}
