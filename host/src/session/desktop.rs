//! Exclusive desktop providers for one host configuration. The trusted loader
//! supplies the module identity. A declaration grants no OS or device access.
//! Use ordinary StreamHooks for filters that can wrap any selected provider.
//! Runtime device lifetimes are still governed by lifecycle::ResourceReuse.
use super::StreamHooks;
#[cfg(windows)]
use crate::application::windows::{ClientDesktopFactory, DesktopLaunch, JobLimiter};
use std::{fmt, sync::Arc};

/// These are provider slots, not physical devices. Each desktop factory binds
/// the selected providers to a specific paired client at connection time.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Resource {
    DesktopLaunch,
    ClientDesktop,
    Gamepads,
    JobLimiter,
}

impl Resource {
    /// A managed desktop always supplies its own launch, worker, pads and limiter.
    pub const MANAGED: &'static [Self] = &[
        Self::DesktopLaunch,
        Self::ClientDesktop,
        Self::Gamepads,
        Self::JobLimiter,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::DesktopLaunch => "desktop-launch",
            Self::ClientDesktop => "client-desktop",
            Self::Gamepads => "gamepads",
            Self::JobLimiter => "job-limiter",
        }
    }
}

/// Register all providers of one module together, before opening a session.
/// One managed binding replaces the entire desktop group. A regular launch
/// policy and an unrelated gamepad backend can be registered separately.
pub enum Provider {
    Gamepads {
        hooks: Arc<dyn StreamHooks>,
        game_environment: &'static [(&'static str, &'static str)],
    },
    #[cfg(windows)]
    DesktopLaunch(DesktopLaunch),
    #[cfg(windows)]
    JobLimiter(JobLimiter),
    #[cfg(windows)]
    Managed {
        launch: DesktopLaunch,
        desktops: ClientDesktopFactory,
    },
}

impl Provider {
    /// The host derives the claims from the actual callbacks being installed.
    pub fn resources(&self) -> &'static [Resource] {
        match self {
            Self::Gamepads { .. } => &[Resource::Gamepads],
            #[cfg(windows)]
            Self::DesktopLaunch(_) => &[Resource::DesktopLaunch],
            #[cfg(windows)]
            Self::JobLimiter(_) => &[Resource::JobLimiter],
            #[cfg(windows)]
            Self::Managed { .. } => Resource::MANAGED,
        }
    }
}

/// The host rejected the proposed group without changing any selected provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Conflict {
    pub resource: Resource,
    pub selected: &'static str,
    pub requested: &'static str,
}

impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} already selected for {} (requested by {})",
            self.selected,
            self.resource.name(),
            self.requested
        )
    }
}

impl std::error::Error for Conflict {}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filters_do_not_claim_any_slot_until_selected_as_a_backend() {
        struct Pads;
        impl StreamHooks for Pads {}
        let backend = Provider::Gamepads {
            hooks: Arc::new(Pads),
            game_environment: &[],
        };
        assert_eq!(backend.resources(), &[Resource::Gamepads]);
        assert!(Resource::MANAGED.contains(&Resource::Gamepads));
        assert_eq!(Resource::MANAGED.len(), 4);
    }
}
