//! D3D11 synchronization decisions shared by the Windows adapter and tests.

use vibeshine_sdk::encoder::NativeSync;

pub(crate) fn synchronization_matches(sync: NativeSync, actual_keyed: bool) -> bool {
    matches!(sync, NativeSync::WindowsKeyedMutex { .. }) == actual_keyed
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Acquisition {
    Acquired,
    Busy,
    Abandoned,
    Failed,
}

pub(crate) fn acquire_result(hresult: i32) -> Acquisition {
    match hresult as u32 {
        0 => Acquisition::Acquired,
        0x102 | 0x887a_0027 => Acquisition::Busy, // WAIT_TIMEOUT and DXGI_ERROR_WAIT_TIMEOUT.
        0x80 => Acquisition::Abandoned, // WAIT_ABANDONED, with the resource state undefined.
        _ => Acquisition::Failed,
    }
}

pub(crate) fn retire_keyed<T>(hresult: i32, resources: T, retain: impl FnOnce(T)) -> bool {
    if hresult != 0 {
        retain(resources);
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{num::NonZeroUsize, sync::Arc};
    use vibeshine_sdk::encoder::NativeResource;

    #[test]
    fn keyed_textures_require_keyed_synchronization_even_with_a_declared_fence() {
        let fence = NativeSync::WindowsFence {
            shared_handle: NonZeroUsize::MIN,
            value: 3,
        };
        for sync in [NativeSync::Ready, fence] {
            assert!(synchronization_matches(sync, false));
            assert!(!synchronization_matches(sync, true));
        }
        let keys = NativeSync::WindowsKeyedMutex {
            acquire_key: 7,
            release_key: 8,
        };
        assert!(!synchronization_matches(keys, false));
        assert!(synchronization_matches(keys, true));
    }

    #[test]
    fn positive_native_statuses_do_not_grant_source_ownership() {
        assert_eq!(acquire_result(0), Acquisition::Acquired);
        assert_eq!(acquire_result(0x102), Acquisition::Busy);
        assert_eq!(acquire_result(0x887a_0027_u32 as i32), Acquisition::Busy);
        assert_eq!(acquire_result(0x80), Acquisition::Abandoned);
        assert_eq!(acquire_result(1), Acquisition::Failed);
        assert_eq!(acquire_result(0x8000_4005_u32 as i32), Acquisition::Failed);
    }

    #[test]
    fn failed_retirement_keeps_source_texture_and_mutex_together() {
        for status in [0, 0x80, 0x8000_4005_u32 as i32] {
            let owner = Arc::new(());
            let texture = Arc::new(());
            let mutex = Arc::new(());
            let resource = NativeResource::new(
                NonZeroUsize::MIN,
                NativeSync::WindowsKeyedMutex {
                    acquire_key: 1,
                    release_key: 2,
                },
                owner.clone(),
            );
            let mut retained = None;
            let clean = retire_keyed(
                status,
                (resource.retain(), texture.clone(), mutex.clone()),
                |resources| retained = Some(resources),
            );
            drop(resource);
            assert_eq!(clean, status == 0);
            for object in [&owner, &texture, &mutex] {
                assert_eq!(Arc::strong_count(object), if clean { 1 } else { 2 });
            }
            drop(retained);
            for object in [&owner, &texture, &mutex] {
                assert_eq!(Arc::strong_count(object), 1);
            }
        }
    }
}
