//! Typed contract shared by the example plugins. This crate links into the
//! consumer without the provider executable or any native display driver.
use serde::{Deserialize, Serialize};
use vibeshine_sdk::interfaces::{
    InterfaceError, ReportedCall, Requirement, Services, call, call_reported,
};

pub const ID: &str = "example.virtual-display";
pub const MAJOR: u16 = 1;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayMode {
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub struct DisplayHandle(pub u64);

pub struct DisplayClient<'a>(&'a dyn Services);

impl<'a> DisplayClient<'a> {
    pub fn connect(services: &'a dyn Services) -> Result<Self, InterfaceError> {
        services.resolve(&Requirement::new(ID, MAJOR, 0))?;
        Ok(Self(services))
    }
    pub fn create(&self, mode: DisplayMode) -> Result<DisplayHandle, InterfaceError> {
        call(self.0, &Requirement::new(ID, MAJOR, 0), "create", &mode)
    }
    pub fn create_reported(&self, mode: DisplayMode) -> ReportedCall<DisplayHandle> {
        call_reported(self.0, &Requirement::new(ID, MAJOR, 0), "create", &mode)
    }
    pub fn release(&self, display: DisplayHandle) -> Result<bool, InterfaceError> {
        call(self.0, &Requirement::new(ID, MAJOR, 0), "release", &display)
    }
    /// Added in interface 1.1. Older installed providers return IncompatibleVersion.
    pub fn resize(
        &self,
        display: DisplayHandle,
        mode: DisplayMode,
    ) -> Result<bool, InterfaceError> {
        call(
            self.0,
            &Requirement::new(ID, MAJOR, 1),
            "resize",
            &(display, mode),
        )
    }
}
