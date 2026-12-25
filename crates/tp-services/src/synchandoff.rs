//! Continue a terminal on the other computer (2.4, C11.2-C11.6): continue, take back, hand-over
//! requests and the gating of restored Claude terminals. Step 0 stubs.

use std::sync::Arc;

use serde_json::Value;

use crate::svccore::Core;

/// Starts the handoff worker once.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn start(_core: &Arc<Core>) {}

/// The continued terminals and leases now.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn status(_core: &Arc<Core>) -> Value {
    Value::Null
}
