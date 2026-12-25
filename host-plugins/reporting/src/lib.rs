//! Network condition reporting for host components.
//!
//! This crate exposes condition data and a reporting capability.
//!
//! ```compile_fail,E0432
//! use vibeshine_network_reporting::NetworkHost;
//! ```
//!
//! ```compile_fail,E0432
//! use vibeshine_network_reporting::NetworkExecutor;
//! ```

#![no_std]

extern crate alloc;

mod registry;

use alloc::string::String;
use alloc::sync::Arc;
use core::panic::Location;

pub use registry::{Classification, ReasonCode};

/// The component's observation. Policy interprets its reason and supporting evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Condition {
    pub reason: ReasonCode,
    pub error: Option<String>,
}

impl Condition {
    pub fn new(reason: ReasonCode) -> Self {
        Self {
            reason,
            error: None,
        }
    }

    pub fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }
}

type ReportSink = dyn Fn(Condition, &'static Location<'static>) + Send + Sync;

/// A host-provided capability bound to one target and origin.
#[derive(Clone)]
pub struct Reporter(Arc<ReportSink>);

impl Reporter {
    /// Wraps a reporting sink. The host binds its own origin and target when it supplies a sink.
    pub fn new(
        sink: impl Fn(Condition, &'static Location<'static>) + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(sink))
    }

    #[track_caller]
    pub fn report(&self, condition: Condition) {
        (self.0)(condition, Location::caller());
    }
}
