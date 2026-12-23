//! The `termpocket-ptyd` executable (see the library for the command line).
//!
//! GUI subsystem on Windows: no console window ever appears, and output goes only to
//! redirected handles (pipes, files).

#![windows_subsystem = "windows"]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

// One malformed escape sequence must never end every terminal: the VT model and every session
// reader run inside catch_unwind, which needs unwinding (build with `--profile release-ptyd`).
#[cfg(all(not(test), panic = "abort"))]
compile_error!("termpocket-ptyd needs panic = \"unwind\": build it with --profile release-ptyd");

fn main() {
    std::process::exit(ptyd::run());
}
