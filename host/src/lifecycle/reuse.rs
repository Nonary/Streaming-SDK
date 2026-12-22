//! A claim covers one physical or logical resource across attempts in this
//! host process. Use the same key for every route that can touch that resource.
use crate::logging::Logger;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ResourceReuse {
    /// All handles belong to this instance, or the underlying service
    /// arbitrates concurrent acquisitions itself.
    #[default]
    Independent,
    /// Concurrent owners are compatible, but an exclusive owner of this same
    /// resource (including an older provider version) must finish first.
    Shared(String),
    /// A new owner may begin only after the old owner confirms safe release.
    AfterRelease(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReuseBlocked {
    Owned,
    ReleaseUnconfirmed,
}

impl fmt::Display for ReuseBlocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Owned => "Another provider still owns the requested resource",
            Self::ReleaseUnconfirmed => {
                "The previous provider could not confirm safe resource release"
            }
        })
    }
}

impl std::error::Error for ReuseBlocked {}

enum Owners {
    Shared(usize),
    Exclusive,
    Unconfirmed,
}

static CLAIMS: Mutex<BTreeMap<String, Owners>> = Mutex::new(BTreeMap::new());

impl ResourceReuse {
    /// Reserve before any side effect, including partial preparation. Never wait
    /// for a retiring owner. The host can evaluate independent fallback routes.
    pub fn claim(self, logger: &Logger) -> Result<ResourceClaim, ReuseBlocked> {
        let (key, shared) = match self {
            Self::Independent => return Ok(ResourceClaim(None)),
            Self::Shared(key) => (key, true),
            Self::AfterRelease(key) => (key, false),
        };
        let mut claims = CLAIMS.lock().unwrap();
        use std::collections::btree_map::Entry;
        let blocked = match claims.entry(key.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(if shared {
                    Owners::Shared(1)
                } else {
                    Owners::Exclusive
                });
                None
            }
            Entry::Occupied(mut entry) => match entry.get_mut() {
                Owners::Shared(count) if shared => {
                    *count += 1;
                    None
                }
                Owners::Unconfirmed => Some(ReuseBlocked::ReleaseUnconfirmed),
                _ => Some(ReuseBlocked::Owned),
            },
        };
        if let Some(blocked) = blocked {
            drop(claims);
            let _ = logger.log_warning(
                "Could not reuse a provider resource",
                &blocked.to_string(),
                "This attempt cannot use the resource. Independent routes remain available.",
            );
            return Err(blocked);
        }
        Ok(ResourceClaim(Some(key)))
    }
}

/// Unique release authority. An abandoned claim keeps the resource unavailable
/// for this process. A timeout or a late failure cannot authorize reuse.
#[must_use]
pub struct ResourceClaim(Option<String>);

impl ResourceClaim {
    pub fn confirm_release(mut self) {
        if let Some(key) = self.0.take() {
            let mut claims = CLAIMS.lock().unwrap();
            match claims.get_mut(&key) {
                Some(Owners::Shared(count)) if *count > 1 => *count -= 1,
                // A failed peer release cannot be cleared by a later owner.
                Some(Owners::Unconfirmed) => (),
                _ => {
                    claims.remove(&key);
                }
            }
        }
    }
}

impl Drop for ResourceClaim {
    fn drop(&mut self) {
        if let Some(key) = self.0.take() {
            CLAIMS.lock().unwrap().insert(key, Owners::Unconfirmed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::{LifecycleState, ProviderScope};

    #[test]
    fn conflicting_versions_cannot_overlap_and_sibling_release_cannot_clear_a_failed_owner() {
        let logger = Logger::new(|_| Ok(()));
        let shared = ResourceReuse::Shared("versioned resource".into());
        let exclusive = ResourceReuse::AfterRelease("versioned resource".into());
        let first = shared.clone().claim(&logger).unwrap();
        let second = shared.clone().claim(&logger).unwrap();
        first.confirm_release();
        assert!(matches!(
            exclusive.clone().claim(&logger),
            Err(ReuseBlocked::Owned)
        ));
        second.confirm_release();
        let owner = exclusive.clone().claim(&logger).unwrap();
        assert!(matches!(
            shared.clone().claim(&logger),
            Err(ReuseBlocked::Owned)
        ));
        owner.confirm_release();
        let first = shared.clone().claim(&logger).unwrap();
        let second = shared.clone().claim(&logger).unwrap();
        drop(first);
        second.confirm_release();
        assert!(matches!(
            shared.claim(&logger),
            Err(ReuseBlocked::ReleaseUnconfirmed)
        ));
    }

    #[test]
    fn cancellation_wins_over_late_start_and_only_owner_destruction_can_release() {
        let logger = Logger::new(|_| Ok(()));
        let mut scope = ProviderScope::new(logger.clone());
        let stop = scope.stop_handle();
        let reuse = ResourceReuse::AfterRelease("owner destructor".into());
        scope.context().reserve(reuse.clone()).unwrap();
        assert_eq!(stop.state(), LifecycleState::Preparing);
        scope.started();
        assert_eq!(stop.state(), LifecycleState::Running);
        stop.cancel();
        scope.started();
        assert_eq!(stop.state(), LifecycleState::Retiring);
        scope.finish();
        assert!(matches!(
            reuse.clone().claim(&logger),
            Err(ReuseBlocked::Owned)
        ));
        struct Panics;
        impl Drop for Panics {
            fn drop(&mut self) {
                panic!("uncertain release");
            }
        }
        scope.drop_owner(Panics);
        drop(scope);
        assert_eq!(stop.state(), LifecycleState::Finished);
        assert!(matches!(
            reuse.claim(&logger),
            Err(ReuseBlocked::ReleaseUnconfirmed)
        ));
    }
}
