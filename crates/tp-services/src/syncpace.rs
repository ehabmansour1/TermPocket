//! The speed caps (2.4, C4.1): the upload and download buckets every sync request passes, the
//! pace classes (Flush > Normal > Bulk) and the localhost proxy for git https downloads.
//! Step 0 stubs: nothing is paced yet.

use std::sync::Arc;

use crate::svccore::Core;

/// The pace classes, in order of service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) enum Class {
    Flush,
    Normal,
    Bulk,
}

/// Blocks until `bytes` fit the upload bucket (the class comes from [`with_class`], default
/// `Normal`).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn pace(_core: &Core, _bytes: usize) {}

/// Runs `f` with pace class `class` on this thread.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn with_class<T>(_class: Class, f: impl FnOnce() -> T) -> T {
    f()
}

/// Blocks until `bytes` fit the download bucket.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn pace_down(_core: &Core, _bytes: usize) {}

/// The port of the localhost-only CONNECT proxy for git https downloads (started on first use).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn proxy_port(_core: &Arc<Core>) -> Option<u16> {
    None
}
