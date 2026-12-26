//! Host-owned display preparation. A caller can use only the deployment's
//! assigned output and mode. Neither a device selector nor a mode is sent
//! by the worker. Display access never implies a grant to read pixels.

use super::Method;
use serde::{Deserialize, Serialize};

pub const ID: &str = "vibeshine.display";

/// Opaque reference valid only on the service channel that acquired it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease(pub u64);

/// Acquire the one approved display, once per open lease. Requires Admin.
pub const PREPARE: Method<(), Lease> = Method::new(ID, 1, 0, "prepare");

/// Surrender this lease. Acknowledgement means retirement was requested.
/// Hardware reuse remains subject to the display engine's release checks.
/// Closing the connection also surrenders any outstanding lease.
pub const RELEASE: Method<Lease, ()> = Method::new(ID, 1, 0, "release");
