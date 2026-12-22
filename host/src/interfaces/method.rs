//! A single declaration shared by callers, providers and hook participants.
use super::{InterfaceError, ReportedCall, Requirement, Services, call, call_reported};
use serde::{Serialize, de::DeserializeOwned};
use std::marker::PhantomData;

/// A typed operation. Put these constants in the client crate so the provider
/// and its callers agree on the name, minimum version and both payload types.
/// The declaration carries no authority. Each invocation needs a host grant.
pub struct Method<I, O> {
    pub interface: &'static str,
    pub major: u16,
    pub min_minor: u16,
    pub operation: &'static str,
    types: PhantomData<fn(I) -> O>,
}

impl<I, O> Copy for Method<I, O> {}
impl<I, O> Clone for Method<I, O> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<I, O> Method<I, O> {
    pub const fn new(
        interface: &'static str,
        major: u16,
        min_minor: u16,
        operation: &'static str,
    ) -> Self {
        Self {
            interface,
            major,
            min_minor,
            operation,
            types: PhantomData,
        }
    }

    pub fn requirement(self) -> Requirement {
        Requirement::new(self.interface, self.major, self.min_minor)
    }

    /// Check visibility without performing the operation. A later call can
    /// still fail (for example, if a provider becomes busy).
    pub fn available(self, services: &dyn Services) -> Result<bool, InterfaceError> {
        let requirement = self.requirement();
        requirement.validate_call(self.operation, "")?;
        let descriptor = services.resolve(&requirement)?;
        if descriptor.id != self.interface
            || descriptor.major != self.major
            || descriptor.minor < self.min_minor
        {
            return Err(InterfaceError::IncompatibleVersion);
        }
        Ok(descriptor.operations.iter().any(|op| op == self.operation))
    }
}

impl<I: Serialize, O: DeserializeOwned> Method<I, O> {
    pub fn call(self, services: &dyn Services, input: &I) -> Result<O, InterfaceError> {
        call(services, &self.requirement(), self.operation, input)
    }

    pub fn call_reported(self, services: &dyn Services, input: &I) -> ReportedCall<O> {
        call_reported(services, &self.requirement(), self.operation, input)
    }
}
